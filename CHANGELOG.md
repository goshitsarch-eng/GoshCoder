# Changelog

All notable changes to GoshCoder are documented in this file.
For detailed technical handoff notes and earlier release history back to `0.7.0`, see [`CONTINUE.md`](CONTINUE.md) and [`docs/reference.md`](docs/reference.md).

## [2.3.2] - 2026-12-12

Live-integration defect investigation and reliability hardening release following the first real-world Intelligent Auto Mode deployment against GoshDOS (`ff8fd97`). Strictly scoped to correctness, integration safety, and configuration usability with zero unrelated feature additions.

### Live Integration Root Cause & Corrective Hardening

- **Mandatory Validated Audit-Result Contract (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`, `src/runtime.rs`, `src/agents_relay.rs`, `src/main.rs`):**
  - **Root cause fixed:** In `2.3.1`, executors had no structured audit-result submission tool (`submit_audit_result`), Stage 2 prose reports left `auditFindings` empty, `AuditComplete` treated empty findings as proof of a clean audit, ran before audit-phase advisor review, and misreported a `17%` Jev fallback as `accepted` while transitioning `audit -> sustained` (`Implementation`).
  - Added the explicit 9-state `AuditCompletionStatus` contract (`in-progress`, `incomplete`, `interrupted`, `result-unavailable`, `result-malformed`, `completed-with-confirmed-findings`, `completed-clean`, `completed-with-suspected-findings`, `awaiting-review`), `StructuredAuditFinding`, `AuditResultRecord`, and strict validator `validate_audit_result_submission` (rejecting empty findings without explicit `completed-clean`, contradictory clean + confirmed findings, duplicate finding IDs, and malformed JSON while separating non-defect `roadmapRecommendations` cleanly).
  - Exposed `submit_audit_result` and `resolve_audit_findings` natively and over the external coding-agent MCP relay (`src/agents_relay.rs`), plus versioned (`goshcoder-audit-result-v1` / `goshcoder-hardening-resolution-v1`) and unversioned fenced JSON fallback ingestion.
  - Narrative-only or malformed Stage 2 turns now trigger up to 2 bounded clarification attempts, preserve the auditor's original narrative excerpt, refuse to declare the audit clean, never invoke `AuditComplete`, pause safely in the `audit` profile, and cause non-interactive `goshcoder run` to exit non-zero.
- **Deterministic Hardening Gate & Honest Confidence Enforcement (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`):**
  - Confirmed blocking findings deterministically force `Hardening` (`DecisionAuthority::DeterministicPolicy`, recorded as `deterministic-policy` rather than `accepted`) regardless of Jev's recommendation or confidence score; unavailable, over-budget, or unauthorized-billing-change hardening profiles pause safely and never fall back to sustained feature development.
  - Enforced exact `<` vs `>=` threshold boundaries on both `decision.confidenceThreshold` and `decision.highImpactConfidenceThreshold`, distinguishing `accepted` (`jev-validated`), `deterministic-policy`, `paused-low-confidence`, and `fallback-low-confidence`.
  - Required zero open blocking findings plus fresh reliable passing verification checks (`resolve_audit_findings` + reliable verifying command) before exiting `Hardening` to `Implementation`.
- **Mandatory Audit-Phase Advisor Review Ordering & Opt-In Substitute Advisor (`src/advisor.rs`, `src/advisor_policy.rs`, `src/advisor_runtime.rs`, `src/advisor_ui.rs`, `src/main.rs`):**
  - Enforced mandatory audit-phase advisor review (`review_audit_phase`) inside `audit` *before* permitting `AuditComplete`; `revise` verdicts reset submission ingestion (`record_audit_advisor_revision`) so the auditor must submit an updated structured result and pass fresh advisor re-review (`proceed`) before exiting audit.
  - Prevented profile transitions from weakening or bypassing pending advisory reviews (`apply_profile_override` / `restore_override_config` update `tracker.configure` and guard pending reviews) and ensured `Agent::should_yield_before_follow_up` yields before `Advisor gate:` turns.
  - Implemented opt-in advisor availability recovery (default unchanged: pause): `retryOnTimeout` (default `false`), explicit `fallbackAdvisors` (`--advisor-fallback`), and opt-in `allowArbitratorAsSubstituteAdvisor` (default `false`, CLI `--allow-arbitrator-substitute`) capable of completing Step 2 of a two-step consultation while preserving Step 1's independent assessment, automatically returning to the primary advisor on the next consultation, and strictly prohibiting substitute self-arbitration via `NonArbitrableReason::SubstituteAdvisorConflict`.
