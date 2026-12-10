//! Session and agent integration for durable Ralph loops.
//!
//! [`crate::ralph`] owns the portable loop state and model-facing tools. This
//! adapter binds that state to one live agent: it installs an iteration-aware
//! system prompt after each assistant turn and routes loop completion notices
//! back through the session frontend.
//!
//! Two things are decided here when the primary's turn ends with a loop
//! active, neither of them on the primary's word alone:
//!
//! - **Whether the loop is complete.** The completion marker closes a loop
//!   only once nothing the session still requires is outstanding
//!   ([`Checkpoint`]): a review that is owed, a recommendation that is
//!   unanswered, checks that have to be run again. Until then the claim is
//!   kept, and the loop is closed when what was owed has been settled.
//! - **Whether the next iteration starts.** A model that calls GoshCoder's
//!   tools says so with `ralph_done`. A coding agent GoshCoder drives has no
//!   such tool, so the end of its turn is what moves the loop on: the gate
//!   `ralph_done` passes through is asked on its behalf, and the next
//!   iteration's prompt is queued. An agent that ends turn after turn
//!   without doing anything pauses the loop instead of being asked again.

use std::{
    error::Error as StdError,
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

use crate::{
    agent, llm, ralph,
    session::{SessionNoticeSender, SessionRuntime},
};

/// Callback that applies an extension-composed system prompt and any coupled
/// tool-set changes to the live agent.
pub type SystemPromptSync = Arc<dyn Fn(String) + Send + Sync + 'static>;

/// Whether a loop may move on, or be closed, as far as the rest of the
/// session is concerned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Clearance {
    /// Nothing stands in the way.
    Go,
    /// The primary has been sent a message to act on first: the run goes
    /// on, and the question is asked again when its next turn ends.
    Wait,
    /// Something is owed that only the user can settle now. The loop stays
    /// as it is, active and at this iteration.
    Stop,
}

/// Asked when the primary's turn ended with a loop active: with `true` when
/// the work was said to be complete, with `false` before the next iteration
/// is started for a coding agent. The session's advisor answers it
/// ([`crate::advisor_runtime::AdvisorRuntime::loop_checkpoint`]).
pub type Checkpoint =
    Arc<dyn Fn(&llm::AssistantMessage, bool) -> Clearance + Send + Sync + 'static>;

/// Turns in a row in which a coding agent did nothing before its loop is
/// paused: asking it again is not getting the task anywhere.
const IDLE_TURNS_BEFORE_PAUSE: u32 = 2;

/// What is remembered of a loop between two turn ends.
#[derive(Default)]
struct Progress {
    /// The loop name this progress belongs to; switching loops resets it.
    loop_name: Option<String>,
    /// Whether the primary ran any tool since the loop last moved on.
    acted: bool,
    /// Turns in a row that ended without one.
    idle: u32,
    /// The iteration in which the work was said to be complete while
    /// something was still owed. The claim lapses when the loop moves on.
    claimed: Option<u64>,
    /// Whether the user has been told the loop is held.
    held_said: bool,
}

/// Errors while attaching or synchronizing a Ralph loop with a live session.
#[derive(Debug)]
pub enum RalphRuntimeError {
    Ralph(ralph::RalphError),
}

impl fmt::Display for RalphRuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ralph(error) => error.fmt(formatter),
        }
    }
}

impl StdError for RalphRuntimeError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Ralph(error) => Some(error),
        }
    }
}

impl From<ralph::RalphError> for RalphRuntimeError {
    fn from(error: ralph::RalphError) -> Self {
        Self::Ralph(error)
    }
}

pub type Result<T> = std::result::Result<T, RalphRuntimeError>;

/// Keeps a Ralph store synchronized with one live agent session.
///
/// The subscription is retained for the session lifetime. It is registered
/// after Planner, so a completed assistant turn first updates planner state,
/// then applies the Ralph suffix beneath the current Planner prompt layer.
pub struct RalphRuntime {
    store: ralph::Store,
    base_system_prompt: Arc<Mutex<String>>,
    system_prompt_sync: SystemPromptSync,
    problems: ProblemReporter,
    _subscription: agent::Subscription,
}

