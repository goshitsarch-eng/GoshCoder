# GoshCoder 3.0: architecture assessment and replacement design

Status: design baseline for the `goshcoder-3.0` branch. The current release is
2.4.3. This document records what was measured in the existing autonomous
orchestration engine, which production failures it caused, and the design that
replaces it. Sections that describe implemented behavior are updated as the
branch progresses; anything still planned is marked as such.

## 1. Assessment of the existing engine

### 1.1 Size

Measured on `main` at 2.4.3 (`wc -l`, Rust source only):

| Area | Lines |
| --- | --- |
| Whole crate (79 files) | 440,618 |
| Autonomous engine and its direct dependencies (22 files: `auto_runtime`, `auto_lifecycle`, `auto_config`, `auto_ui`, `decision`, `summarizer`, `presets`, `failover`, `mission_scope`, `advisor_policy`, `advisor_runtime`, `advisor`, `advisor_ui`, `ralph_runtime`, `git_auto`, `background`, `setup_wizard`, `discovery`, `activity`, `provider_usage`, `v240_tests`, `v243_tests`) | 259,903 |
| Of which in-crate regression tests for the engine (`v240_tests.rs`, `v243_tests.rs`) | 90,732 |
| Engine integration tests under `tests/` | 18,876 |
| `auto_runtime.rs` alone | 51,133 |
| `main.rs` lines that touch Auto Mode, failover, scope, Jev or the summarizer | 578 |

### 1.2 Structural complexity

| Measure | Value |
| --- | --- |
| AI roles the engine dispatches or tracks (`activity::RoleId`) | 8 (Executor, Advisor, Arbitrator, Decision engine, Summarizer, Mission manager, Lifecycle, Background) |
| Lifecycle states (`LifecyclePhase`) | 16 |
| Lifecycle transition edges listed in `is_transition_allowed` | 97 |
| Engineering profiles per configuration (`simple`, `architecture`, `sustained`, `specialist`, `audit`, `hardening`) | 6, each with its own executor, advisor, arbitrator, Ralph, context and budget settings |
| Leaf configuration fields in `auto_config.rs` | 277 |
| Persisted fields in `PersistedAutoState` | 165 (113 present in the production GoshDOS state file) |
| Persisted file families under `~/.goshcoder/agent/auto/` | 10 (`state`, `live`, `advisor-events`, `executor-attempts`, `summarizer-attempts`, `decision-attempts`, `billing-digests`, `config-tx`, `transition-owner`, `cfg-blobs`), plus `.lock` sidecars for most of them |
| `Mutex` fields in `AutoRuntime` | 50 |
| Test-only injection hooks compiled into `AutoRuntime` | 18 |
| Public enums across the engine modules | 73 |
| CLI subcommands under `auto`, `failover`, `scope`, `config` | 34 |

### 1.3 Competing controllers and duplicated state

The engine has at least six places that each decide what happens next, and they
negotiate through flags in a shared 165-field state record:

1. `auto_lifecycle::is_transition_allowed` and the `TransitionTransaction`
   seven-stage commit pipeline (phase authority).
2. The TypeSafe Jev decision engine (`decision.rs`), consulted at
   `DecisionTrigger` checkpoints for classification, profile selection and
   "continue versus audit" recommendations, each with a confidence threshold.
3. `advisor_policy::Tracker`, which blocks tools behind review gates, counts
   dispute kinds and decides when arbitration is permitted.
4. `ralph_runtime`, which decides whether a loop is complete, held or moved on,
   consulting the advisor through a `Checkpoint` callback.
5. The failover planner (`failover.rs`), which generates and ranks replacement
   teams by capability tier, optionally asking Jev which to pick.
6. The summarizer (`summarizer.rs`), whose `HandoverV1` narrative is validated
   and then consulted when a fresh session is seeded.

Mission identity is spread across `task_id`, Ralph loop ownership
(`ownerSessionId`, `loopInstanceId`, `createdByTxId`), `missionScope.missionId`,
`activeSessionSeed`, archived session lineage and watermark session ids.
Accounting is kept four times (inline budgets, three JSONL attempt journals and
a billing-digest ledger) and reconciled with high-water marks and digest sets.

### 1.4 Confirmed production failure causes

The live GoshDOS state (`state-c83e173f...json`, 763 KB, read-only) and the
2.3.x to 2.4.3 change log confirm the failures named in the brief:

