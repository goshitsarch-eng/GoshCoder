# GoshCoder 3.0 engineering report

Release candidate 3.0.0 on branch `goshcoder-3.0`, 2026-12-21. Not merged,
not tagged, not published; the installed 2.4.3 remains the production binary
and the rollback. This report states what was built, what was removed, what
was measured, what was verified and how, and what remains unverified.

## 1. Outcome

GoshCoder's unattended engineering path is now a deterministic Rust engine
around exactly three AI roles: a Coder, an Advisor, and an Engineering Lead
who is also the dispute-resolution authority. The 2.3.x and 2.4.x Auto Mode
engine (decision engine, summarizer, six engineering profiles and presets,
specialist and auditor roles, provider failover teams, mission scope
machinery, the sixteen-phase probabilistic lifecycle, and their commands,
panels and tests) is removed. The interactive session, the interactive
advisor, Ralph loops, planner, MCP, gateways, providers and coding-agent
drivers are kept.

| Measure | 2.4.3 | 3.0.0 |
| --- | --- | --- |
| Rust source lines | 440,618 | 245,126 |
| AI roles | 8 | 3 |
| Lifecycle phases | 16 (+11-state stage machine) | 9 |
| Configuration fields | 277 (`auto.json` v2) | 58 (`team.json` v3) |
| Engine shared-state fields | 50 | 12 |
| Persisted file families for unattended work | 10 | 3 + `team.json` |
| Top-level CLI commands | 29 | 25 |
| Integration test suites | 12 | 4 |

## 2. What was built

- `src/mission.rs`: the mission record (permanent UUID v7 identity, full
  objective, roadmap, authorization, assignments with reviews and findings,
  disputes, Lead decisions, verification records, jobs, checkpoints, sessions,
  per-role accounting, human requests, recovery attempts, metrics, in-flight
  dispatch, archived legacy fields).
- `src/orchestrator.rs`: the pure controller `step(mission, input, policy,
  now) -> Vec<Action>`. Verification before review; revise rounds; dispute on
  a repeated blocking finding, exhausted rounds, Advisor escalation or Coder
  disagreement; Lead verdicts mapped to actions; temporary assignments
  returning to their parent; bounded evidence rounds, restarts, identical
  recovery attempts, idle turns, verification failures; budget checks before
  every dispatch; human requests only for authorization boundaries.
- `src/mission_store.rs`: atomic `mission.json` with a previous-version
  fallback, append-only checksummed `events.jsonl` with torn-tail quarantine,
  a store lock that replaces only a dead owner's lock, and an archive.
- `src/mission_runtime.rs`: dispatches the Coder through the ordinary agent
  loop, consults the Advisor and Lead through `advisor::Service::ask` on
  worker threads, runs verification commands as monitored background jobs,
  computes the implementation digest a verification covers, checkpoints with
  Git provenance, rotates sessions with a handover built from the record,
  classifies failures, re-dispatches interrupted work on restart, and serves
  `goshcoder git` on the mission's Git state.
- `src/team.rs`, `src/setup_wizard.rs`: `team.json` schema 3 with validation
  (independence of Advisor and Lead from the Coder, project files that cannot
  widen budgets, Git permissions or billing) and the nine-step wizard.
- `src/briefs.rs`: role briefs and lenient parsers for Advisor verdicts, Lead
  decisions and Coder markers.
- `src/mission_cli.rs`, `/mission`: start, run (headless, bounded by turns or
  minutes), status, pause, resume, abandon, decide, archive, log, team,
  migrate.
- `src/mission_sidebar.rs`: the redesigned sidebar from the record and the
  activity tracker.
- `src/migration.rs`: non-destructive migration from 2.3.x and 2.4.x with a
  preview of every conflict.
- `src/provider_failure.rs`, `src/roadmap.rs`, `src/file_lock.rs`: failure
  classification, roadmap parsing, and the cross-process configuration lock.

## 3. Production failures and how 3.0 answers them

| Failure in the GoshDOS history | Cause in 2.4.x | 3.0 |
| --- | --- | --- |
| Paused on advisor objection #99 | a technical objection reached the human | objections are inputs; a dispute goes to the Lead, never to the human |
| Arbitration never used | gated behind a probabilistic standoff decision | dispute rules are deterministic and the Lead is dispatched by the controller |
| Lost Ralph identity (`goshdos-next` orphaned by `auto-task-1`) | loop identity tied to session lineage | mission identity is a UUID in the record; sessions are a list inside it |
| Stale background jobs blocking exit | jobs persisted as active forever | monitored jobs with honest terminal statuses; interrupted jobs rerun |
| Hardening exit failure | separate phase with its own gates | corrective work is a temporary assignment that returns to its parent |
| Repeated authorization requests | scope decisions re-asked | human requests only for recorded authorization boundaries; answers are recorded |
| Persistence failures (64 KiB refusal, torn state) | size limits and single-file state | atomic record with previous-version fallback and an append-only journal |
| Conflicting limits (`advisor.json` vs `auto.json`) | two configurations | one `team.json`; the migration reports each conflict |
| Temporary assignment replacing the parent mission | objective overwritten | the parent is restored by the controller when the temporary assignment ends |
| Repeated identical recovery | unbounded retries | identical attempts are counted; the Lead is asked at the bound |