impl RalphRuntime {
    /// Attaches a store to a session that already has its Ralph tools
    /// installed. `system_prompt_sync` may apply Planner state on top of the
    /// supplied Ralph-expanded base prompt.
    pub fn attach(
        runtime: &SessionRuntime,
        store: ralph::Store,
        base_system_prompt: String,
        system_prompt_sync: SystemPromptSync,
        checkpoint: Option<Checkpoint>,
    ) -> Result<Self> {
        let notices = runtime.notice_sender();
        let problems = ProblemReporter::new(notices.clone());
        let base_system_prompt = Arc::new(Mutex::new(base_system_prompt));
        let subscription = ralph_subscription(
            runtime.agent(),
            store.clone(),
            Arc::clone(&base_system_prompt),
            Arc::clone(&system_prompt_sync),
            notices.clone(),
            problems.clone(),
            checkpoint,
        );
        let integration = Self {
            store,
            base_system_prompt,
            system_prompt_sync,
            problems,
            _subscription: subscription,
        };
        // An unreadable store (a `.ralph` that is a file, a vanished
        // workspace) is a Ralph problem, not a reason to refuse the session:
        // the base prompt is installed and the user is told why no loop is
        // active.
        integration.sync_agent_reporting();
        // Upstream's `session_start` lists the active loops so a new session
        // knows how to take one over; this session's own loop is already
        // running, so only the others are worth a notice.
        if let Ok(elsewhere) = integration.store.active_elsewhere()
            && !elsewhere.is_empty()
        {
            let loops = elsewhere
                .iter()
                .map(|state| {
                    let limit = if state.max_iterations > 0 {
                        format!("/{}", state.max_iterations)
                    } else {
                        String::new()
                    };
                    format!("{} (iteration {}{limit})", state.name, state.iteration)
                })
                .collect::<Vec<_>>()
                .join(", ");
            notices.push(
                "Ralph",
                format!(
                    "active loops owned by another session: {loops}. Run /ralph resume <name> to continue one here."
                ),
            );
        }
        Ok(integration)
    }

    /// Returns the loop store for task loading and status rendering.
    #[must_use]
    pub fn store(&self) -> &ralph::Store {
        &self.store
    }

    /// Returns the active loop owned by this live session, if any.
    pub fn current(&self) -> Result<Option<ralph::LoopState>> {
        self.store.current().map_err(Into::into)
    }

    /// Rebuilds the active agent system prompt from the raw base prompt.
    ///
    /// Calling this before a user prompt protects against an external Ralph
    /// lifecycle update between agent turns. The base prompt is installed
    /// even when the store cannot be read; the error is returned as well.
    pub fn sync_agent(&self) -> Result<()> {
        sync_agent(
            &self.store,
            &self.base_system_prompt,
            &self.system_prompt_sync,
        )
    }

    /// A callback that performs [`Self::set_base_system_prompt`] from a
    /// thread that does not hold the session.
    #[must_use]
    pub fn base_prompt_setter(&self) -> SystemPromptSync {
        let store = self.store.clone();
        let base_system_prompt = Arc::clone(&self.base_system_prompt);
        let system_prompt_sync = Arc::clone(&self.system_prompt_sync);
        let problems = self.problems.clone();
        Arc::new(move |prompt| {
            *lock(&base_system_prompt) = prompt;
            sync_agent_reporting(&store, &base_system_prompt, &system_prompt_sync, &problems);
        })
    }

    /// [`Self::sync_agent`] for the paths that must never fail because of
    /// Ralph: before a prompt, after a lifecycle command, after a prompt
    /// change. A store problem becomes one notice until it changes or
    /// clears, rather than a refused prompt on every turn; upstream's
    /// extension errors likewise never block a turn.
    pub fn sync_agent_reporting(&self) {
        sync_agent_reporting(
            &self.store,
            &self.base_system_prompt,
            &self.system_prompt_sync,
            &self.problems,
        );
    }

