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
    status: Status,
    /// When a start is given up on.
    due: Instant,
    client: Option<Arc<Client>>,
    /// The names its tools are offered under.
    tools: Vec<String>,
    /// Whether its tools are being listed again, and whether the server
    /// said they changed once more meanwhile.
    relisting: bool,
    relist_again: bool,
    /// Whether the user asked for this start and is told how it went.
    announced: bool,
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
                    ended.extend(self.inner.retire(slot));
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
                        status: Status::Waiting,
                        due: Instant::now(),
                        client: None,
                        tools: Vec::new(),
                        relisting: false,
                        relist_again: false,
                        announced: asked,
                    },
                );
            }
            state.loaded = loaded;
            if state.started {
                Inner::launch_waiting(&self.inner, &mut state);
            }
            self.inner.note_unsettled(&state);
        }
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
            self.inner.unsettled.store(false, Ordering::Release);
            slots
                .into_values()
                .filter_map(|slot| slot.client)
                .collect::<Vec<_>>()
        };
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
    /// Takes a server out of the session: its tools go, and its client is
    /// returned to be ended.
    fn retire(&self, slot: Slot) -> Option<Arc<Client>> {
        if !slot.tools.is_empty() {
            (self.sink.remove)(&slot.tools);
        }
        slot.client
    }

    /// Records whether the next request has anything to wait for.
    fn note_unsettled(&self, state: &State) {
        let unsettled = !state.closed
            && state
                .slots
                .values()
                .any(|slot| matches!(slot.status, Status::Waiting | Status::Starting));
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
                if !slot.tools.is_empty() {
                    (inner.sink.remove)(&slot.tools);
                    slot.tools.clear();
                }
                ended.extend(slot.client.take());
                // What a start of it still under way finds is not its own.
                generation += 1;
                slot.generation = generation;
                slot.status = Status::Waiting;
                slot.relisting = false;
                slot.relist_again = false;
                slot.announced = false;
            }
            state.generations = generation;
            inner.note_unsettled(&state);
        }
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
                    Err(error) => return inner.settle(&name, generation, &server, Err(error)),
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
                inner.settle(&name, generation, &server, outcome);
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
        &self,
        name: &str,
        generation: u64,
        server: &Server,
        outcome: Result<(Arc<Client>, Vec<RemoteTool>), Error>,
    ) {
        let mut state = lock(&self.state);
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
        match outcome {
            Ok((client, listed)) => {
                let (made, offered, notes) = session_tools(server, &client, listed);
                slot.status = Status::Ready;
                slot.client = Some(client);
                slot.tools = offered;
                (self.sink.add)(made);
                if slot.announced {
                    (self.notify)(format!(
                        "{name} is ready, with {} tool{}.",
                        slot.tools.len(),
                        if slot.tools.len() == 1 { "" } else { "s" }
                    ));
                }
                for note in notes {
                    (self.notify)(note);
                }
            }
            Err(error) => {
                slot.status = Status::Failed(error.to_string());
                failed = slot.client.take();
                (self.notify)(format!(
                    "{name} did not start: {error}. /mcp reconnect {name} tries again."
                ));
            }
        }
        self.note_unsettled(&state);
        drop(state);
        self.changed.notify_all();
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
        let names = std::mem::take(&mut slot.tools);
        let client = slot.client.take();
        if !names.is_empty() {
            (self.sink.remove)(&names);
        }
        (self.notify)(format!(
            "{name} stopped: {why}. Its tools are gone until /mcp reconnect {name} starts it again."
        ));
        drop(state);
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
                let mut state = lock(&inner.state);
                let Some(slot) = Self::current(&mut state, &name, generation) else {
                    return;
                };
                // A listing that failed leaves the tools it had.
                if let Ok(listed) = listed {
                    let (made, offered, _) = session_tools(&server, &client, listed);
                    let before = std::mem::replace(&mut slot.tools, offered);
                    if !before.is_empty() {
                        (inner.sink.remove)(&before);
                    }
                    (inner.sink.add)(made);
                }
                if slot.relist_again {
                    slot.relist_again = false;
                    continue;
                }
                slot.relisting = false;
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
        loop {
            let starting = state
                .slots
                .iter()
                .filter(|(_, slot)| slot.status == Status::Starting)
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
                // A start that outlived its own allowance: go on without it.
                (inner.notify)(format!(
                    "{names} still starting: this request goes on without {}, and a later one gets the tools.",
                    if starting.len() == 1 { "it" } else { "them" }
                ));
                gave_up = true;
                break;
            }
            let mut pause = last - now;
            if !said {
                let say_at = began + SAY_WAITING_AFTER;
                if now >= say_at {
                    said = true;
                    (inner.notify)(format!("waiting for {names} to start…"));
                } else {
                    pause = pause.min(say_at - now);
                }
            }
            state = inner
                .changed
                .wait_timeout(state, pause)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
        }
        // A run that was stopped did not wait its fill: the next one does.
        // What was given up on is not waited for again.
        if gave_up {
            inner.unsettled.store(false, Ordering::Release);
        } else if !cancellation.is_cancelled() {
            inner.note_unsettled(&state);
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
        assert!(
            seen.said()
                .contains("fake stopped: the server stopped running."),
            "{}",
            seen.said()
        );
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
}