## 4. Verification

### 4.1 Automated

All on Linux (WSL 2, Rust 1.100.1); records in `docs/evidence/`.

| Check | Result |
| --- | --- |
| `cargo test --locked --all-targets` at the Phase 2 tree | 1,241 unit tests passed, 2 failed (a version-format test and a lock-count bound; both fixed in `a0c8b23` and passing alone); integration suites 30 + 25 + 2 + 3 passed |
| `cargo clippy --locked --all-targets -- -D warnings` | clean at `a0c8b23`, `7d26de3`, `81331fb` and on the uncommitted phase-claim fix |
| `cargo fmt --all -- --check`, `cargo audit` | clean; audit reports no vulnerabilities and three allowed yanked-crate warnings inherited from 2.4.3 |
| After `81331fb` | 37 unit tests of the changed modules and the mission_e2e suite passed |
| Complete rerun of the whole suite after the last code commits | **not done**: the run was stopped by the host for memory pressure and, per its instruction, not restarted without the operator |
| Hermetic rerun (AWS probe variables set) | **not done** for the same reason |

`tests/mission_e2e.rs` runs the real binary against the stand-in agents in
`tests/agents/programs/` and exercises: Coder completion claim, Advisor
objection, repeated objection, dispute, Lead decision (corrective work),
corrective work verified and approved, managed verification runs, a local
Git checkpoint, mission completion with zero human requests, and a restart
mid-mission that keeps the mission's identity and finishes it.

### 4.2 Migration on sanitized production state

The production GoshDOS 2.4.x state (763,384 bytes; phase paused on advisor
objection #99; 56 findings; 20 background jobs; a suspended Ralph loop; the
objective truncated to 4,000 characters) was copied to an isolated agent
directory with `auth.json` excluded, the advisor account label replaced, and
nine key-like strings redacted. The workspace is a local clone of the
GoshDOS repository at `4a3921c` with the ignored `.ralph/` files copied in.

On Linux (debug binary) and on native Windows (release candidate binary) the
preview mapped the `sustained` profile to Coder `muse-code/muse-ember-1.1`
(max), Advisor `claude-code/opus` (xhigh) with the `advisor.json` fallback,
and Lead `codex-cli/default` (xhigh); carried the $100 budget, local
checkpoints and the 15-assignment or 3-hour audit cadence; recovered the
full 4,131-character objective from `.ralph/auto-task-1.md`; carried 23
findings (1 blocking) into a first corrective assignment; inherited 16
iterations; and listed eleven conflicts between the six profiles and
`advisor.json`. Applying wrote a 44,752-byte mission record whose journal
begins with the complete legacy state, left the 2.x files untouched, and
`mission status` read the mission back in phase Working on the carried
assignment. The roadmap collapsed to one phase because the GoshDOS
`ROADMAP.md` has a single level-two heading and no checklist.

The Windows run used the cross-built release binary from an isolated
`GOSHCODER_AGENT_DIR`; afterwards the production agent directory still had
no `team.json` and no `missions/`, and the legacy state and billing digest
files in the fixture kept their original timestamps. `goshcoder git status`
on the mission runtime reported the fixture clone's branch and a clean
worktree with no authorization for the repository, as expected for
`local-checkpoints`.

### 4.3 Live three-model acceptance on native Windows

Setup and log: `docs/evidence/artifacts/live-acceptance-windows.md`.
Three installed, signed-in coding agents in the three roles (Coder Muse
Code, Advisor Claude Code, Engineering Lead Codex), an isolated agent
directory, a $0 metered budget, a Python workspace with a seven-phase
roadmap, managed verification through the workspace's test suite.

The first `mission start` exposed a defect: a $0 budget with nothing spent
was treated as exhausted and the mission asked the human at once (fixed in
`81331fb`). On the fixed binary, `goshcoder mission run` ran headlessly for
about 28 minutes before the host stopped it for memory pressure. In that
time the Coder implemented phases 1 and 2; each claim was verified by the
managed command, reviewed by the Advisor (proceed, four non-blocking
findings each), finished and checkpointed by GoshCoder (`2a203c3`,
`4aa4c28`; the Coder itself committed nothing, as instructed). Phase 3 was
claimed and under review when the process stopped; the record holds the
Advisor dispatch in flight and the workspace tests pass on the uncommitted
phase-3 work, so a restart resumes at the review. No human request, no
recovery attempt, no fallback, no session rotation; 5 role calls; $0
metered.

Not exercised live: the Engineering Lead. No dispute arose in 28 minutes
and none was fabricated; the Lead's path is covered by the end-to-end
suite with stand-in agents, not by a live model. A second defect was seen
in `mission status`: a phase the Coder reported complete was counted
before review (see section 5).