    /// Replaces the prompt beneath the current Ralph and Planner layers.
    pub fn set_base_system_prompt(&self, prompt: impl Into<String>) {
        *lock(&self.base_system_prompt) = prompt.into();
        self.sync_agent_reporting();
    }

    /// Executes one Ralph lifecycle command and synchronizes state-changing
    /// commands immediately, before a following model turn can observe stale
    /// instructions.
    pub fn execute(&self, command: ralph::RalphCommand) -> Result<ralph::CommandResult> {
        let mutates_agent_context = !matches!(
            &command,
            ralph::RalphCommand::List { .. } | ralph::RalphCommand::Status { .. }
        );
        let result = self.store.execute(command)?;
        if mutates_agent_context {
            self.sync_agent_reporting();
        }
        Ok(result)
    }
}

fn sync_agent(
    store: &ralph::Store,
    base_system_prompt: &Mutex<String>,
    system_prompt_sync: &SystemPromptSync,
) -> Result<()> {
    let base_system_prompt = lock(base_system_prompt).clone();
    let current = store.current();
    let system_prompt = match &current {
        Ok(Some(state)) => ralph::inject_system_prompt(&base_system_prompt, state),
        // Without a readable loop the agent still needs its base prompt,
        // and Planner still needs to layer its own state on top of it.
        Ok(None) | Err(_) => base_system_prompt,
    };
    system_prompt_sync(system_prompt);
    current.map(|_| ()).map_err(Into::into)
}

fn sync_agent_reporting(
    store: &ralph::Store,
    base_system_prompt: &Mutex<String>,
    system_prompt_sync: &SystemPromptSync,
    problems: &ProblemReporter,
) {
    let problem = sync_agent(store, base_system_prompt, system_prompt_sync)
        .err()
        .map(|error| {
            let detail = error.to_string();
            (
                detail.clone(),
                format!("could not read the loop store, so no loop is active: {detail}"),
            )
        });
    problems.report(problem);
}

/// Shows each distinct store problem once. The key is the underlying error,
/// so the same broken `.ralph` reported before a prompt and after a turn is
/// still one notice; a different error, or the same one after a recovery,
/// is shown again.
#[derive(Clone)]
struct ProblemReporter {
    notices: SessionNoticeSender,
    last: Arc<Mutex<Option<String>>>,
}

impl ProblemReporter {
    fn new(notices: SessionNoticeSender) -> Self {
        Self {
            notices,
            last: Arc::new(Mutex::new(None)),
        }
    }

    /// `problem` is the error's text and the notice to show for it; `None`
    /// records that the store was read cleanly.
    fn report(&self, problem: Option<(String, String)>) {
        let mut last = lock(&self.last);
        match problem {
            None => *last = None,
            Some((key, _)) if last.as_deref() == Some(key.as_str()) => {}
            Some((key, notice)) => {
                self.notices.push("Ralph", notice);
                *last = Some(key);
            }
        }
    }
}