| Failure | Evidence | Root cause in the old design |
| --- | --- | --- |
| Advisor objection #99 pauses the mission repeatedly | `phase = paused`, `pauseReason = "Technical advisor objection preserved (#99)..."`, `activeProfile = audit`, `auditsInTask = 8`, `hardeningCyclesInTask = 4` | A single advisor `revise` inside an audit becomes a lifecycle pause; the pause is preserved across resumes because the tracker, the lifecycle and the Ralph runtime each hold their own copy of the objection |
| Independent arbitration configured but unused | `arbitrator.calls = 3` against `advisor.calls = 319` and 8 audits | Arbitration is reachable only through `DisputeKind` classification inside the tracker and is excluded for audit and hardening gates; the dispute never reaches a third model |
| Lost Ralph mission identity | `.ralph/goshdos-next` (16/50, the real mission) paused and `auto-task-1` (5/100) created by a transition transaction; `suspendedRalphLoop = auto-task-1` | Loop ownership is keyed to the provider session id; rotation creates a new owner and the engine starts a fresh loop |
| Stale background jobs block progress | `backgroundJobs = 20`, several `unmonitored-external`; 2.4.1 deadlock with `32/32` hardening continuations exhausted | Job completion was inferred from executor prose; hardening exit required evidence no component could produce |
| Failed hardening exit | 4 hardening cycles, `returnProfile = sustained` never restored | Exit depends on a chain of advisor approval, deterministic gate, Jev confidence and transaction stage 7 all agreeing |
| Repeated routine authorization requests | `ralphMissionAuthorized = false`, mission scope policy recorded but `approvedObjectives = []`; 2.4.3 added a BLOCKED-triage layer to compensate | Scope evaluation asks the human whenever the deterministic classifier is unsure and Jev is unavailable or below threshold |
| State persistence failures | 2.4.0 hard 64 KiB refusal, 2.4.1 fix, 2.4.2 sidecar ledgers | A single JSON document carries every concern, so size and write frequency grow with every subsystem |
| Conflicting operational limits | `advisor.json maxPerTask = 100`, `auto.json budgets.advisor.maxCalls = 5000`; 2.4.3 added `LIMIT WARNING` display | Limits live in two files with independent semantics |
| Temporary assignment replaced the parent mission | `originalObjective` truncated to 4,000 characters; `parentMissionSummary` empty | Audit and hardening are lifecycle phases with their own objective fields rather than assignments under one mission |
| Repeated identical recovery attempts | 2.4.2 "anti-spin" fingerprint breaker added after the fact | No single ledger of recovery attempts; each subsystem retries on its own |

The pattern is consistent: each release fixed one interaction between two of the
six controllers by adding a flag, a fingerprint or a reconciliation pass, which
added another interaction. The brief is right that the architecture, not any
single defect, is the problem.

## 2. Replacement architecture

### 2.1 Roles and reporting hierarchy

```
            Human project owner
        (mission, boundaries, budget,
         three models; genuine authorizations only)
                     |
              Engineering Lead
     (binding technical decisions, dispute
      resolution, recovery direction)
               /            \
           Coder           Advisor
   (does the work)   (read-only review, audits)
           \______ talk directly ______/
```

Exactly three AI roles exist. Each is one configured model plus an optional
ordered list of authorized fallbacks for the same role. There is no decision
engine, no summarizer, no specialist, no auditor or hardening model and no
automatic profile switching. Fallbacks replace an unavailable role; they never
add a role.

### 2.2 Deterministic engine

One Rust controller owns the mission. It is a pure state machine over the
persisted `Mission` record: `step(mission, input) -> actions`. Inputs are
events (a Coder turn ended, an Advisor result arrived, a verification job
finished, a provider failed, the application restarted, the operator issued a
command). Actions are what the runtime executes (dispatch a role with a brief,
run verification, create a checkpoint, rotate a session, ask the human, finish).
The controller has no I/O, so every production failure above is reproduced as a
unit test on the controller with a captured mission record.

The engine owns: mission identity, persistence, scheduling, execution state,
model dispatch, Advisor consultation, dispute escalation, verification records,
authorization enforcement, budget enforcement, Git authorization, background
job tracking, restart recovery, accounting and completion detection. Models
never decide lifecycle transitions.

### 2.3 Lifecycle

```
          +-------------------------------------------------------+
          v                                                       |
 Working --> Reviewing --> Verifying --> (checkpoint) --> next assignment
   |  ^         |  ^           |
   |  |   revise|  |           | failed / stale
   |  +---------+  |           v
   |               |        Working
   |          dispute persists
   |               v
   |        ResolvingDispute --> decision --> Working / Verifying
   |
   +--> Recovering (operational failure; bounded, fingerprinted)
   +--> AwaitingHuman (genuine authorization boundary only)
   Completed / Failed are terminal.
```