### 4.4 Unattended workload

**Not performed.** The eight-hour run requires a background process on the
acceptance machine. The host stopped the 30-minute smoke and the parallel
build chain for low system memory (2.7 GB free of 15.7 GB with the three
agents and the WSL build running) and instructed that stopped background
work not be restarted without the operator. The launcher
(`mission run --max-minutes 510` in the live workspace, followed by a
metrics snapshot) is ready; the mission record resumes from the phase-3
review. Until that run exists there is no measured figure for sustained
autonomous operation, human-request rate per hour, or long-run memory.

### 4.5 Performance comparison with 2.4.3

Measured on the acceptance laptop (AMD Ryzen 5 7430U, 15.4 GB, Windows 11
Pro) with an isolated empty agent directory for each binary; medians of 11
runs for `version` and 5 for the others; details and limits in
`docs/evidence/artifacts/performance-comparison-windows.txt`.

| Measure | 2.4.3 (installed) | 3.0.0 (release candidate) |
| --- | --- | --- |
| Binary size | 30.0 MB | 22.8 MB |
| `version` start-to-exit | 1,091 ms | 250 ms |
| `providers` | 1,065 ms | 243 ms |
| Status command | 1,077 ms (`auto status`) | 295 ms (`mission status`) |
| Idle line-mode working set after 8 s | 27.7 MB | 24.9 MB |
| GoshDOS unattended state on disk | 763,348 B | 44,795 B record (+767 KB journal holding the legacy state) |

The binaries come from different toolchains (the MSVC-built installer
against a zig-linked GNU target), so size and startup are not purely an
engine effect. Live per-turn latency is dominated by the models and was not
compared.

## 5. Decisions and deviations

- The manifest version is `3.0.0`; a `-rc` suffix breaks the version-format
  test and the installers' assumptions. The release-candidate status is a
  documentation statement; nothing is tagged or published.
- The interactive advisor keeps existing for ordinary sessions and is told
  through a probe to leave mission turns alone.
- Verification evidence from the Coder's own runs is accepted only when the
  policy tracker recorded them as fresh and passing; configured managed
  commands are the recommended evidence and the migration warns when none is
  configured.
- The live acceptance workload is Python rather than Rust because the
  native Windows toolchain has no MSVC linker; verification runs
  `python -m unittest discover -s tests` natively.
- Three pre-existing Windows-target compiler warnings in `aperture.rs`,
  `catalog.rs` and `omniroute.rs` (unused variables in cfg-split code) and one
  `clashing_extern_declarations` warning predate 3.0 and are untouched.
- `cargo audit` reports no vulnerabilities and three allowed yanked-crate
  warnings (serde 1.0.229 and serde_derive 1.0.229) inherited from the 2.4.3
  lockfile.
- **Phase-complete markers are claims.** The live run showed
  `mission status` counting a roadmap phase complete as soon as the Coder
  emitted `<phase-complete>`, before verification and review. The fix
  (record the marker on the assignment; move the roadmap when that
  assignment finishes) with its controller test is applied in the working
  tree and passes clippy; its test run and commit were in the chain the
  host stopped, so it is **uncommitted** at the time of this report.

## 6. Not verified, and why

- The eight-hour unattended run and its metrics (section 4.4).
- The complete test suite after the last code commits, and the hermetic
  rerun (section 4.1).
- The Engineering Lead with a live model (section 4.3).
- The phase-claim fix: applied and clippy-clean, tests not run, not
  committed (section 5).
- The mission sidebar screenshot: the fullscreen session was not opened on
  the live mission after the stop, so the README and user guide still show
  the 2.4.0 sidebar image; the nine-step wizard screenshots are recaptured
  from the release candidate.
- Cross-platform CI on GitHub Actions: the branch has not been pushed to the
  GitHub remote because the release-candidate policy defers publication to
  the operator. The Linux checks CI would run were run here (section 4.1);
  the macOS and Windows runner results are not available.
- Live behavior of coding-agent versions other than the installed ones, and
  of the eight ACP-driven agents, in the three roles.
- Line mode does not drive missions; the fullscreen session and
  `goshcoder mission run` do.

Documentation validation did run: `goshdocs check --strict` (GoshDocs
0.1.0, standard 1.0, cli profile) on the 3.0 tree reports no errors; see
`docs/evidence/documentation-validation.evidence.yaml`.

## 7. Rollback and handover

The 2.4.3 binary at `%LOCALAPPDATA%\\Programs\\goshcoder\\goshcoder.exe`, the
production `~/.goshcoder/agent`, `auto.json`, `advisor.json` and the GoshDOS
workspace were not modified. To adopt 3.0: install the release-candidate
binary beside 2.4.3, run `goshcoder mission migrate` in the workspace,
review the conflicts, set `verification.commands`, then `--apply`. To roll
back: run the 2.4.3 binary; its files are intact.