fn ralph_subscription(
    agent: &agent::Agent,
    store: ralph::Store,
    base_system_prompt: Arc<Mutex<String>>,
    system_prompt_sync: SystemPromptSync,
    notices: SessionNoticeSender,
    problems: ProblemReporter,
    checkpoint: Option<Checkpoint>,
) -> agent::Subscription {
    let queue = agent.weak_follow_up_queue();
    let progress = Mutex::new(Progress::default());
    agent.subscribe(move |event| {
        match event.kind {
            // Anything the primary ran is progress, as far as this can see.
            agent::EventKind::ToolExecutionEnd => {
                lock(&progress).acted = true;
                return;
            }
            agent::EventKind::TurnEnd => {}
            _ => return,
        }
        let Some(llm::Message::Assistant(assistant)) = event.message.as_ref() else {
            return;
        };
        // A terminal provider failure must leave the active loop at the same
        // iteration. The normal before-prompt synchronization will restore
        // its instructions when the user retries.
        if !assistant.error_message.is_empty() {
            return;
        }

        let base_system_prompt = lock(&base_system_prompt).clone();
        let mut progress = lock(&progress);
        if let Some(step) = turn_end_step(&store, &queue, assistant, &checkpoint, &mut progress) {
            match step {
                Ok(Step { notice, prompt }) => {
                    problems.report(None);
                    if let Some(notice) = notice {
                        notices.push("Ralph", notice);
                    }
                    system_prompt_sync(match prompt {
                        Some(state) => ralph::inject_system_prompt(&base_system_prompt, &state),
                        None => base_system_prompt,
                    });
                }
                Err(error) => {
                    let detail = error.to_string();
                    problems.report(Some((
                        detail.clone(),
                        format!("could not update the loop after this turn: {detail}"),
                    )));
                }
            }
            return;
        }
        match store.prepare_next_turn(&base_system_prompt, assistant) {
            Ok(preparation) => {
                problems.report(None);
                system_prompt_sync(preparation.system_prompt);
                if preparation.completed
                    && let Some(state) = preparation.active_loop
                {
                    *progress = Progress::default();
                    notices.push(
                        "Ralph",
                        format!(
                            "loop {:?} completed at iteration {}",
                            state.name, state.iteration
                        ),
                    );
                }
            }
            Err(error) => {
                let detail = error.to_string();
                problems.report(Some((
                    detail.clone(),
                    format!("could not update the loop after this turn: {detail}"),
                )));
            }
        }
    })
}

/// What a turn's end did to the loop, when this module decided it.
struct Step {
    notice: Option<String>,
    /// The loop whose instructions the next turn carries; `None` when no
    /// loop is active any more.
    prompt: Option<ralph::LoopState>,
}