Phases: `Working`, `Reviewing`, `ResolvingDispute`, `Verifying`, `Recovering`,
`AwaitingHuman`, `Completed`, `Failed`. An operator pause is a flag, not a
phase, so a paused mission keeps its real phase. Audits, hardening,
documentation and optimization are assignments the Coder performs inside this
lifecycle, not separate lifecycles.

### 2.4 Missions and assignments

A `Mission` has a permanent `id` (UUID v7) that never changes across restarts,
session rotation, compaction, model replacement, provider interruption,
consultation, dispute, audit or temporary assignment. Provider session ids are
recorded as history, never as identity. The mission holds the full objective
text (no truncation), the authorized roadmap and scope policy, the
authorization boundaries, budgets, and the ordered list of assignments.

An `Assignment` is one unit of Coder work with a title, instructions, origin
(roadmap phase, Advisor finding, Lead decision, operator) and a kind:
`Parent` (roadmap progression) or `Temporary` (audit findings, regression,
architecture review, performance, compatibility, release preparation,
verification). When a temporary assignment completes, the controller returns to
the parent assignment automatically. Every brief sent to any role states the
parent mission, the current assignment and their relationship.

### 2.5 Work loop

1. Determine the next authorized assignment (open temporary assignment first,
   otherwise the parent roadmap work).
2. Dispatch the Coder with a brief: mission, assignment, roadmap state, recent
   progress, open findings, applicable Lead decisions, verification evidence,
   boundaries.
3. When the Coder declares the assignment complete, dispatch the Advisor for
   review.
4. `Revise` returns the complete feedback to the Coder; the Coder revises; the
   Advisor reviews again. Identical blocking findings after a revision, an
   explicit `Escalate`, or an explicit Coder disagreement open a dispute. So
   does rewording an authorized document in answer to a review (3.0.2): the
   controller compares the documents, without their progress marks, around
   every Coder turn, and only the Lead (same meaning) or the human (a changed
   requirement) can put another text in force.
5. Disputes go to the Engineering Lead with both positions and the evidence.
   Its decision is binding within authorization; the Coder acts on it, and the
   Advisor verifies where the decision requires it.
6. Mandatory verification runs under GoshCoder's own monitoring (or reliable
   foreground evidence from the Coder's turn), bound to the implementation
   digest so later edits invalidate it. The digest is taken again when a
   review, a Lead decision or a verification run returns and before a
   checkpoint (3.0.2); where it differs, the work goes back to verification.
7. Progress is recorded; an authorized local Git checkpoint is created when
   configured; the next assignment starts.

The loop ends only on mission completion, a genuine authorization boundary,
budget exhaustion or an unrecoverable condition after Lead-directed recovery.
A `BLOCKED` claim by the Coder is an input to the controller, which asks the
Lead whether the blocker is technical (resolve) or genuinely human (escalate).

### 2.6 Structured results

Advisor: `proceed`, `revise`, `escalate` (technical disagreement),
`authorization-concern`, `unavailable`. Findings carry a severity class:
`blocking`, `non-blocking`, `optional`. Only blocking findings gate the
assignment. The complete text is preserved and forwarded.