- **Provider-Specific Thinking Effort & Usability (`data/catalog_extra.json`, `src/catalog.rs`, `src/agents.rs`, `src/agents_muse.rs`, `src/auto_config.rs`, `src/auto_ui.rs`):**
  - Added `muse-code/muse-wonder-full-1.0` (`minimal`..`max`, 1M context) and preserved `over_api` `reasoning` & `thinkingLevelMap` capabilities on coding-agent models so Muse `max` validates cleanly on `muse-ember-1.1` and `muse-wonder-full-1.0` while unsupported values (e.g., `muse-spark-1.2` `max` or `gemini-neon-latest` `max`) are cleanly rejected and requested vs. effective effort is explicitly reported when clamped.
  - Added independent thinking-effort selection for Executor, Advisor, Fallback Advisor, Arbitrator, and Summarizer in both the `/auto` TUI profile editor and CLI (`--thinking`, `--advisor-thinking`, `--advisor-fallback-thinking`, `--arbitrator-thinking`), with strict rejection of unknown CLI flags.
- **Synchronized Live UI Labels, Ralph Mission Continuity & `2.3.1` Session Recovery (`src/auto_runtime.rs`, `src/ralph.rs`, `src/session.rs`, `src/auto_ui.rs`, `src/main.rs`):**
  - Synchronized live session titles, main header (`TitleMemo`), Auto Mode sidebar, open `/auto` panel, and `/status` across all lifecycle phases while keeping archived session labels historical.
  - Added `ralph::Store::suspend_for_phase` and `resume_preserving_iteration`, mission-level Ralph authorization after initial audits, ownership transfer on session rotation, and automatic Ralph continuation prompt dispatch upon returning from audit or hardening to `Implementation` (preserving exact iteration counts with zero competing loops).
  - Added automatic detection of legacy `2.3.1` unvalidated `audit-complete -> implementation` states plus `/auto audit status|recover|submit <file.json>` (`goshcoder auto audit ...`) to recover existing sessions without losing transcripts/budgets or inventing findings.

### Verification, 40-Item Audit Matrix, Stress & Continuous 2-Hour Soak

- **Automated & Cross-Platform Verification:** **1,241 passing tests** across ordinary and hermetic runs (`1,164` unit + `30` Aperture + `7` `auto_mode` + `10` `auto_mode_audit_matrix` covering all 40 matrix scenarios including exact before/after GoshDOS `ff8fd97` reproduction + `3` `auto_mode_hardening` + `25` `driven_agents` + `2` `mcp_servers`; `0` failures), `cargo fmt --check`, `cargo check`, `cargo clippy -D warnings`, installer syntax & release packaging checks, and 7 cross-platform GitHub Actions CI jobs.
- **Extended Compiled-Binary Stress (`51.86 s`, `276/276` jobs, `0` errors):** `1,040` exact Ralph iterations (with 2 mid-Ralph periodic audits per mission), `490` profile transitions, `237` context transitions, `182` audit cycles (`55` blocking -> 100% deterministic `Hardening` despite 17% Jev confidence, `82` explicit clean, `30` prose-only/malformed -> `0` declared clean), `70` low-confidence checkpoints, `55` verified hardening cycles, `145` advisor consultations (including `15` `revise -> proceed` re-reviews), `30` advisor availability failures, `30` authorized substitute recoveries, `30` restart/2.3.1 recoveries, `30` live `SIGTERM`/`SIGINT` cancellations.
- **Continuous Uninterrupted Compiled-Binary Soak (`123.01 min` / `7,380.69 s`, `0` errors, `0` anomalies):** `3,978` cycles, `9,940` exact Ralph iterations (`0` duplicate loops), `6,715` profile transitions, `3,979` context transitions, `2,487` audit cycles (`1,492` blocking -> `1,492` verified hardening cycles, `249` clean, `498` missing/malformed rejected with `0` declared clean), `1,740` low-confidence checkpoints, `2,736` advisor consultations (`498` `revise -> proceed` cycles), `248` advisor availability failures, `249` authorized substitute recoveries, `497` restart/2.3.1 recoveries, `497` live `SIGTERM`/`SIGINT` cancellations, `497` zero-budget checks, `0` incorrect lifecycle transitions, `0` lost findings, `0` orphans, `0` state corruptions, flat `26.53 MB` median / `27.74 MB` max RSS (`30,419` `/proc` samples), `11.78%` mean child CPU, `14` median / `22` max FDs, `6` median / `10` max threads, `3,479` persistent session archives (`61.74 MB`), `267.1 ms` p50 transition latency. *(Verified against realistic loopback HTTP servers; live third-party provider acceptance remains user-executed via `docs/auto-mode-guide.md`.)*