/// Decides what the end of a turn means for the active loop: closed as
/// complete, held because something is owed, moved on for a coding agent,
/// or paused. `None` leaves the turn to the ordinary path
/// ([`ralph::Store::prepare_next_turn`]), which closes a loop at its marker
/// and otherwise keeps the prompt in step.
fn turn_end_step(
    store: &ralph::Store,
    queue: &agent::WeakFollowUpQueue,
    assistant: &llm::AssistantMessage,
    checkpoint: &Option<Checkpoint>,
    progress: &mut Progress,
) -> Option<ralph::Result<Step>> {
    let mut state = match store.current() {
        Ok(Some(state)) if state.status == ralph::LoopStatus::Active => state,
        _ => return None,
    };
    if progress.loop_name.as_deref() != Some(state.name.as_str()) {
        *progress = Progress {
            loop_name: Some(state.name.clone()),
            claimed: state.claimed_iteration,
            ..Progress::default()
        };
    } else if progress.claimed.is_none() && state.claimed_iteration == Some(state.iteration) {
        progress.claimed = state.claimed_iteration;
    }
    let called_tool = assistant
        .content
        .iter()
        .any(|block| matches!(block, llm::ContentBlock::ToolCall(_)));
    let stopped = matches!(
        assistant.stop_reason.as_str(),
        crate::stream::STOP_ABORTED | crate::stream::STOP_ERROR
    );
    let marker = ralph::has_complete_marker(assistant);
    if progress
        .claimed
        .is_some_and(|iteration| iteration != state.iteration)
    {
        progress.claimed = None;
        let _ = store.set_claimed_iteration(&mut state, None);
    }
    let keep = |state: ralph::LoopState, notice: Option<String>| {
        Some(Ok(Step {
            notice,
            prompt: Some(state),
        }))
    };
    if stopped {
        // An interrupted or failed turn decides nothing and must not latch
        // a completion claim onto future turns.
        return None;
    }
    let iteration = state.iteration;
    // A claim made earlier in this iteration and held still stands.
    let claimed = marker || progress.claimed == Some(iteration);
    if called_tool {
        // Not the end of the primary's turn. A marker beside a tool call is
        // a claim to weigh when the turn is over.
        if marker {
            progress.claimed = Some(iteration);
            let _ = store.set_claimed_iteration(&mut state, Some(iteration));
            return keep(state, None);
        }
        return None;
    }
    let driven = queue
        .model()
        .is_some_and(|model| crate::agents::is_agent_api(&model.api));
    // If a coding agent explicitly reports it is blocked (even after an
    // earlier held completion claim), pause rather than completing the loop.
    if driven && ralph::has_blocked_marker(assistant) {
        *progress = Progress::default();
        state.claimed_iteration = None;
        return Some(store.pause(&mut state).map(|()| Step {
            notice: Some(format!(
                "paused {} at iteration {}: the agent says it cannot go on without you. /ralph resume {} continues it.",
                state.name, state.iteration, state.name
            )),
            prompt: None,
        }));
    }
    let ask = |completing: bool| match checkpoint {
        Some(checkpoint) => checkpoint(assistant, completing),
        // With nobody to ask: whatever is queued runs first.
        None if queue.has_queued_messages() => Clearance::Wait,
        None => Clearance::Go,
    };
    if claimed {
        return match ask(true) {
            Clearance::Go => {
                *progress = Progress::default();
                let _ = store.set_claimed_iteration(&mut state, None);
                if marker {
                    // The ordinary path closes it.
                    return None;
                }
                Some(store.complete(&mut state).map(|()| Step {
                    notice: Some(format!(
                        "loop {:?} completed at iteration {}",
                        state.name, state.iteration
                    )),
                    prompt: None,
                }))
            }
            clearance => {
                progress.claimed = Some(iteration);
                let _ = store.set_claimed_iteration(&mut state, Some(iteration));
                // A run the user stopped is not held by anything.
                let stopped = queue.run_cancellation().is_cancelled();
                let notice = (clearance == Clearance::Stop && !progress.held_said && !stopped).then(|| {
                    format!(
                        "loop {:?} is not closed yet: the work was said to be complete, and something the session requires is still owed. It stays at iteration {}; once that is settled, the loop is closed.",
                        state.name, state.iteration
                    )
                });
                progress.held_said |= clearance == Clearance::Stop && !stopped;
                keep(state, notice)
            }
        };
    }
    // A model that calls GoshCoder's tools moves the loop on with
    // `ralph_done`. Only a coding agent, which has no such tool, is moved on
    // here.
    if !driven {
        return None;
    }
    match ask(false) {
        Clearance::Go => {}
        Clearance::Wait => return keep(state, None),
        // A run the user stopped is not held by anything.
        Clearance::Stop if queue.run_cancellation().is_cancelled() => return keep(state, None),
        Clearance::Stop => {
            let notice = (!progress.held_said).then(|| {
                format!(
                    "loop {:?} is held at iteration {}: something the session requires is owed before it goes on.",
                    state.name, state.iteration
                )
            });
            progress.held_said = true;
            return keep(state, notice);
        }
    }
    progress.held_said = false;
    if std::mem::take(&mut progress.acted) {
        progress.idle = 0;
    } else {
        progress.idle += 1;
    }
    if progress.idle >= IDLE_TURNS_BEFORE_PAUSE {
        *progress = Progress::default();
        return Some(store.pause(&mut state).map(|()| Step {
            notice: Some(format!(
                "paused {} at iteration {}: the agent ended {IDLE_TURNS_BEFORE_PAUSE} turns in a row without doing anything. /ralph resume {} continues it.",
                state.name, state.iteration, state.name
            )),
            prompt: None,
        }));
    }
    Some(next_iteration(store, queue, state))
}