Engineering Lead: `continue`, `alternative`, `corrective-work`,
`gather-evidence`, `advisor-review`, `repeat-verification`, `resolve-dispute`,
`recover`, `request-human`, `stop`, each with rationale and directives. Each
is an action the controller carries out by itself; directives are only
instructions to whoever carries it out and are never searched for further
actions. `advisor-review` (3.0.2) dispatches a review with the purpose
`diagnostic`, which cannot approve, complete or commit. The engine
validates the result, treats an unparseable reply as `unavailable` (one retry
with a format reminder, then the role's fallback), and never lets a result
widen scope, raise a budget or waive mandatory verification.

### 2.7 Persistence

Evaluated: SQLite (via `rusqlite` with the bundled C library) against a
two-file design. SQLite gives real transactions and queries, but adds the only
C dependency in the crate, affects the musl and Windows cross-builds, and the
data volume (a few megabytes over a multi-week mission) does not need a query
engine. The failures in production were orchestration logic, not storage
engine limits. Decision: no SQLite.

Chosen design, per workspace under `<agent_dir>/missions/<workspace-key>/`:

| File | Role | Write discipline |
| --- | --- | --- |
| `mission.json` | The authoritative current record: mission, assignments, open findings, decisions, verification state, jobs, accounting, authorization, human request | Written whole: temp file, fsync, atomic rename, under one lock file; loaded with the previous version as fallback if the new one is torn |
| `events.jsonl` | Append-only journal of everything that happened (dispatches, results, full review and decision texts, verification output digests, recovery attempts) with sequence numbers and per-line checksums | Append and fsync; never rewritten; torn tail quarantined on load |
| `archive/<mission-id>.json` | Completed or abandoned missions | Written once |

No size budget applies to the journal. `mission.json` stays small because full
texts live in the journal and are referenced by sequence number. Nothing
authoritative is ever discarded by compaction.

### 2.8 Recovery

On load the engine reconciles: a dispatched turn without a recorded end is
re-dispatched with a resume note; running jobs are re-checked with
`background.rs` evidence (process liveness, log tails, exit markers); lost
provider sessions are rotated with a deterministic handover brief built from
the mission record. Every recovery attempt is fingerprinted (what failed, in
which state); identical attempts beyond a small bound go to the Lead, and the
Lead decides between a safe alternative and a human request. Nothing
recoverable reaches the human.

### 2.9 Providers and fallbacks

Each role: provider, model, reasoning effort, authentication method, authorized
billing method, context settings where applicable, and consultation or
execution limits. Failures are classified with the existing
`classify_provider_failure`. Transient classes retry with bounded backoff and
`Retry-After`; confirmed unavailability or exhaustion switches to the next
explicitly configured fallback for that role, preserving mission state,
accounting and independence (a fallback is skipped if it would make two roles
the same provider and model). No fallback left: report the infrastructure
blocker to the human as a `Human request`.

### 2.10 Budgets

One place: the team configuration holds a total monetary limit, optional
per-role call and spend limits, and the on-exhausted action (`pause`). Usage is
derived from the session transcript (assistant usage since the mission's
watermark) and review outcomes, so a crash loses nothing that was already on
disk. Effective limits are shown in one status block. The Lead cannot raise any
limit.

### 2.11 Git

Reuses `git_auto.rs`: provenance fingerprints, secret scanning, authorized
repository/remote/branch records, no force-push or history rewrite. The engine
calls `create_checkpoint` after verified completion when the mode is
`local-checkpoints` or `verified-publish`; publication requires the explicit
authorization record and verified state. Manual mode leaves Git alone.

### 2.12 Human escalation

A `HumanRequest` is created only for: material scope expansion, additional
expenditure, unauthorized external or destructive action, missing credentials,
unavailable infrastructure, unresolved safety or authorization concern, or an
unrecoverable condition after Lead-directed recovery. Each request records what
the team tried. The TUI and CLI show it separately from autonomous handling of
technical problems.

### 2.13 Configuration and interface

Configuration becomes `team.json` (schema 3): coder, advisor, lead, mission
authorization defaults, budgets, git, review and audit preferences, fallbacks.
The wizard has nine steps in that order with defaults; advanced settings are
optional. The sidebar shows Coder, Advisor, Engineering Lead, parent mission,
current assignment, progress, verification, activity, dispute, jobs, usage,
remaining budget and any required human action, and states whether the Lead is
standing by, investigating or resolving a dispute.

### 2.14 Migration

Non-destructive, preview first: `auto.json` v2 profiles map `sustained`
executor to Coder, the advisor target to Advisor and the arbitrator target to
Engineering Lead; conflicting profile definitions produce a preview the
operator confirms. Workspace state files are converted into a `Mission` with
the original objective, Ralph progress (iteration counts and the task file),
audit findings as open findings, accounting totals, authorization records and
Git state; the original files are left in place and obsolete fields are archived
alongside the new record. The live GoshDOS state is never touched during
development; a sanitized copy is the fixture.

## 3. Retained, replaced and removed

| Retained (reused as is or lightly trimmed) | Replaced | Removed |
| --- | --- | --- |
| `agent.rs`, `turns.rs`, `compaction.rs`, `session*.rs`, `tools.rs`, `providers.rs`, `catalog.rs`, `oauth.rs`, `agents*.rs`, `mcp*.rs`, `ui.rs`, `state.rs`, `line_editor.rs`, `ralph.rs` (store and prompts), `background.rs`, `git_auto.rs`, `discovery.rs`, `provider_usage.rs`, `activity.rs` (roles trimmed), installers, release workflow, docs tooling | `auto_runtime.rs`, `auto_lifecycle.rs`, `auto_config.rs`, `auto_ui.rs`, `ralph_runtime.rs`, `advisor_runtime.rs` (session wiring only), `advisor_policy.rs` (gates and disputes; shell analysis and check tracking kept), `setup_wizard.rs` (stages), `failover.rs` (planner; failure classification kept), `mission_scope.rs` (Jev parts) | `decision.rs`, `summarizer.rs`, `presets.rs`, `v240_tests.rs`, `v243_tests.rs`, the `auto`, `failover` and `scope` CLI trees, six-profile configuration, complexity rubric, Jev and summarizer interface elements |

## 4. Implementation sequence

1. Mission model and persistence (`mission.rs`, `mission_store.rs`).
2. Deterministic controller with unit tests reproducing the production failures
   (`orchestrator.rs`).
3. Role briefs and structured result parsing (`briefs.rs`).
4. Team configuration and migration preview (`team.rs`, `migration.rs`).
5. Session wiring: Coder dispatch through the existing agent, Advisor and Lead
   through the advisor service, verification jobs, checkpoints, recovery
   (`mission_runtime.rs`).
6. CLI (`goshcoder mission ...`, `goshcoder team ...`), wizard, sidebar.
7. Removal of the old engine and its tests; clippy clean.
8. Fixture acceptance on the sanitized GoshDOS state; stand-in agent end-to-end
   tests; live three-model acceptance; unattended workload; metrics.

Each step is verified before the next is integrated.

## Implementation status and measurements

Implemented on branch `goshcoder-3.0` in three commits: the engine core
(`909b344`), the runtime wiring, CLI, migration and end-to-end test
(`9fc8eb9`), and the removal of the 2.x engine with the wizard, sidebar and
Git commands (`ac2e2f2`, followed by a small Windows build fix). The
measurements below compare the 2.4.3 tree (`631603d`) with the release
candidate.

| Measure | 2.4.3 | 3.0.0 | Method |
| --- | --- | --- | --- |
| Rust source lines (`src/*.rs`) | 440,618 | 245,126 | `cat src/*.rs \| wc -l` |
| Modules | 79 | 80 | files in `src/` |
| AI roles | 8 (executor, advisor, arbitrator, decision engine, summarizer, specialist, auditor, hardening executor) | 3 | role enums |
| Lifecycle phases | 16 (plus an 11-state stage machine) | 9 | phase enums |
| Configuration fields | 277 (`auto.json` v2) | 58 (`team.json` v3) | `pub` fields of the settings types |
| Shared-state fields in the engine runtime | 50 `Mutex` fields | 12 | `grep -c "Mutex<"` on the runtime module |
| Persisted file families for unattended work | 10 | 3 (record, journal, lock) plus `team.json` | store modules |
| Top-level CLI commands | 29 | 25 | dispatch arms |
| Integration test suites | 12 | 4 | `tests/*.rs` |
| Unit tests | 1,621 | 1,246 | `#[test]` count |

The GoshDOS production state, sanitized and migrated on an isolated copy,
went from a 763,384-byte 2.4.x state file to a 44,752-byte mission record;
the 767-kilobyte journal keeps the complete legacy state as its first event.

### Decisions taken during implementation

- **Version string.** The manifest carries `3.0.0`, not `3.0.0-rc.1`: the
  version-format test and the installers assume a plain `x.y.z`, and the
  release-candidate status was a documentation statement. 3.0.0 was never
  tagged; 3.0.1 is the first published release.
- **Interactive advisor and missions.** The interactive advisor in
  `advisor.json` still exists for ordinary sessions. During a mission it is
  told, through a probe installed by the runtime, that the engine owns the
  Coder's turns, so it never reviews or pauses them. The mission's Advisor
  and Lead are configured only in `team.json`.
- **Provider failure classification and roadmap parsing** were kept from
  2.4.x as pure functions in their own modules (`provider_failure.rs`,
  `roadmap.rs`); everything around them (failover teams, scope digests) was
  removed.
- **Cross-process configuration edits** use one OS file lock
  (`file_lock.rs`) in place of the five-rank lock hierarchy.
- **Windows pipe handling.** The Windows-only `PeekNamedPipe` EOF classifier
  is now `#[cfg(windows)]`; it had been visible on Linux only through a
  test-cfg alias whose tests were removed with the old engine.
- **Dead code removed, not silenced.** Every item the compiler reported as
  unused after the removal was deleted rather than allowed, including test
  helpers and the agent bridge's audit read-only plumbing.

### What remains outside the engine

The agent bridge, provider adapters, catalog, sessions, planner, Ralph
loops, MCP, gateways and the interactive advisor are unchanged in substance.
The `advisor_runtime` module lost its profile overrides, lifecycle phase,
accounting journal, audit approvals, hardening gates and standoff-resume
paths (2,390 lines) but keeps its interactive gates, tracker and arbitration.