### Documentation & Configuration

- Updated `README.md`, `CHANGELOG.md`, `CONTINUE.md`, `docs/auto-mode-guide.md` (including the 38-command validated Windows PowerShell engineering-department setup script, `2.3.1` GoshDOS session recovery steps, and 15-item live-provider acceptance checklist), `docs/guide.md`, `docs/reference.md`, and rebuilt `docs/handbook/index.html`; corrected inaccurate `"zero overhead"` and `"encrypted-permission auth.json"` statements.

## [2.3.1] - 2026-12-12

Independent engineering audit, comprehensive reliability hardening, security strengthening, performance optimization, and complete documentation update under strict feature freeze (21 confirmed defects resolved across 17 source/test files and documentation).

### Defect Corrections & Reliability Hardening

- **Exact Ralph Iteration-Limit Enforcement (`src/ralph.rs`, `src/auto_runtime.rs`):**
  - Fixed the `501/500` and `106/105` off-by-one discrepancy: `Store::advance` now completes at exact `iteration == max_iterations` without incrementing past the ceiling, and `AutoRuntime::ensure_ralph_loop` preserves `ralphMaxIterations: 0` (unlimited) instead of clamping to `1`. Verified across `1, 2, 5, 50, 100, 500`, restarts, ownership transfers, and `5,078` combined stress + soak iterations with zero overshoots.
- **TypeSafe Jev Client & Validation Hardening (`src/decision.rs`):**
  - Corrected optional TypeSafe long-context header to `TypeSafe-Danger-Zone-Long-Context: true`; marked `RedirectRefused` (`3xx`) and permanent `402`/`404` non-retryable (preventing bearer token re-transmission on hostile redirects); added HTTP `200` JSON `Content-Type` validation and `MAX_RESPONSE_BYTES` (`4 MiB`) bounds on `list_models`; rejected duplicate JSON keys, unexpected decision IDs, and inconsistent `choice`/`score` probabilities; fixed cache generation-epoch invalidation race and OpenRouter/TypeSafe model ID normalization.
- **Configuration, Trust Boundaries & Secret Scanning (`src/auto_config.rs`, `src/auto_ui.rs`):**
  - Implemented recursive deep merging for `/trust`-gated project overrides (preventing sibling budget caps from being clobbered), pre-mutation validation in `AutoStore::set`, safe fallback to `Manual` on unsupported future `version > 1`, explicit zero (`0`) budget preservation, DFS cycle detection for `fallbackProfiles`, scope isolation on `import_bundle` and rubric edits, `0o700` agent directory permissions, Jev executor rejection, and expanded secret-pattern scanning on portable export/import.
- **Independent Context Summarizer Hardening (`src/summarizer.rs`):**
  - Added 128 KiB raw response cap before JSON parsing, complete `AuthoritativeState::redacted` coverage, handover envelope tag-breakout neutralization, strict 12-key narrative schema rejection of unexpected keys, and stronger contradiction checks (missing objectives, conflicting git SHAs, fabricated passing tests even with zero recorded checks, false completion claims, altered Ralph/budget/permission claims).