/// Starts the next iteration for a coding agent, as `ralph_done` does for a
/// model that calls it: the loop is advanced and the iteration's prompt is
/// queued to follow the turn that just ended.
fn next_iteration(
    store: &ralph::Store,
    queue: &agent::WeakFollowUpQueue,
    mut state: ralph::LoopState,
) -> ralph::Result<Step> {
    let advance = store.advance(&mut state)?;
    if advance.done {
        return Ok(Step {
            notice: Some(format!(
                "loop {:?} stopped: max iterations ({}) reached",
                state.name, state.max_iterations
            )),
            prompt: None,
        });
    }
    let task = match store.read_task(&state) {
        Ok(task) => task,
        Err(error) => {
            store.pause(&mut state)?;
            return Err(error);
        }
    };
    queue.follow_up(llm::Message::User(llm::UserMessage::text(
        ralph::build_prompt_for(&state, &task, advance.reflection, true),
        crate::advisor::now_millis(),
    )));
    Ok(Step {
        notice: None,
        prompt: Some(state),
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;
    use crate::{
        llm,
        session::{SessionOptions, SessionSelection},
    };

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn temporary_directory() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "goshcoder-ralph-runtime-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temporary directory");
        path
    }

    fn model() -> llm::Model {
        llm::Model {
            provider: "test".to_owned(),
            id: "test-model".to_owned(),
            api: "test".to_owned(),
            ..llm::Model::default()
        }
    }

    fn assistant_text(text: &str) -> llm::AssistantMessage {
        llm::AssistantMessage {
            role: "assistant".to_owned(),
            content: vec![llm::ContentBlock::text(text)],
            api: "test".to_owned(),
            provider: "test".to_owned(),
            model: "test-model".to_owned(),
            stop_reason: "stop".to_owned(),
            timestamp: 1,
            ..llm::AssistantMessage::default()
        }
    }

    #[test]
    fn completion_marker_closes_loop_before_the_next_request() {
        let directory = temporary_directory();
        let seen_contexts = Arc::new(Mutex::new(Vec::new()));
        let responder: agent::AssistantResponder = {
            let seen_contexts = Arc::clone(&seen_contexts);
            Arc::new(move |_, context, _| {
                seen_contexts
                    .lock()
                    .expect("contexts lock")
                    .push(context.clone());
                Ok(assistant_text(ralph::COMPLETE_MARKER))
            })
        };
        let mut runtime = SessionRuntime::open(SessionOptions {
            cwd: directory.clone(),
            sessions_dir: Some(directory.join("sessions")),
            selection: SessionSelection::NoSession,
            system_prompt: "base prompt".to_owned(),
            model: model(),
            responder: Some(responder),
            ..SessionOptions::default()
        })
        .expect("open runtime");
        let agent = runtime.agent().clone();
        let store = ralph::Store::new(&directory, "test-session");
        let queue: ralph::SharedQueue = Arc::new(agent.weak_follow_up_queue());
        agent.set_tools(store.tools(Some(queue)));
        let prompt_sync: SystemPromptSync = {
            let agent = agent.clone();
            Arc::new(move |prompt| agent.set_system_prompt(prompt))
        };
        let integration = RalphRuntime::attach(
            &runtime,
            store.clone(),
            "base prompt".to_owned(),
            prompt_sync,
            None,
        )
        .expect("attach Ralph");

        let started = integration
            .execute(ralph::RalphCommand::Start {
                name: "migration".to_owned(),
                task_content: "# Task\n\nFinish the migration".to_owned(),
                options: ralph::LoopOptions {
                    max_iterations: 2,
                    ..ralph::LoopOptions::default()
                },
            })
            .expect("start Ralph loop");
        assert!(matches!(started, ralph::CommandResult::Started(_)));
        assert!(
            agent
                .state()
                .system_prompt
                .contains("[RALPH LOOP - migration - Iteration 1/2]"),
            "active loop suffix was not installed"
        );

        agent.prompt("begin work").expect("run turn");

        let state = store
            .load("migration", false)
            .expect("load loop")
            .expect("loop exists");
        assert_eq!(state.status, ralph::LoopStatus::Completed);
        assert!(!state.completed_at.is_empty());
        assert!(!agent.state().system_prompt.contains("[RALPH LOOP"));
        assert!(
            seen_contexts
                .lock()
                .expect("contexts lock")
                .first()
                .expect("provider context")
                .system_prompt
                .contains("[RALPH LOOP - migration - Iteration 1/2]")
        );
        assert!(runtime.drain_notices().iter().any(|notice| {
            notice.kind == "Ralph" && notice.text.contains("completed at iteration 1")
        }));

        drop(integration);
        runtime.close().expect("close runtime");
        fs::remove_dir_all(directory).expect("remove temporary directory");
    }

    #[test]
    fn attach_reports_an_unreadable_store_instead_of_failing() {
        let directory = temporary_directory();
        // A regular file where the store directory belongs is the portable
        // stand-in for a `.ralph` this process cannot read.
        fs::write(directory.join(ralph::STORE_DIR), "not a directory").expect("block store");
        let mut runtime = SessionRuntime::open(SessionOptions {
            cwd: directory.clone(),
            sessions_dir: Some(directory.join("sessions")),
            selection: SessionSelection::NoSession,
            system_prompt: "base prompt".to_owned(),
            model: model(),
            ..SessionOptions::default()
        })
        .expect("open runtime");
        let agent = runtime.agent().clone();
        let prompt_sync: SystemPromptSync = {
            let agent = agent.clone();
            Arc::new(move |prompt| agent.set_system_prompt(prompt))
        };
        let integration = RalphRuntime::attach(
            &runtime,
            ralph::Store::new(&directory, "test-session"),
            "base prompt".to_owned(),
            prompt_sync,
            None,
        )
        .expect("an unreadable store must not refuse the session");

        assert_eq!(agent.state().system_prompt, "base prompt");
        assert!(integration.current().is_err());
        assert!(runtime.drain_notices().iter().any(|notice| {
            notice.kind == "Ralph" && notice.text.contains("could not read the loop store")
        }));

        drop(integration);
        runtime.close().expect("close runtime");
        fs::remove_dir_all(directory).expect("remove temporary directory");
    }

    #[test]
    fn attach_names_the_active_loops_another_session_owns() {
        let directory = temporary_directory();
        ralph::Store::new(&directory, "other-session")
            .start(
                "their-loop",
                "task",
                ralph::LoopOptions {
                    max_iterations: 5,
                    ..ralph::LoopOptions::default()
                },
            )
            .expect("start their loop");
        let store = ralph::Store::new(&directory, "test-session");
        store
            .start("our-loop", "task", ralph::LoopOptions::default())
            .expect("start our loop");
        let mut runtime = SessionRuntime::open(SessionOptions {
            cwd: directory.clone(),
            sessions_dir: Some(directory.join("sessions")),
            selection: SessionSelection::NoSession,
            system_prompt: "base prompt".to_owned(),
            model: model(),
            ..SessionOptions::default()
        })
        .expect("open runtime");
        let agent = runtime.agent().clone();
        let prompt_sync: SystemPromptSync = {
            let agent = agent.clone();
            Arc::new(move |prompt| agent.set_system_prompt(prompt))
        };
        let integration =
            RalphRuntime::attach(&runtime, store, "base prompt".to_owned(), prompt_sync, None)
                .expect("attach Ralph");

        let notices = runtime
            .drain_notices()
            .into_iter()
            .filter(|notice| notice.kind == "Ralph")
            .map(|notice| notice.text)
            .collect::<Vec<_>>();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("their-loop (iteration 1/5)"));
        assert!(notices[0].contains("/ralph resume"));
        assert!(!notices[0].contains("our-loop"));
        assert!(
            agent
                .state()
                .system_prompt
                .contains("[RALPH LOOP - our-loop - Iteration 1/50]")
        );

        drop(integration);
        runtime.close().expect("close runtime");
        fs::remove_dir_all(directory).expect("remove temporary directory");
    }

    #[test]
    fn audit_ralph_progress_does_not_leak_between_loops_or_override_blocked_or_aborted_turns() {
        let directory = temporary_directory();
        let store = ralph::Store::new(&directory, "test-session");
        let agent = agent::Agent::new(agent::AgentOptions {
            initial_state: agent::InitialState {
                model: llm::Model {
                    provider: "muse-code".to_owned(),
                    id: "default".to_owned(),
                    api: crate::agents::API.to_owned(),
                    ..llm::Model::default()
                },
                ..agent::InitialState::default()
            },
            ..agent::AgentOptions::default()
        });
        let queue = agent.weak_follow_up_queue();

        // 1. Aborted turn emitting COMPLETE_MARKER must NOT latch `claimed`
        // onto the next turn when the user did not let it finish.
        store
            .start(
                "loop-a",
                "task a",
                ralph::LoopOptions {
                    max_iterations: 5,
                    ..ralph::LoopOptions::default()
                },
            )
            .expect("start loop-a");
        let mut progress = Progress::default();
        let mut aborted = assistant_text(ralph::COMPLETE_MARKER);
        aborted.stop_reason = crate::stream::STOP_ABORTED.to_owned();
        let go: Option<Checkpoint> = Some(Arc::new(|_, _| Clearance::Go));
        let stop: Option<Checkpoint> = Some(Arc::new(|_, _| Clearance::Stop));
        let _ = turn_end_step(&store, &queue, &aborted, &go, &mut progress);
        assert!(
            progress.claimed.is_none(),
            "aborted turn must not latch completion claim for subsequent turns"
        );

        // 2. Claimed completion on loop-a (held at iteration 1), then loop-a
        // is cancelled and loop-b starts at iteration 1: loop-b must NOT
        // inherit loop-a's completion claim!
        let _ = turn_end_step(
            &store,
            &queue,
            &assistant_text(ralph::COMPLETE_MARKER),
            &stop,
            &mut progress,
        );
        assert_eq!(progress.claimed, Some(1));
        store.stop(Some("loop-a")).expect("stop loop-a");
        store
            .start(
                "loop-b",
                "task b",
                ralph::LoopOptions {
                    max_iterations: 5,
                    ..ralph::LoopOptions::default()
                },
            )
            .expect("start loop-b");
        progress.acted = true;
        let _ = turn_end_step(
            &store,
            &queue,
            &assistant_text("Finished step 1 of loop-b, continuing."),
            &go,
            &mut progress,
        );
        let state_b = store
            .load("loop-b", false)
            .expect("load loop-b")
            .expect("loop-b exists");
        assert_eq!(
            state_b.status,
            ralph::LoopStatus::Active,
            "loop-b must advance, not inherit loop-a's claimed completion: {state_b:?}"
        );
        assert_eq!(state_b.iteration, 2);

        // 3. Agent claims COMPLETE, is held (e.g. stale evidence), then hits a
        // blocker and emits BLOCKED_MARKER: must pause, NOT complete!
        let _ = turn_end_step(
            &store,
            &queue,
            &assistant_text(ralph::COMPLETE_MARKER),
            &stop,
            &mut progress,
        );
        let _ = turn_end_step(
            &store,
            &queue,
            &assistant_text(&format!("Need credentials. {}", ralph::BLOCKED_MARKER)),
            &go,
            &mut progress,
        );
        let state_b = store
            .load("loop-b", false)
            .expect("load loop-b")
            .expect("loop-b exists");
        assert_eq!(
            state_b.status,
            ralph::LoopStatus::Paused,
            "BLOCKED_MARKER must pause even after an earlier held COMPLETE claim: {state_b:?}"
        );

        fs::remove_dir_all(directory).expect("remove temporary directory");
    }
}
