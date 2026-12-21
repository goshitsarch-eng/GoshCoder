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

<!-- pending: final Linux gate numbers (ordinary and hermetic), clippy, audit, fmt -->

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

<!-- pending -->

### 4.4 Unattended workload

<!-- pending -->

### 4.5 Performance comparison with 2.4.3

<!-- pending -->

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

## 6. Not verified, and why

- Cross-platform CI on GitHub Actions: the branch has not been pushed to the
  GitHub remote because the release-candidate policy defers publication to
  the operator. The Linux checks CI would run (build, tests twice, rustfmt,
  clippy, audit) were run here; the macOS and Windows runner results are not
  available.
- Documentation validation with the GoshDocs CLI: not installed on the
  workstation; rules were applied by hand.
- Live behavior of coding-agent versions other than the installed ones, and
  of the eight ACP-driven agents, in the three roles.
- Line mode does not drive missions; the fullscreen session and
  `goshcoder mission run` do.

## 7. Rollback and handover

The 2.4.3 binary at `%LOCALAPPDATA%\\Programs\\goshcoder\\goshcoder.exe`, the
production `~/.goshcoder/agent`, `auto.json`, `advisor.json` and the GoshDOS
workspace were not modified. To adopt 3.0: install the release-candidate
binary beside 2.4.3, run `goshcoder mission migrate` in the workspace,
review the conflicts, set `verification.commands`, then `--apply`. To roll
back: run the 2.4.3 binary; its files are intact.