- **Lifecycle State Machine, Two-Stage Audit Isolation & Transactional Rollback (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`, `src/advisor_policy.rs`, `src/advisor_runtime.rs`, `src/agent.rs`, `src/turns.rs`, `src/main.rs`):**
  - Enforced strict 16-state lifecycle transitions (including preserving pre-pause phase on pause/resume, guarding `Paused`/`Blocked`/`Cancelled`/`Completed` re-entry, requiring fresh passing verification checks on `HardeningComplete`, deferring switches during active background checks, and enforcing `rotation.enabled` and `rotation.max_rotations_per_task` on follow-up decisions).
  - Fixed two-stage independent audit isolation: Stage 1 captures and preserves prior engineering handover out-of-band without exposing subjective conclusions to the Stage 1 session, cannot be skipped directly to `Hardening`/`Implementation`, and automatically executes Stage 2 comparison immediately after Stage 1 completes.
  - Aligned `LifecyclePhase` canonical serde (`independent-audit-stage-1`/`-2`) with legacy `2.3.0` deserialization aliases (`independent-audit-stage1`/`2`).
  - Completed transactional rollback across session, model, advisor overrides, archive list, and Ralph ownership (preserving `LifecyclePhase::Paused` when failure policy intentionally paused), and aligned summarizer budget exhaustion with `budgets.onExhausted` (`pause` vs `apply-authorized-fallback` + `authoritative-state-only`) with zero over-budget calls.
  - Completed 8-role + per-profile budget accounting (`audits`, `specialist`, `advisor`, `arbitrator`, `executor`, `decisionEngine`, `summarizer`, `totalTask`).
  - Fixed `Agent::run_queued_messages()` to honor `should_yield_before_follow_up()` (enabling mid-Ralph Auto Mode checkpoints without affecting Manual Mode) and added `Agent::pop_next_follow_up()` so queued follow-ups are dequeued FIFO without dropping subsequent items.
  - Hardened shadow evaluation loopback host validation against prefix-match spoofing (`http://localhost.evil.com`), wired context rotation hysteresis & live external agent occupancy, and marked the `[ACTIVE]` profile in `/auto profiles` and the TUI.
- **Performance & Cross-Platform CI (`src/auto_runtime.rs`, `src/catalog.rs`, `tests/driven_agents.rs`):**
  - Consolidated `read_git_snapshot` from 3 sequential `git` forks into 1 lock-free `git --no-optional-locks status --porcelain=v2 --branch` with `GIT_TERMINAL_PROMPT=0` (delivering a 7–10% Auto Mode latency improvement with zero Manual Mode regression).
  - Fixed macOS `O_NONBLOCK` socket inheritance in `tests/driven_agents.rs` and guarded a parallel `COMMAND_TEST_LOCK` test race in `src/catalog.rs` across Unix and Windows.
  - Updated `Cargo.toml`, `Cargo.lock`, `Makefile`, `install.sh`, and `install.ps1` consistently to `2.3.1`.

### Verification, Stress, Memory & 2-Hour Soak Campaign

- **Automated & Cross-Platform CI:** **1,226 passing tests** (`1,159` unit + `30` Aperture + `7` `auto_mode` + `3` `auto_mode_hardening` + `25` `driven_agents` + `2` `mcp_servers`; `0` failures; `2` ignored perf benchmarks that also pass when run explicitly), `rustfmt`, `clippy -D warnings`, `cargo audit` (`0` vulnerabilities across 341 crates in CI), installer checks, and Linux/macOS/Windows CI builds & release archives.
- **Extended Compiled-Binary Stress (`160.29 s`, exit `0`):** `1,018` exact-limit Ralph iterations (`1/2/5/50/100/500/180/180`, 100% exact match), `142` profile transitions, `116` context transitions (`32` compact + `84` fresh), `26` two-stage audits (`0` Stage-1 leaks, `26/26` Stage-2 restored), `26` verified hardening cycles, `78` advisor consultations, `26` arbitrations, `54` injected provider failures, `27` injected summarizer failures, `64` tool-less summarizer calls (`0` tools leaked), `27` restart recoveries, `26` mid-request cancellations, `0` orphans, `0` corruptions, `0` unexplained errors.
- **Memory Growth Profiler:** Single long-lived release process across `245` turns and `142` archived rotations plateaued at `28.89 MB` RSS (`VmHWM = 29.36 MB`, `0.00 MB` growth over final 40 turns, flat `5` threads, flat `11` FDs, `history` capped at `200`).
- **Continuous 2-Hour Uninterrupted Compiled-Binary Soak (`122.02 min` / `7,321.26 s`, exit `0`):** `925` orchestration cycles, `1,850` interactive turns, `10` controlled `-continue` restarts (alternating TypeSafe Direct & OpenRouter Decisions), `4,060` exact Ralph iterations (`232` loops), `2,543` profile transitions, `1,233` context transitions, `231` two-stage audits (`0` leaks), `231` hardening cycles, `693` advisor consultations, `231` arbitrations, `3,006` Jev decisions, `1,079` tool-less summarizer calls (`0` tools), `308` injected provider + `308` injected summarizer faults, `231` budget exhaustion checks, `231` crash recoveries, `27.17 MB` median / `28.12 MB` max / `26.86 MB` final RSS, `0.40%` median CPU, `8–12` FDs, `4–7` threads, `0` duplicates, `0` corruptions, `0` orphans, `0` unexplained failures (verified against deterministic loopback servers and stand-in agents; live third-party provider acceptance remains user-executed via `docs/auto-mode-guide.md`).

### Documentation

- Created **[docs/auto-mode-guide.md](docs/auto-mode-guide.md)**: complete Practical Auto Mode User Guide (setup, safe evaluation, Full Auto operation, troubleshooting), Tiered AI Engineering methodology, 13-item live-provider acceptance checklist + live Jev evaluation procedure, and GoshDOS orchestration readiness assessment.
- Audited and corrected `README.md`, `docs/reference.md`, `docs/guide.md`, `docs/handbook/index.html`, `CONTINUE.md`, and in-app `/auto` / `goshcoder auto --help` text (all 113 internal links and worked `auto.json` examples validated).

## [2.3.0] - 2026-12-11

### Intelligent Auto Mode & TypeSafe Jev Decision Engine (Optional, Disabled by Default)

- **Dedicated Structured Decision Engine (`src/decision.rs`, `src/catalog.rs`):**
  - Integrates the actual **TypeSafe Jev** structured decision model via `POST https://api.typesafe.ai/v1/systemone` (`GET /v1/models`) and OpenRouter `POST https://openrouter.ai/api/alpha/decisions` (`~typesafe/jev-latest`) / `POST /api/v1/systemone`.
  - Uses batched structured decision primitives (`choice`, `score`, `noul`) with calibrated probability/confidence handling, bounded LRU caching (`MAX_DECISION_CACHE_ENTRIES = 64`), optional opt-in `x-typesafe-long-context: true`, bounded retries on HTTP `429`/`529`/`5xx`, no retries on `401`/`403`/`400`/`422`, strict HTTP redirect refusal (preventing bearer token leakage), and secret redaction via `Redactor`.
  - Explicitly rejects `typesafe/jev-router` (proxy router) and never uses Jev for free-form context summarization or tool execution.
- **Operating Modes & Layered Configuration (`src/auto_config.rs`):**
  - Three operating modes: **Manual** (default — zero Jev calls, zero Auto Mode overhead, hidden sidebar block, 100% backward compatible), **Assisted Auto** (stages consequential transitions for `/auto approve` / `/auto reject`), and **Full Auto** (applies permitted transitions automatically within configured policy, permissions, billing pins, and budgets).
  - Global `~/.goshcoder/agent/auto.json` (`0o600`, atomic write) with `/trust`-gated project overrides in `.goshcoder/auto.json`, reusable `EngineeringProfile` definitions (supporting both native API models and all 11 official coding-agent bridges), customizable 15-category / L1–L5 complexity / 4-risk classification rubrics, and credential-free portable export/import (`/auto export`, `/auto import`) with strict embedded-secret rejection.
- **Independent Inexpensive Context Summarizer & `HandoverV1` (`src/summarizer.rs`):**
  - Independently selectable generative model strictly separated from executor, advisor, arbitrator, and Jev (rejects Jev models and unsupported bridges).
  - Enforces **zero tools** (`tools: []`), zero shell/MCP access, input & output secret redaction, large-history middle truncation, schema validation, and contradiction detection against Rust's verbatim `AuthoritativeState`.
  - Configurable failure policies (`authoritative-state-only`, `pause`, `abort-transition`) with bounded retries and immediate cancellation.
- **Engineering Lifecycle Orchestration & Transactional Transitions (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`, `src/session.rs`, `src/ralph.rs`, `src/advisor_runtime.rs`, `src/compaction.rs`):**
  - Persistent 16-state lifecycle machine (`~/.goshcoder/agent/auto/state-<hash>.json`, bounded history and archive indexes, corrupted-state recovery) supporting initial task classification, follow-up continuity detection, automatic non-duplicating Ralph activation & ownership transfer (`transfer_ownership`), three context strategies (`continue`, `compact`, `fresh_session`) driven by active context occupancy with hysteresis and cooldowns, two-stage isolated independent audits (`IndependentAuditStage1` withholding prior executor conclusions -> `IndependentAuditStage2` comparison via `SessionRuntime::append_context_message`), feature-freeze hardening -> automatic return to sustained development, and bounded specialist escalation distinguishing genuine stalls from productive work, active background checks, or outages.
  - 13-stage transactional model & session switching serialized by an exclusive lock with a write-ahead `TransitionJournal`, non-destructive session archival (previous `.jsonl` files are never deleted), atomic rollback on destination failure, and deterministic restart recovery on `-continue`.
  - Eight independent role/task budgets (`executor`, `advisor`, `arbitrator`, `decisionEngine`, `summarizer`, `specialist`, `audits`, `totalTask`) strictly separating metered API spend from subscription/agent-login usage and blocking unauthorized billing-arrangement changes on fallback unless `allowBillingChangeOnFallback: true`.
- **Commands, CLI, Interactive TUI & Evaluation (`src/auto_ui.rs`, `src/state.rs`, `src/ui.rs`, `src/main.rs`, `src/runtime.rs`):**
  - Full `/auto` slash command family (`/auto`, `on`, `off`, `manual`, `assisted`, `full`, `status`, `settings`, `profiles`, `rubric`, `history`, `explain`, `test`, `shadow`, `approve`, `reject`, `pause`, `resume`, `override`, `reset`, `export`, `import`), top-level `goshcoder auto <subcommand>` CLI, `-auto[=manual|assisted|full]` flag, 4-tab interactive configuration panel (`Settings`, `Profiles`, `Rubric`, `History`) usable down to `80×24`, and concise Auto Mode sidebar (hidden in Manual Mode).
  - Non-executing dry-run evaluation (`/auto test <prompt>`) and shadow evaluation (`/auto shadow [n]`, gated by `decision.allowShadowExternal` for remote endpoints).

### Verification, Benchmarks & Documentation

- Expanded automated coverage to **1,204 passing tests** across standard and hermetic runs (1,140 unit tests + 30 Aperture + 7 full-binary Auto Mode CLI/chat/OpenRouter/Muse bridge tests in `tests/auto_mode.rs` + 25 driven-agent + 2 MCP tests), fixing four genuine defects discovered during testing (summarizer `call_once` degradation bypass, elapsed-time audit trigger guard, `DecisionProvider` canonical serde serialization, and `IndependentAuditStage1` -> `IndependentAuditStage2` post-turn progression).
- Executed a full compiled-binary 105+ iteration orchestration simulation (`106` completed Ralph iterations, `258` Jev calls with 15 injected 429/529 retries, `15` tool-less cheap summarizer calls with injected 503 degradation, `4` two-stage audit cycles + `4` hardening cycles + automatic return, `9` advisor consultations, `4` independent arbitration verdicts, stand-in `muse-code` bridge switch, `2` `SIGTERM` + `-continue` recoveries, budget exhaustion enforcement, `0` orphans, `~31 MB` flat RSS) and a continuous **60.76-minute (`3,645.5 s`) compiled release-binary soak test** (`1,112` steps, `501` Ralph iterations across 1 loop with `0` duplicates, `1,819` Jev calls with 62 injected 429/529 retries, `5,420` chat calls, `47` tool-less summarizer calls with 3 injected 503 faults, `93` advisor consultations, `62` independent arbitrations, `4` `SIGTERM` + `-continue` recoveries, `0` state corruptions, `0` errors, `0` orphans, `14` median / `15` max open FDs, `36.3 MB` median / `65.8 MB` max RSS, `3.04%` mean CPU, `31` preserved session archives totaling `5.89 MB`; verified against deterministic loopback servers and stand-in agents with no live third-party credentials consumed).
- Measured before-and-after release benchmarks vs `2.2.0`: zero startup or Manual Mode latency regression (`goshcoder version`: `2.96 ms` vs `3.31 ms`; `providers`: `34.76 ms` vs `38.57 ms`; `models openai`: `25.67 ms` vs `26.75 ms`; `sessions list`: `2.96 ms` vs `3.36 ms`; Manual vs 7-profile Auto startup: `65.39 ms` vs `65.57 ms`; idle chat RSS `25.3 MB`; cached TUI frame draw `2.41 ms`).
- Updated `README.md`, `docs/guide.md` (architecture/lifecycle Mermaid diagrams + 8 worked examples), `docs/reference.md`, `CONTINUE.md`, and the illustrated handbook (`docs/handbook/index.html`).

## [2.2.0] - 2026-12-10

### Independent Arbitrator (Third Model Role)

- **Optional read-only Independent Arbitrator** (`src/advisor.rs`, `src/advisor_policy.rs`, `src/advisor_runtime.rs`, `src/advisor_ui.rs`):
  - Disabled by default (`arbitrator.enabled: false`), preserving all pre-2.2.0 Advisor and Ralph behavior when off, and strictly dormant during normal coding when enabled.
  - Reuses existing catalog model discovery (no hardcoded model names), provider protocols, external agent bridges, credential redactor, and auth/billing pinning.
  - Integrated into the `/advisor` settings panel (with global `advisor.json` and `/trust`-gated `.goshcoder/advisor.json` layering), plus `/advisor arbitrator on|off|model|test|status|history [n]|set|unset` commands.
  - Defaults: `enabled: false`, `maxPerTask: 5`, `maxPerSession: 10`, `maxAttemptsPerDispute: 1`, `timeoutSeconds: 180`, `onUnavailable: "pause"`.
- **Genuine Disagreement Classification:** distinguishes productive corrective work (executor editing files / rerunning checks after advice, awaiting background tests, or advisor identifying a genuinely new defect) from true deadlocks (repeated revisions without progress, explicit rejection, conflicting technical stances), with an overall `3 × maxRevisionRounds` loop-protection cap.
- **Bounded Redacted Evidence Package & Two-Step Review:** sends user requirements, authorized scope, architectural constraints, executor & advisor positions, outstanding objections, diffs, workspace state, confirmed vs failed/pending checks, evidence freshness, prior attempts, file excerpts, and safety constraints through `Redactor`; runs an independent evidence-only assessment before seeing model positions when `independentReview` is enabled.
- **Structured Fail-Closed Verdicts:** strictly parses the 8-section format or strict JSON (`uphold_advisor`, `uphold_executor`, `require_corrective_work`, `recommend_alternative`, `require_additional_evidence`, `escalate_to_user`). Malformed, partial, unsupported, or contradictory outputs always fail closed to pausing for the user and are never treated as approval.
- **Hard Safety Boundaries:** arbitration can never override user approvals (`requireApproval` on high-risk operations), advisor `escalate` verdicts, workspace confinement, agent permissions, `/trust` restrictions, credential/billing pinning, subscription usage limits, or mandatory verification (cannot turn a failed, stale, or unverified check into passed/verified work). External coding agents without enforceable read-only interfaces (`antigravity`, `kiro-cli`, `opencode-cli`) are refused as arbitrators both in config and at session start (`holds_to_reading()`).
- **Strict Separation from Advisor Fallback:** arbitration resolves technical disagreements; `onUnavailable: fallback` handles an unavailable advisor. Never substitutes one for the other or silently switches billing sources.

### Unattended Long-Running Development & Ralph Reliability

- **Ralph + Arbitration Integration (`src/ralph.rs`, `src/ralph_runtime.rs`, `src/advisor_policy.rs`):**
  - Holds completion while arbitration, arbitrator-ordered corrective work (`arbitration_review_owed` + `Gate::FinalReview`), or verification remains owed.
  - Automatically continues the active Ralph iteration after eligible arbitration verdicts and advances once fresh verification passes advisor review.
  - Persists held `<promise>COMPLETE</promise>` claims (`claimedIteration`) in `.ralph/<name>.json` across application restarts.
- **Session Durability & Recovery:** reopening a session (`-continue` / `/resume`) now restores task/session consultation & arbitration budgets, unresolved standoff state, arbitration history, and held objections instead of resetting them.
- **Cancellation Hardening:** `Esc`, `Ctrl+C`, `/advisor cancel`, and `leave_chat()` cancel in-flight consultations, plan reviews (`review_plan_for_agent`), and arbitrations immediately with zero post-cancel follow-up turns.
- **Read-Only Hardening & Memory Bounds:**
  - `MuseDriver` resume fallback for `:read-only` sessions explicitly enforces `session/setApprovalMode(mode="denyUnmatched")`.
  - Bounded `Tracker` maps (`MAX_TRACKED_KEYS = 256`), `Bridge.contexts` (`MAX_CACHED_CONTEXTS = 128`), and `NATIVE_RATE_LIMITS` (`MAX_RATE_LIMIT_ENTRIES = 64`).
  - Fixed Advisor settings panel viewport scrolling (`src/ui.rs`) so `↑ N more` / `↓ N more` indicators never overwrite the selected row.

### Usage, Allowance & Rate-Limit Reporting and Context Accounting

- **Strict Metric Separation (`src/agents.rs`, `src/providers.rs`, `src/advisor_ui.rs`, `src/main.rs`):**
  - Separates **context occupancy**, **session token consumption**, **subscription allowance**, **rate limits**, and **metered API spend** in the sidebar and `/status`.
  - Never fabricates percentages or reset times, marks cached snapshots older than 5 minutes as `(stale)`, isolates cached data per `(provider, auth_scope)` using a non-secret SHA-256 credential tag (cleared on login/logout), and hides `$0.0000 spent` on subscription/agent-login sessions.
- **Official Coding Agent & Native HTTP Interfaces:**
  - **Muse Code (`muse-code`):** `usage/read` RPC, `usage/changed` notifications, and `quota` errors (`window` & `weekly`, resets, tier); live `session/contextUsage` separate from cumulative `session/tokenUsage.cumulative`; distinct automatic vs manual compaction reporting.
  - **Codex (`codex-cli`):** `account/rateLimits/read` RPC & `account/rateLimits/updated` notifications (`5h` & `7d`, resets, plan); per-turn active input context (`last`) separate from cumulative (`total`); `contextCompaction` invalidates cached context occupancy.
  - **Claude Code (`claude-code`):** passive capture of official `rate_limit_event` frames (`five_hour` / `seven_day` or active window); never spawns background `-p` calls to poll; `compact_boundary` invalidates cached context occupancy; live turn context separated from `result.modelUsage`.
  - **ACP agents (`copilot-cli`, `kimi-cli`, `mistral-vibe`, `grok-build`, `devin-cli`, `antigravity`, `kiro-cli`, `opencode-cli`):** optional `agentCapabilities.quota` (`quota/status` & `quota/status_update`) only when advertised; otherwise honestly shows `allowance: unavailable` with zero polling; separates `usage_update` context occupancy from cumulative `PromptResponse.usage` and invalidates occupancy on `/compact`.
  - **Native HTTP providers (`src/providers.rs`):** captures `anthropic-ratelimit-unified-5h/7d-*`, `anthropic-ratelimit-*`, `x-ratelimit-*`, and `retry-after` / `retry-after-ms` headers on success and error responses with zero extra requests.

### Verification & Documentation

- Added comprehensive unit, security, sidebar/terminal-width, bridge, HTTP header, full-binary GoshDOS 16-step end-to-end, full-binary native HTTP arbitration end-to-end, and 105-iteration accelerated overnight stress tests.
- Executed a 60+ minute real-time soak test of the compiled `2.2.0` binary against deterministic stand-in agents (with `-continue` restarts and 4-way concurrent bursts) and before/after performance benchmarks.
- Updated `README.md`, `docs/reference.md`, `CONTINUE.md`, and the illustrated handbook (`docs/handbook/index.html`) with new screenshots (`arbitrator-settings.png`, `usage-sidebar.png`, `arbitration-lifecycle.png`).

## [2.1.2] - 2026-12-10

- Fixed Muse Code live context occupancy gauge (`session/contextUsage` notifications + `model/list` `contextLimit` fallback) and distinct automatic vs manual compaction reporting.

## [2.1.1] - 2026-12-10

- Allowed read-only coding agent advisors to use their own reading tools without discarding advice; added single-retry misuse correction.
- Hardened Windows/PowerShell/WSL path handling, non-check command classification (`Get-FileHash`, `Copy-Item`, `git`), exit-status reliability, and untracked build-output filtering for evidence freshness.

## [2.1.0] - 2026-12-10

- Re-armed end-of-turn final reviews when refused on stale evidence (bounded to 3 send-backs), enabled Ralph loops on coding agents, and added background command completion tracking for Muse Code.

## [2.0.0] - 2026-12-09

- Removed remaining built-in subscription logins (`openai-codex`, `github-copilot`, `xai`, `kimi-coding` sign-ins); all subscriptions now run exclusively through their vendor coding agents.
