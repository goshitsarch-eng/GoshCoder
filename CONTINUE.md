# GoshCoder — continuation notes

Maintainer handoff notes. For what GoshCoder *is* and where it comes from, read
[`README.md`](README.md) first, then [`docs/reference.md`](docs/reference.md) — in particular **Relationship to pi**, because
almost every decision recorded below only makes sense against pi's design.
Attribution for pi and for every natively adapted extension is in
[`NOTICE`](NOTICE); GoshCoder's own licence is in [`LICENSE`](LICENSE).

## Verify state first

```sh
make check
```

That runs `fmt-check vet lint test test-hermetic vuln`: rustfmt, `cargo
check`, Clippy under `-D warnings`, the whole test suite (twice, the second
time with deliberately wrong `AWS_*` values to catch a test that reads the
developer's environment), and `cargo audit` when it is installed. Expected:
all of it clean; `.cargo/audit.toml` ignores nothing.

CI (`.github/workflows/ci.yml`, rebuilt in December 2026 after the old
workflows were deleted) runs on every push to `main` and every pull request:
build and test, including the hermeticity probe, on Linux, macOS and Windows;
rustfmt, Clippy and `cargo audit` on Linux; shellcheck on `install.sh` and a
parse check of `install.ps1`; and `make dist` on Linux (Linux and Windows
archives, cross-compiled) and macOS (both Apple archives), whose archives
each run keeps as downloadable artifacts. The Linux job then runs
`scripts/release-roundtrip.sh`, which serves a freshly built archive and runs
the real `install.sh` against it. Actions are pinned by commit SHA; update
the SHA and the version comment together.

## Verify documentation

Documentation uses GoshDocs standard 1.0 with the `cli` profile. Run
`goshdocs check` and `goshdocs evidence check` after editing. The
[testing guide](docs/testing/index.md), [limitations](docs/limitations/index.md),
and [evidence index](docs/evidence/index.md) separate implementation checks,
release-time records, and unverified claims. `.goshdocs-baseline.json` preserves
historical findings; new documentation debt must not be added to it silently.

## Current state: 3.0.2 (2026-12-23)

3.0.2 corrects how Engineering Lead decisions are carried out and how failed
verification is explained; see **3.0.2** in `CHANGELOG.md`. Where it lives:

- `orchestrator.rs`: `Step`, `distinct_step` and `evidence_state` (a recovery
  step is taken once per state of the evidence), `dispatch_diagnostic_review`
  and `diagnosis_returned`, `resume_what_was_unavailable`.
- `mission.rs`: `VerificationBlocker` (the exact reasons), `SettledFailure`,
  `standing_failures`, which also reads the reports of older records.
- `orchestrator.rs`: `finish_approved`, `verify_afresh` and
  `reopen_for_fresh_evidence` (evidence counts for the files it was about);
  `requirements_before_turn`, `requirements_after_turn` and `refer_reworded`
  (a review does not outrank the authorized documents). Every role result
  carries `current_digest`, the files when it answered.
- `advisor_runtime.rs`: `note_unseen_changes` compares the worktree with the
  state at the last passing check, through `git_auto::files_changed_between`.
- `advisor_policy.rs`: `verification_blockers` derives the reasons from the
  tracker, `names_a_program` decides what is followed as a check at all.

A new Lead action needs a `LeadVerdict`, an arm in `lead_returned`, a `Step` if
it can be repeated in vain, and a line in `LEAD_FORMAT`; a test checks that
every action is offered to the Lead.

## 3.0.1 (2026-12-21)

See **3.0.1** and **3.0.0** in `CHANGELOG.md`; 3.0.0 was a candidate and was
never tagged. The 2.4.x engine (`auto_config`, `auto_lifecycle`,
`auto_runtime`, `auto_ui`, `decision`, `summarizer`, `presets`, `failover`,
`mission_scope`, the ten-stage wizard and their tests) is gone. The
unattended path is the mission engine: `mission.rs` (record), `orchestrator.rs`
(pure controller, `step(mission, input, policy, now) -> Vec<Action>`),
`mission_store.rs` (atomic record, checksummed journal, stale-lock
replacement), `mission_runtime.rs` (dispatch, worker threads for Advisor and
Lead through `advisor::Service::ask`, monitored verification, checkpoints,
rotation, restart), `mission_cli.rs`, `mission_sidebar.rs`, `team.rs`,
`briefs.rs`, `roadmap.rs`, `provider_failure.rs`, `migration.rs`,
`file_lock.rs`, `setup_wizard.rs`. Design and the assessment of 2.4.x:
`docs/architecture/goshcoder-3-design.md`.

Build and test on Linux (WSL, Rust 1.100.1); the native Windows toolchain
here is 1.99 without rustup, so the Windows binary is cross-compiled with
`cargo zigbuild --target x86_64-pc-windows-gnu`. Acceptance assets live
outside the repository and the production agent directory: a sanitized copy
of the GoshDOS 2.4.x state (credentials removed, key-like strings redacted)
and an isolated agent directory with a three-agent `team.json` for the live
run. Production (`~/.goshcoder/agent`, the installed 2.4.3 binary, the live
GoshDOS workspace) was not modified.

What a maintainer should know: the controller is the place to add behavior;
every lifecycle rule is a `step` test with a sequence of inputs. The runtime
only carries actions out. Model replies are parsed leniently (`briefs.rs`)
and never trusted: a completion claim goes to verification first. The
interactive advisor stays out of mission turns through `set_mission_probe`.
Budgets are checked before every dispatch; the Lead cannot raise them.

Acceptance at handover (details in the engineering report and
`docs/evidence/`): migration of the sanitized GoshDOS state passed on Linux
and native Windows; the live three-agent mission completed two phases with
verification, review and checkpoints before the host stopped it for memory
pressure; the eight-hour run was not performed; the complete suite passes,
ordinary and hermetic, at `c029dc8`.

Next: resume the live mission in the acceptance
workspace with `goshcoder mission run --max-minutes 510`; the record resumes
at the phase-3 review.

### Previous state: 2.4.2 (2026-12-20)

See **2.4.2**, **2.4.1**, and **2.4.0** in `CHANGELOG.md`. 2.4.2 is a narrowly scoped maintenance hotfix on top of `2.4.1` resolving the production lifecycle deadlock during unattended GoshDOS development where external Claude Code background jobs (`bg-18`, `bg-19`, `bg-20`) remained recorded as permanently active (`unmonitored-external`) and blocked independent advisor review, hardening exit, and Ralph continuation. Fixes: (1) unquoted `$(...)` lexing + stray comparison-operator guard in `src/advisor_policy.rs` eliminating the phantom `"="` job, explicit `set -o pipefail` reliable-exit support, and `same_check_signature` script-alias failure clearing; (2) `BackgroundJobStatus::Unverifiable`, fail-closed Claude Code `task_started`/`task_notification` + `TaskStop`/`KillShell` handling, trustworthy read-only reconciliation against transcripts, provider task outputs, and Windows+WSL process conflict checks (`src/background.rs`, `src/agents_claude.rs`, `src/runtime.rs`, `src/auto_runtime.rs`), live external job watching (`watch_live_external_job`), safe automatic GoshCoder-monitored verification reruns (`spawn_monitored_verification`), launch-epoch preservation and post-launch mutation staleness guards, and honest supersession without fabricating `completed`/`passed`; (3) Hardening foreground verification discipline, 2-turn unchanged-evidence anti-spin breaker (`lastHardeningContinuationFingerprint`), immediate post-approval advisor refresh for automatic Hardening -> Implementation exit & Ralph resumption, and documented `/auto jobs status|reconcile|recover` CLI/TUI commands (`src/auto_ui.rs`, `src/main.rs`). Verified via exact `v2.4.1` deadlock reproduction and live native Windows acceptance (real Claude Code + WSL QEMU verification + real Codex CLI advisor `#83 -> proceed` + automatic `Hardening -> Implementation | sustained` + Ralph `auto-task-1` resumed at `2/100` + real Muse Code sustained turn, production state untouched), bounded independent code review (PASS), `v242_` unit regressions, `cargo fmt`, `cargo clippy -D warnings`, `cargo audit`, full ordinary + hermetic test suites, and cross-platform CI.

### Previous state: 2.4.1 (2026-12-19)

See **2.4.1** and **2.4.0** in `CHANGELOG.md`. 2.4.1 is a minimal maintenance hotfix on top of `2.4.0` (maintaining the architectural and feature freeze) fixing the `2.4.0` 64 KiB workspace-state write refusal that blocked resumption of legitimate large production missions (including GoshDOS at Ralph iteration `16/50`, `370,484` bytes). `src/auto_lifecycle.rs` now distinguishes the 64 KiB preferred size (`STATE_PREFERRED_MAX_BYTES`, triggering strictly lossless billing-digest ledger spilling, SHA-256 config-blob externalization, and compact JSON encoding) from the mandatory 4 MiB safety limit (`MAX_STATE_FILE_BYTES`, symmetric across load, CAS, and write), removing the destructive `enforce_complete_64kib_state_budget` pass so it no longer discards audit findings, audit results, approvals, handover narratives, history, archived sessions, background jobs, budgets, or Git provenance. Ordinary collection caps and the mandatory 4 MiB safety/overflow behavior remain in force. Verified via `v241_` unit regressions (states >64 KiB, >128 KiB, >512 KiB, >1 MiB, GoshDOS-shaped migration + accounting + watermark + restart, pre/post-publish interrupted migration recovery, and 4 MiB safety limit), native Windows 11 NTFS acceptance against an isolated sanitized copy of the actual production GoshDOS state (baseline `v2.4.0` reproduction + `v2.4.1` migration/continuation/fence-recovery PASS), bounded independent code review, and complete cross-platform CI.

### Previous state: 2.4.0 (2026-12-18)

Previous state for 2.4.0 (2026-12-18): see **2.4.0** (in `CHANGELOG.md`), **2.3.6**, **2.3.5**, **2.3.4**, **2.3.3**, **2.3.2**, **2.3.1**, **2.3.0**, **2.2.0**, **2.1.1**, **2.1.0**, **2.0.0**, **1.3.0**, **1.2.0**, **1.1.0**, **1.0.0**, **0.9.0**, **0.8.0** and **0.7.0 overhaul** below. 2.4.0 delivers five major governance and usability improvements on top of `2.3.6` while preserving the Tiered AI Engineering (TAIE) architecture and all `2.3.1`–`2.3.6` lifecycle invariants (*Jev recommends discretionary engineering decisions. Rust enforces mandatory lifecycle and safety rules.*): (1) **interactive 10-stage Ratatui configuration wizard** (`src/setup_wizard.rs`, `src/discovery.rs`, `goshcoder setup [--advanced|--project|--edit]`, `/setup`, `/settings`) backed directly by authoritative `AutoSettings` (`auto.json` v2) with async cancellable host provider discovery and searchable model/reasoning pickers; (2) **capability-driven engineering team presets & secret-free portable configurations** (`src/presets.rs`, `goshcoder config validate|export|import|backups|rollback`, `/config`) with automatic `v1 -> v2` migration, atomic timestamped backups, deferred activation during active turns, cross-process trust revocation reconciliation, and multi-generation project quarantine; (3) **deterministic automated Git checkpointing & verified remote publication** (`src/git_auto.rs`, `goshcoder git status|checkpoint|publish|authorize|revoke`, `/git`) with `f:<sha256>` + `git hash-object` provenance preserving dirty human worktrees, secret scanning, explicit per-repo/remote/branch authorization, verification & bound-approval gates, idempotent push reconciliation, and safe divergence pauses; (4) **limit-respecting intelligent subscription & provider failover** (`src/failover.rs`, `goshcoder failover status|test|approve|restore`, `/failover`) across all 5 roles and 6 profiles preserving permanent profiles, enforcing 3-way provider-family diversity, self-review bans, billing isolation (`subscription-only` default), non-recursive Jev fallback, and anti-flapping safe restoration; and (5) **persistent Mission Scope & Roadmap Authorization** (`src/mission_scope.rs`, `goshcoder scope authorize|status|decide|policy`, `/scope`) pinning roadmap SHA-256/structural digests so Ralph progresses automatically across approved phases while flagging roadmap drift and gating genuine scope expansions with `--request-id` binding. Verified via **1,705** passing Linux standard & 4-var hermetic tests (`1,585` unit + `120` integration), **Native Windows 11 NTFS** Gates 1 & 2 (`223/223` + `324/324`) + `5,102.13 s` 100-cycle extended stress (`s41_extended_stress`), ConPTY interactive wizard acceptance across all 5 terminal sizes (`80×24`..`200×60`), genuine native Windows live-provider acceptance (`claude-code 2.1.302`, `codex-cli 0.177.4`, `muse-code 1.5.0`, live OpenRouter Jev `~typesafe/jev-latest`, live OpenRouter `claude-sonnet-5.5` replacement, `< $0.05 USD` metered spend), Section 36 benchmarks vs `2.3.6` (`28.13 ms` CLI startup, `32.43 MB` TUI RSS, `26.05 MB` Wizard RSS / `0.00%` post-discovery idle CPU, `0` orphans), and an unshortened **121.1-minute (`7,266.5 s`) active native Windows PTY & lifecycle soak** (`201` full cycles, flat `27.12 MB` median RSS, `149–150` handles, `5` threads, `0` orphans, `0` errors). **Post-2.4.0 maintainability note:** `src/auto_runtime.rs` (~49k lines) and `src/auto_lifecycle.rs` (~19k lines) accumulated significant defensive complexity across 50 hardening rounds; schedule modular decomposition and consolidation of duplicated config/recovery helpers after `2.4.0` rather than adding further ad-hoc guards.

### Previous state: 2.3.6 (2026-12-13)

Previous state for 2.3.6 (2026-12-13): see **2.3.6** (in `CHANGELOG.md`), **2.3.5**, **2.3.4**, **2.3.3**, **2.3.2**, **2.3.1**, **2.3.0**, **2.2.0**, **2.1.1**, **2.1.0**, **2.0.0**, **1.3.0**, **1.2.0**, **1.1.0**, **1.0.0**, **0.9.0**, **0.8.0** and **0.7.0 overhaul** below. 2.3.6 is a focused production reliability, runtime integration, atomic profile transitions, and live workstation verification release resolving the remaining defects discovered while running `2.3.5` on GoshDOS (non-atomic Stage 2 -> Hardening transition leaving `activeProfile=audit`, unapplied `/auto override hardening`, native Windows Codex `0.177.4` MCP `"approval policy is never"` rejection, cross-profile advisor timeout/substitution bleed & repetitive consultation loops, Full Auto falling back to Assisted Auto on resume, stale `"Awaiting transition approval"` bar, stuck `running…` external tool cards, `Ralph — Inactive` sidebar mismatch while paused at `10/50`, and `conf=0%`/`100%` display on deterministic/override decisions) without redesigning the TUI or regressing any `2.3.5` capability: (1) **atomic lifecycle & profile transitions** (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`, `src/agents.rs`) with `validate_profile_phase_compatibility` (role/capability-based, custom-profile friendly), `close_live_coding_sessions()` across permission/profile boundaries, atomic phase + effective profile + `activeContextProfile` commit, pre-commit `inFlightTx` rollback, and non-destructive `2.3.5` GoshDOS Hardening/`audit` recovery clearing poisoned pre-implementation review markers (`consult #7`) while preserving Stage 1/2 evidence, approval `#6`, commits, `$9.53491` spend, and Ralph `10/50`; (2) **explicit profile override lifecycle** (`UserProfileOverrideState` / `OverrideStatus`: `pending`/`validated`/`applied`/`rejected`) applying cleanly at safe boundaries without corrupting mandatory transitions; (3) **native Windows Codex MCP selective authorization** (`src/agents_relay.rs` read-only annotations + `src/agents_codex.rs` selective per-tool `mcp_servers.goshcoder.tools.<name>.approval_mode = "approve"` strictly on the trusted `goshcoder` relay while retaining `sandboxPolicy: readOnly` and excluding `resolve_audit_findings` during audits, preserving the fenced JSON fallback + host-managed review); (4) **per-profile advisor timeout/retry/substitution isolation** (`src/advisor.rs`, `src/advisor_policy.rs`, `src/advisor_runtime.rs`) rebasing cleanly onto `advisor.json`, enforcing mandatory approval gates (never treating timeouts as `proceed`), 60 s unavailable cooldown loop suppression, and self-review/self-arbitration bans on explicitly authorized substitute advisors; (5) **Full Auto restoration, stale activity/tool cleanup, Ralph sidebar consistency & honest confidence** (`src/runtime.rs`, `src/agents.rs`, `src/agents_codex.rs`, `src/auto_ui.rs`, `src/main.rs`) restoring persisted `lastEffectiveMode` despite Assisted global default while respecting `-auto=manual`, clearing `WaitingForUserApproval` on consumption/rejection, SHA-256 suffixing >56-char colliding parallel tool IDs + Codex `turnId`/compaction tracking, driving compact Ralph sidebar from authoritative `RalphLifecycleStatus`, and displaying `policy`/`override`/`unavailable` truthfully. Verified via **real live workstation testing on native Windows subscriptions (`$0.00` metered spend, loopback Jev/Summarizer)** driving real **Codex CLI `0.177.4`** (`Astra 6.3 XHigh` readOnly + live `mcp-relay` Stage 1 & 2 + `thread/compact/start`), **Claude Code `2.1.302`** (`Opus 5.5 XHigh` advisor + `Opus 5.5 High` workspace-write hardening executor), and **Muse Code `1.4.28`** (`Ember 1.1 Max` sustained executor resuming Ralph `2/20 -> 3/20` + `Wonder Full 1.0 Max` live arbitration & mixed-mode authorized substitute advisor), **1,318** passing ordinary and hermetic tests (`3` unchanged ignored; `tests/runtime_integration_v236.rs` covering all 43 mandatory scenarios verified `8/10` FAIL on unmodified `2.3.5` `a04843ea` and `10/10` PASS on `2.3.6`), strict Clippy `-D warnings`, `cargo audit` (`0` vulnerabilities), compiled-binary stress (`102.71 s`, `verdict=PASS`, `1,308` reconciliations, `105` complete cycles, `210` atomic profile transitions, `52` authorized substitutions, `52` unauthorized rejections, `104` tool correlations, `0` anomalies, `0` orphans), and an uninterrupted **121.2-minute (`7,271.88 s`) compiled `2.3.6` release-binary soak** (`verdict=PASS`, `718` samples, `28.18 MB` initial / `30.23 MB` median / `31.02 MB` max & HWM RSS, `0.2%` median / `0.6%` max CPU, `6` threads, `14` FDs, `0.0 FPS` idle redraws, `3.95 ms` median `F2` latency, `3/3` clean restarts, `234` complete cycles, `468` atomic profile transitions, `117` advisor recovery events, `59` authorized substitutions, `58` unauthorized rejections, `78` HTTP `429` recoveries, `77` restart recoveries, `77` external tool correlations, `234` Ralph restorations with `0` drift, `0.0` USD drift across `$1.209000`, `0` anomalies, `0` leaked/orphaned children). `README.md`, `CHANGELOG.md`, `docs/auto-mode-guide.md`, `docs/guide.md`, `docs/reference.md`, refreshed `2.3.6` screenshots, and `docs/handbook/index.html` all cover 2.3.6.

### Previous state: 2.3.5 (2026-12-13)

Previous state for 2.3.5 (2026-12-13): see **2.3.5** (in `CHANGELOG.md`), **2.3.4**, **2.3.3**, **2.3.2**, **2.3.1**, **2.3.0**, **2.2.0**, **2.1.1**, **2.1.0**, **2.0.0**, **1.3.0**, **1.2.0**, **1.1.0**, **1.0.0**, **0.9.0**, **0.8.0** and **0.7.0 overhaul** below. 2.3.5 is a narrowly scoped deterministic lifecycle reliability & production continuation patch resolving the live `2.3.4` GoshDOS Stage 1 completion deadlock (`audit-1-5`, MCP relay submission left Full Auto idle in Stage 1 while Jev retained Stage 1 at 94% and `/auto resume` re-dispatched Stage 1), preserving the `2.3.4` UI and all working capabilities: (1) **unified `AutoRuntime::reconcile_lifecycle`** (`src/auto_runtime.rs`, `src/main.rs`) converging post-turn, external MCP relay, `/auto resume`, CLI `goshcoder auto resume`, `/auto approve`, CLI `goshcoder auto approve`, `/auto audit submit`, `/auto profile reapply --resume`, `AutoJobKind::BackgroundJobCompleted`, and `-continue` / `-resume` startup recovery (`AutoJobKind::StartupReconcile`) on one authoritative path; (2) **deterministic Rust lifecycle invariants** (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`) with explicit 11-state `StageLifecycleState`, `build_deterministic_stage1_to_stage2_plan`, `build_deterministic_audit_hardening_plan`, `auditStage1Result` preservation, real `auditId` propagation (fixing `"audit-current"`), `findingId` deduplication in `sync_audit_findings_from_result`, durable `PendingStageDispatch` + `lastDispatchedTransitionId` + `processedEventIds` idempotency, and zero double-counting of `auditsInTask` or lazy `auditRestartsInTask`; (3) **audit-specific advisor approval association** (`src/advisor_runtime.rs`, `AdvisorAuditApproval`, `AuditReviewBinding`, `has_blocking_audit_gate`, strict rejection of cross-stage and unrelated general `proceed` verdicts, invalidation on revision); (4) **Ralph lifecycle restoration (`RalphLifecycleStatus`)** distinguishing active, paused, not-yet-created, disabled, and damaged states across TUI and CLI; (5) **audit independence & honest read-only enforcement** (`src/summarizer.rs` withholding `known_unresolved_defects` from Stage 1; `src/agents.rs` / `src/agents_claude.rs` applying official read-only audit flags without prepending `AGENT_PLANNING_NOTE` while retaining GoshCoder relay tools). Verified via **1,303** passing ordinary and hermetic tests (`tests/lifecycle_reliability_v235.rs` covering all 40 mandatory scenarios, negative controls, exact `2.3.4` GoshDOS migration, and the 23-step E2E acceptance scenario — proven to fail `0/10` on the unmodified `2.3.4` baseline binary `9cdc41ff` and pass `10/10` on `2.3.5`), strict Clippy `-D warnings`, `cargo audit` (`0` vulnerabilities), isolated live probes on real installed Claude Code `2.1.302` (`34.14 s`) and Muse Code `1.4.28` (`55.57 s`) binaries, compiled-binary stress (`78.96 s`, `1,320` reconciliation events, `110` full two-stage cycles, `0` failures, `0` duplicate dispatches, `0` orphans, `0.10 ms` median `F2` latency), and an uninterrupted **121.1-minute (`7,265.92 s`) compiled `2.3.5` release-binary soak** (`verdict=PASS`, `726` samples, `29.09 MB` median / `29.68 MB` max & HWM RSS, `0.2%` median / `0.5%` max CPU, `6` threads, `14` FDs, `0.0 FPS` idle redraws, `3.34 ms` median `F2` latency, `116/116` complete Codex MCP relay audit+hardening+Ralph cycles, `46/46` HTTP `429` recoveries, `0.0` USD drift across `$1,152.44144`, `3/3` clean restarts, `0` leaked/orphaned children). `README.md`, `CHANGELOG.md`, `docs/auto-mode-guide.md`, `docs/guide.md`, `docs/reference.md`, refreshed `2.3.5` screenshots, and `docs/handbook/index.html` all cover 2.3.5.

### Previous state: 2.3.4 (2026-12-13)

Previous state for 2.3.4 (2026-12-13): see **2.3.4** (in `CHANGELOG.md`), **2.3.3**, **2.3.2**, **2.3.1**, **2.3.0**, **2.2.0**, **2.1.1**, **2.1.0**, **2.0.0**,
**1.3.0**, **1.2.0**, **1.1.0**, **1.0.0**, **0.9.0**, **0.8.0** and **0.7.0
overhaul** below. 2.3.4 adds four tightly scoped enhancements on top of `2.3.3`
without redesigning the Engineering Team sidebar or altering existing user
profiles: (1) compact **`PROVIDER USAGE`** resource visibility
(`src/provider_usage.rs`, `src/providers.rs`, `src/summarizer.rs`, `src/ui.rs`)
rendered strictly in spare vertical space below Lifecycle (deduplicating
subscription accounts by verified `(provider, auth_scope)`, live locally
calculated reset countdowns, per-model metered API spend aggregated across all
5 roles without double-counting, configured task budget strictly separated from
off-thread 5-min TTL OpenRouter `GET /api/v1/key` balance, and honest
freshness/unavailable/429-vs-exhausted states); (2) **coding-agent model
identity resolution & model-first sidebar cards** (`src/agents.rs`,
`src/agents_{codex,claude,muse,acp}.rs`, `src/ui.rs`, `src/auto_ui.rs`)
discovering actual active models from official non-secret configs and live
runtime metadata (e.g. `codex-cli/default` -> `gpt-6.3-astra` displayed as
`Astra 6.3` over `Codex CLI · ChatGPT subscription` with effective `XHIGH`,
zero hardcoded versions, zero credential reads, zero extra billable calls);
(3) **safe in-mission profile reassignment, session recovery & configurable
rate-limit recovery** (`src/auto_runtime.rs`, `src/auto_ui.rs`, `src/runtime.rs`,
`src/session.rs`, `src/turns.rs`, `src/auto_config.rs`) with profile drift
detection in TUI and external read-only `goshcoder auto status`,
`/auto profile reapply [--resume]` / `goshcoder auto profile reapply`,
pre-switch validation with zero silent fallback, non-destructive archiving and
fresh Stage 1 restart when replacing an interrupted auditor, automatic Auto
Mode restoration on `-continue`/`-resume`, Stage 1 structured audit
registration, side-effect-free `auto_cli_management` startup, and configurable
`rateLimitRecovery` backoff scoped to 429/rate-limit errors; and (4)
**anti-audit-loop scheduling & Ralph resumption** (`src/auto_lifecycle.rs`,
`src/auto_runtime.rs`) resetting periodic timers, disk-verified Ralph
checkpoints, dev turns, and baseline Git commit on both audit and hardening
completion, counting unique cycles separately from attempts/restarts,
deduplicating milestone/release triggers, ignoring docs-only/routine commits,
enforcing configurable minimum dev cooldowns, resuming paused Ralph loops, and
exposing `NextAuditSchedule`. `Makefile`, `install.sh`, and `install.ps1` now
use `git describe --tags --exact-match --match 'v*'` so untagged `main` builds
stamp `2.3.4-dev+<sha>`. Verified via **1,293** passing ordinary and hermetic
tests (`tests/provider_usage_v234.rs`, `tests/live_reassignment_audit_v234.rs`,
10 new unit/UI tests; `0` failures), BEFORE/AFTER terminal renders across
`80×24`..`200×60`, compiled-binary stress (`0.0` USD drift, `2.87 ms` median
key latency, `28.35 MB` RSS), uninterrupted ≥2-hour compiled release-binary
soak (`121.0 min` / `7,260.3 s`, `478` samples, `31.84 MB` median / `32.25 MB` max RSS, `0.20%` median / `0.67%` max CPU, `0.0 FPS` idle redraws, `0.07 ms` median active-wait key latency, `59/59` CLI cycles with `0.0` USD drift, `5/5` HTTP `429` recoveries, `180` resizes, `3/3` clean restarts, `0` orphans, `0` unexplained anomalies), and cross-platform CI. `docs/auto-mode-guide.md`,
`docs/guide.md`, `docs/reference.md`, `CHANGELOG.md`, and
`docs/handbook/index.html` all cover 2.3.4.

### Previous state: 2.3.3 (2026-12-13)

Previous state for 2.3.3 (2026-12-13): 2.3.3 is a focused runtime reliability, autonomous
continuation, and live observability release addressing 11 confirmed defects
from live multi-provider GoshDOS (`5e17081`) runs on `2.3.2` while preserving
optional Manual-by-default Auto Mode and all `2.3.2` audit/hardening/billing
safeguards. Key additions: off-loop cancellable Auto Mode jobs (`AutoJob`) and a
unified 25-state `ActivityTracker` (`src/activity.rs`) keeping TUI keypresses
responsive (`40 ms` `F2`/`Esc` during a 3s Jev wait vs `2.086 s` freeze in
`2.3.2`); autonomous bounded hardening/audit continuation independent of
suspended Ralph (`plan_phase_continuation`); deterministic hardening completion
when all mandatory criteria pass regardless of Jev low confidence (`52%/85%`),
malformed JSON, timeout, or `503` plus non-destructive recovery of `2.3.2`
`paused-low-confidence` sessions via `/auto resume` / `goshcoder auto resume`;
authoritative persisted background job management (`src/background.rs`, 4h
default ceiling, Unix PGID / Windows Win32 liveness watchers, wakeup after turn
end, explicit `UnmonitoredExternal` disclosure); complete actionable mandatory
advisor feedback delivery without 240-byte truncation plus consistent
`maxRevisionRounds` bounds; honest `unavailable` vs `0%` confidence and
`LIVE`/`PERSISTED` external CLI status (`live-<hash>.json`); full multi-tool
executor cost/token accumulation (`assistant_usage_since`) and clear accounting
scopes; and the persistent responsive **`GOSHCODER — ENGINEERING TEAM`** sidebar
(Compact, Expanded `F2`, Focus/Scroll/Fold `F3`, narrow `<96`-col `F4` overlay,
`/sidebar`). Verified via 1,263 passing ordinary and hermetic tests (including
`tests/auto_mode_v233.rs`), deterministic PTY verification across `80×24`..`200×60`,
head-to-head `2.3.2` vs `2.3.3` compiled-binary defect comparison, a 14-target
compiled-binary stress suite (`63.4 s`, `1,040` Ralph iters, `104` audits, `104`
hardening continuations, `0` failures), an uninterrupted `121.15`-minute
(`7,269.2 s`) compiled release-binary PTY+lifecycle soak (`29.91 MB` flat median/max
RSS, `10.2 ms` median wait keypress latency, `0.0` median idle redraw FPS, `0`
orphans, `0` anomalies), and cross-platform CI (`ubuntu-latest`, `macos-latest`,
`windows-latest`). `docs/auto-mode-guide.md`, `docs/guide.md`,
`docs/reference.md`, and `docs/handbook/index.html` all cover 2.3.3.

## Build and upstream context

The toolchain is pinned in `rust-toolchain.toml` (1.100.1) with
`rust-version = "1.100"` in `Cargo.toml`. Bump both together and expect new
Clippy lints with each bump: 1.100 deprecated `AtomicU64::fetch_update` in
favour of `try_update`.

Ports are written against clones of the upstream sources under `reference/`,
which is gitignored because it is other people's code:

```sh
git clone https://github.com/earendil-works/pi reference/earendil-works_pi
# plus one clone per adapted extension; see "Upstream versions" below
```

Read the TypeScript before porting anything, and name the file you read at the
top of the Rust file.

## History, in one paragraph

GoshCoder began as a Go port of pi (0.1 through 0.4) and was rewritten in Rust
with a Ratatui interface in the "Migrate GoshCoder runtime and UI to
Rust/Ratatui" change (#13). The Go tree was kept alongside the Rust one until
the rewrite reached parity and was then deleted; its last revision is the
parent of #13, and comments that cite an `internal/...` or `cmd/goshcoder/...`
path refer to that history. The rewrite reached parity on this branch: the
gateway integrations were wired into the catalog and request path, the
prompt-emulated tool protocol was ported, the in-chat login and gateway
commands were added, and a module-by-module audit against pi and the Go
original fixed the defects listed under **Audit** below.

## Upstream versions

What each native adaptation was last brought in line with. Diff the upstream
from these when catching up again; clone it under `reference/` first.

| Upstream | Adapted to | Notes |
| --- | --- | --- |
| pi (`packages/ai`, `packages/coding-agent`) | 1.8.0 (catalog: its pinned revision) | protocols, retry/overflow rules, compat flags, compaction, tools and session interop; `pi-messages` (Radius) and the plugin host are not ported. pi's subscription logins are not carried any more (removed in 1.3.0 and 2.0.0, with `openai-codex-responses`); only its OpenRouter sign-in is |
| pi-web-access | 0.48.0 (commit `4427fb2`) | first written against 0.22.0 |
| @plannotator/pi-extension | 0.26.8, with fixes up to 0.29.20 | blocking browser review kept; planning uses an allow-list upstream does not have |
| @tmustier/pi-ralph-wiggum | 0.2.3, plus 0.2.5's exclusive activation | unowned loops are still adopted, so CLI-started loops are not stranded |
| omniroute-agent-extension | 3.2.3 (prompt adapter from 2.0.1) | user settings kept outside the synced `models` list |
| @narumitw/pi-btw | 0.50.0, plus 0.65.0's session lifetime and routing | threads are saved with the session, which upstream does not do |
| @aliou/pi-ts-aperture | 0.21.1 | GoshCoder keeps its own connector MCP client instead of pi's built-in MCP |
| @avifen/computer-use-linux (formerly @agent-sh) | 0.7.67 | GoshCoder no longer writes `mcp.json`, as upstream stopped doing in 0.5.0 |
| pi-grok-cli | 0.9.4 through `3f5837a` | **removed in 1.3.0**: the adaptation, its provider and its NOTICE credit are gone; nothing to catch up with |

## Goal

User's priorities, in their words: **Codex, the Chinese models, and Anthropic.**
GitHub Copilot was out of scope until 0.8.0, when the user asked for their
Copilot subscription to work. All of it is reachable in the two ways 2.0.0
leaves, and in no other: **API keys, and the coding agents the user already
has.** Chinese providers are plain API-key providers on ported protocols
(Kimi Code among them; its plan is also used through `kimi-cli`). `openai`,
`anthropic`, `xai` and `meta` take API keys. A ChatGPT plan is used by
running Codex (`codex-cli`), a Copilot plan by running GitHub Copilot CLI
(`copilot-cli`), and a Claude, Grok or Muse Code plan by running Claude
Code, Grok Build or Muse Code.

The logins that did this from inside GoshCoder are gone, every one of them.
1.3.0 removed Anthropic's (PKCE/loopback and copy-code), Meta's (device
code) and the Grok CLI provider (see **1.3.0**). 2.0.0 removed the rest:
Codex's PKCE/loopback and device-code logins with their refresh and the
`openai-codex-responses` protocol, GitHub Copilot's (ported from pi's
`github-copilot.ts` in 0.8.0), xAI's and Kimi Code's (see **2.0.0**). The
one sign-in left is OpenRouter's, which mints an API key.

## Layout

The **Layout** table in `docs/reference.md` is the map. The pieces that matter most when
something goes wrong:

| Concern | Where |
| --- | --- |
| Model data, credentials, auth resolution (and what went: `RETIRED_LOGINS` for the logins no longer performed, `REMOVED_PROVIDERS` for the providers no longer had) | `src/catalog.rs`, data in `data/*.json` |
| The one sign-in (OpenRouter's), and what a stored login is worth | `src/oauth.rs` |
| Wire protocols and streaming | `src/providers.rs`, `src/stream.rs`, `src/bedrock.rs`, `src/mistral.rs` |
| Chat-only OmniRoute models | `src/omni_prompt_tools.rs` (protocol), glue in `providers.rs` |
| Agent loop, queues, compaction | `src/agent.rs`, `src/compaction.rs` |
| Session files (pi v3 JSONL) | `src/sessionlog.rs`, `src/session.rs` |
| Tools and workspace confinement | `src/tools.rs` |
| Gateways | `src/omniroute.rs`, `src/aperture*.rs`, session start in `src/runtime.rs` |
| Coding agents GoshCoder runs | `src/agents.rs` (the bridge: what a driver reports, how a turn becomes several requests, asking the user, remembered sessions, learned models, the wait for a command an agent left running), `src/agents_rpc.rs` (JSON-RPC over a child's standard streams), `src/agents_{muse,acp,codex,claude}.rs` (the drivers; `acp` serves eight agents, one `Profile` each: Antigravity, Copilot CLI, Kiro, Kimi Code CLI, Mistral Vibe, OpenCode, Grok Build, Devin), `src/attachments.rs` (pictures named with `@`), `src/agents_relay.rs` (Claude Code's permission prompts: the MCP helper and the loopback socket); glue in `providers.rs` (`run_driven_agent`), `agent.rs` (external tool families), `catalog.rs` (`AuthKind::Agent`, the learned-models layer); stand-ins in `tests/agents/programs`, end-to-end in `tests/driven_agents.rs` |
| Model advisor | `src/advisor.rs` (settings, two-layer store, request and prompts, redaction, the one tool-less request), `src/advisor_policy.rs` (the deterministic tracker and gates), `src/advisor_runtime.rs` (session wiring, tools, digest, session log, and what a turn's end does: the review asked for on an agent's behalf, a Ralph loop's checkpoint), `src/advisor_ui.rs` (panel, `/advisor`, sidebar, cards); `scripts/advisor-eval.py` |
| Ralph loops | `src/ralph.rs` (the store, the prompts, the tools), `src/ralph_runtime.rs` (what a turn's end means for the active loop: closed, held, moved on for a coding agent, paused), `src/ralph_cli.rs` |
| Live activity, Provider Usage & background verification | `src/activity.rs` (25-state `ActivityState` taxonomy + `ActivityTracker` across all 8 roles), `src/provider_usage.rs` (`ProviderUsageView` resource model: deduplicated subscriptions, per-model metered API spend, task budget vs. official key balance, freshness/status), `src/background.rs` (persisted `BackgroundJobRecord`, 4h default timeout, Unix PGID & Windows Win32 liveness watchers, `UnmonitoredExternal` disclosure) |
| Intelligent Auto Mode | `src/decision.rs` (TypeSafe Jev & OpenRouter Decisions), `src/auto_config.rs`, `src/summarizer.rs` (tool-less `HandoverV1`), `src/auto_lifecycle.rs` (16-state machine, deterministic hardening gate & completion, confidence authority), `src/auto_runtime.rs` (transactional switching, phase continuation, live runtime snapshot `live-<hash>.json`, 2.3.1/2.3.2 recovery), `src/auto_ui.rs` |
| Fullscreen interface | `src/state.rs` (editor/palette, `TeamSidebarView`, `SidebarMode`), `src/ui.rs` (rendering, `TranscriptCache`, persistent Engineering Team sidebar & narrow `<96`-col overlay), `src/main.rs` (non-blocking `AutoJob` worker threads, event loop, `/sidebar`, slash commands, `TranscriptMemo`), `src/tui_login.rs` (`/login` inside the interface) |
| Line-mode chat | `src/line_editor.rs` (raw-mode prompt, Ctrl-C handling) |
| Handbook | `docs/handbook/index.html`, generated by `python3 docs/handbook/src/build.py` from the modules in `docs/handbook/src/`; screenshots in `docs/handbook/screenshots/` |

## Starting without credentials

Chat opens even when no provider is authenticated (`goshcoder` on a fresh
install). `SessionConfig::allow_unselected_model` lets `session_options` fall
back to `runtime::unselected_model()`, a model with an empty provider and id:
the session layer already skips recording such a model, and the frontend
checks `runtime::model_is_selected` before starting a turn. The fullscreen
interface pre-fills `/login ` so the provider picker is open on first launch,
and a successful `/login` on a session without a model switches to that
provider's curated model (`runtime::CURATED_MODELS`); a provider without a
curated entry lands in the `/model` picker instead of a guess. `/login` on a
gateway provider (`aperture`, `omni`) points at its own setup command. `run`
keeps refusing to start without a model because it has nobody to ask.

## Catalog data

`data/catalog.json` is generated from pi and replaced wholesale on every
regeneration; a hand edit there is lost. pi no longer commits model values:
its checkout hydrates them from the catalog revision pinned in
`nix/model-catalog.json`, served by pi.dev. Regenerate from that pin with
`scripts/pi-catalog-to-goshcoder.mjs` (plain Node, no dependencies; its
header has the exact download and `sha256sum -c` commands). It writes the new
catalog and a `report.json` to a directory outside `data/`, and prints the
diff, unknown fields, new compat keys, and which hand-maintained entries pi
now carries; copy `catalog.json` into `data/` once the report is clean. Pass
`--rename azure=azure-openai-responses`: GoshCoder keeps the provider id pi
renamed in 1.0.3. The current data is pi 1.8.0's pin `sha256-b7931392…`
(46 providers, 1,686 models). pi still has `openai-codex` and
`github-copilot`, so `catalog.json` still contains them and is left as
generated: `merge_catalog_documents` drops the providers in
`REMOVED_PROVIDERS` by id when the catalog is loaded, so a regeneration
cannot bring one back, and an extra, an override or a retirement that names
one fails loading (see **2.0.0**). Two hand-maintained files sit beside it:

- `data/catalog_extra.json` adds models pi does not carry yet. The generated
  data wins on a collision and a test fails if pi ever ships the same model, so
  the duplicate is deleted rather than quietly diverging.
- `data/catalog_overrides.json` patches fields pi carries wrongly (a context
  window, a price, the effort levels a model accepts). An override is a partial
  model object whose top-level keys replace the generated ones wholesale; `id`
  and `provider` are refused. Tests fail on an override whose target pi does
  not carry, and on one that restates what pi already says.
- `data/catalog_retired.json` hides models a provider has retired, or still
  serves but not through the API or base URL the entry uses (`{"provider":
  {"model": "reason"}}`). Retiring a model pi or the extras do not carry fails
  the build, so a typo cannot silently keep one listed.

All three were reconciled against every provider's own current sources on
2026-12-08 (0.8.0: 78 extras, 281 overridden models, 53 hidden; 1.0.0 added
Muse Ember 1.1 twice, so 80 extras; 1.2.0 had 86; 1.3.0 had 81, the ten
`grok-cli` entries gone and five agents' `default` entries added; 2.0.0
still has 81 extras and 281 overridden models, and hides 47, the six
retirements under `openai-codex` and `github-copilot` having gone with those
providers); the evidence,
one URL per fact, is in `data/catalog_sources.md`. Things that check found but
did not change are listed there too: prices it could not confirm, Vercel AI
Gateway `off: null` maps taken from the gateway's listing alone, and models
retiring soon that still work (OpenAI's gpt-5/o3 family on 2026-12-11, several
Copilot models on 2026-12-14, which are no longer bundled since 2.0.0, Kimi
K2.6/K2.7 at the end of December).

`xhigh` and `max` need an explicit `thinkingLevelMap` entry to be offered at
all, so a model that gains one stays silently capped until its entry says so.
One corrected price is promotional and needs revisiting: the Gemini 3.6/3.7/3.8
Flash introductory rate (through 2026-12-31; about double after).

## Gateway integrations

pi's extensions register wrapped provider objects at runtime. GoshCoder's
catalog is read on demand instead, so the equivalent is a **dynamic layer**
computed from the integrations' files and cached by their modification time
and size (`DynamicPaths`/`DynamicLayer` in `catalog.rs`):

- `omni` takes its base URL and models from `omniroute.json` (or from
  `OMNIROUTE_URL`, which overrides the file and stands in for a missing one);
  the twelve routing aliases (`auto`, `auto/*` and `auto/best-*`) are
  prepended, a configured gateway resolves to the `omniroute-public`
  placeholder when no key is stored, and a model the gateway reports with
  `tool_calling: false`, or that matches a `promptToolModels` glob, gets the
  `omni-prompt-tools` API and is served by the prompt-emulated protocol
  (calls run only when the whole reply is `<tool_call>` blocks, upstream
  2.0.1's rule). The user's own settings (`promptToolModels`,
  `includeModels`/`excludeModels`) live outside `models`, which a sync
  replaces wholesale; `OMNIROUTE_INCLUDE_MODELS`/`OMNIROUTE_EXCLUDE_MODELS`
  replace the filters for one process and are never written. Session start
  probes a configured gateway in the background (`/api/health/ping` first)
  and reports an outage or a rejected key (401/403) as a notice.
- The dedicated `aperture` provider serves the synchronized
  `extensions/aperture-cache.json` (`/v1/models` grouped by
  `metadata.provider`, plus the models.dev entries in use, refetched daily), so
  models load instantly even offline; a cache built for another gateway or
  selection is ignored. Dedicated ids are always `provider/model`; the older
  bare ids of path APIs still resolve.
- A provider routed through an Aperture proxy carries the gateway URL, API
  override and gateway model filter on every model, keeps bare ids in the
  picker, and resolves the `-` placeholder credential unless the gateway
  passes client auth through. A stored login GoshCoder uses (OpenRouter's,
  or one pi stored for `radius`) still wins; one left by a sign-in it no
  longer performs is not sent, and the gateway's account does not take its
  place.
- The request path (`catalog_assistant_responder` in `providers.rs`)
  qualifies the model id and adds the `Referer` and live `x-session-id`
  headers for gateway-routed models.

The paths derive from the catalog's injected environment, so a test lookup
without `HOME` reads nothing; `Catalog::with_dynamic_paths` points tests at a
temporary agent directory. `Catalog::refresh_dynamic` is called after an
in-process sync so it never depends on timestamp granularity.

Session start (`PreparedSession::aperture_session_start`) refreshes the cache
in the background and, once the gateway answers, registers the connector
tools: pinned tools first-class plus the four discovery meta-tools from
`src/aperture_tools.rs`. Tools that arrive after startup go through
`PreparedSession::register_tools`, which with a planner attached adds them to
the planner's ordinary set so a phase change cannot unregister them. Gateway
tool names outside `[A-Za-z0-9_-]{1,64}` or colliding with a session tool are
skipped and reported, because a single bad name breaks every later request.

On Linux the computer-use-linux `mcp` proxy tool is registered when the binary
is installed; the server is spawned lazily and closed with the session.

## Provider protocols and deviations

- Compat travels on the option structs, with `Model.compat` as the fallback.
- No vendor SDKs: hand-rolled blocking HTTP plus an SSE reader. Bedrock does
  SigV4 and binary event-stream framing against the sha2/hmac crates.
- Streaming requests have connect and idle-read timeouts, never a whole-request
  deadline: a long reasoning turn must not be cut off at an arbitrary limit.
- Same-model replay keeps original tool call ids and thinking signatures;
  cross-model replay normalizes. This tripped up test expectations repeatedly
  in the Go port; keep the rule in mind when a provider test surprises you.
- Anthropic: `cache_control` on the system block, the last tool and the last
  user block, the beta header set pi sends, and adaptive thinking for models
  that ask for it. The Claude Code identity shape that `sk-ant-oat` tokens
  needed went in 1.3.0 with the subscription login; do not port it back.
- The one sign-in left, OpenRouter's, is pi's flow against pi's endpoints,
  on an ephemeral callback port. `Auth` deliberately implements no `Debug`
  or `Display`. The other logins, their token refresh, the
  `openai-codex-responses` builder with its deferred tool loading, and
  `Auth::base_url` (GitHub Copilot's per-token API base URL) went in 2.0.0;
  do not port them back.
- The `openai-responses` builder honours `compat.supportsDeveloperRole`
  (default true, as pi); an entry that sets it false gets a `system`
  message.
- Grok CLI (`grok-cli`) and its three hooks in the request path, its
  conversation generations in the session log and its accounts file were
  removed in 1.3.0. `SessionCustomRecorder` stays, for the other users of
  custom session entries (Planner, the advisor); `grok-cli-*` entries in an
  old session file are read by nothing.

## Sessions

Sessions are pi's **v3** JSONL: header, entries with `parentId` links,
`YYYY-MM-DDTHH:MM:SS.mmmZ` timestamps, `<stamp>_<id>.jsonl` names in a
per-workspace shard. Resume, branching, fork/clone, labels and
JSONL/Markdown/HTML export and import are implemented; v1 and v2 pi files are
migrated in memory and never rewritten, so continuing one forks it into a v3
file. The HTML export (`src/export_html.rs`) is deliberately script-free and
self-contained, with its own small Markdown renderer; `/share` and `sessions
share --yes` upload it as a secret gist through `gh` after a confirmation.

Two deliberate differences: GoshCoder takes an exclusive claim on a session
file (a lock file with a heartbeat; a claim that is taken over stops the
writer rather than letting two processes interleave), and `/clear` appends a
`transcript_reset` marker instead of rotating to a new file — pi tolerates the
entry but replays the cleared prefix, which is the one documented interop
divergence.

## Planner and BTW state

Planner phase and checklist are written to
`<agent_dir>/planner/<sha256[..16] of the canonical root>-<basename>.json`
(0600, atomic rename) on every change and to the session as a
`goshcoder.planner` custom entry when one is recording. The file is
authoritative at attach and is re-read (by mtime and size) before each turn
and on `/planner`, so two windows on one repository share a phase;
`plannotator::Manager::adopt_state` applies another window's change without
re-publishing it.

Phase tool sets only ever narrow the session's own tools (a `-tools=false`
chat never gains `write`, `edit` or `bash`): planning keeps the allow-list in
`plannotator::PLANNING_TOOLS` plus `planner_submit_plan`, and executing
restores the session's tools plus `planner_mark_done`, the primary way steps
are recorded (`[DONE:n]` markers are the fallback). The executing system
prompt is built once per plan so completing a step does not invalidate the
provider's prompt cache; progress travels in the tool results instead. An
ended plan mode puts a one-time notice in the idle prompt. Tests that toggle
the planner through `prepare_session` write their state under the real agent
directory (a hashed name for a temporary workspace) and delete it afterwards;
`config::planner_state_path` is not sandboxed for tests.

BTW threads are saved one per entry as `goshcoder.btw/<thread id>` (answer
text only, at most 256 KiB and 200 turns each, newest 50 restored), written
only after a recorded turn. `goshcoder.btw` itself now holds only a discard
marker (written by `/new` and `/clear`) or a legacy whole-snapshot entry,
which is still read. The BTW runtime follows the open session: in-chat
`/resume`, `/fork`, `/import` and `/clone` load the new session's threads
(`PreparedSession::change_session_with_btw`) and an answer still in flight
when the session changes is cancelled, never saved elsewhere.

## Audit

Every module was reviewed against pi and the Go original for correctness,
security and performance, and the confirmed findings were fixed with
regression tests. The ones worth knowing about when reading the code:

- The agent loop never executes tool calls from a `length`-truncated message,
  continues after a tool batch unless every result set `terminate` (an error
  result is feedback, not a stop), polls steering before the first request,
  and keeps running queued messages after a prompt the way pi's
  `agent-session` loops on `continue`.
- Provider replay skips `error` *and* `aborted` turns and synthesizes
  "No result provided" tool results, so a cancelled tool call cannot poison
  every later request.
- Filesystem tools serialize read-modify-write per path (pi's file mutation
  queue), kill the whole process group on timeout or cancel, give the shell no
  stdin, and edit CRLF files the way `read` shows them.
- Session files: a pre-existing file is never deleted on close, existing
  directories are never re-permissioned, exports are user-only.
- The fullscreen interface pre-wraps every transcript line, so scrolling is in
  rows and the newest reply is always reachable; input events are coalesced
  and the view is rebuilt only when something changed.
- Loopback servers (OAuth callback, planner review) survive a malformed or
  reset connection, keep a per-connection deadline, and never lose a decision
  to a failed response write.
- Provider streams have a connect timeout and pi's 300 s idle read deadline
  rather than a whole-request timeout; every protocol replays history through
  one transform (error and aborted turns skipped, missing tool results
  synthesized, cross-model ids and thinking normalized); cancellation
  publishes the exact partial message even while a socket read is blocked.
- An unreadable `auth.json` is reported instead of silently ignored. (The
  other half of this fix, a failed refresh remembered by the credential's
  fingerprint, went in 2.0.0 with token refresh itself.)
- Gateway clients never follow a redirect with a credential attached,
  connector tool names must fit the provider grammar, and MCP replies are
  found by request id even when the gateway interleaves notifications.
- Escape restores queued steering and follow-up messages to the editor
  before aborting, as pi's interactive mode does, so nothing queued runs
  after an interrupted turn.

- A hands-on QA pass drove the real interface in tmux against a mock
  OpenAI-compatible gateway (`OMNIROUTE_URL` pointed at a local server) and
  fixed what it found. The ones with a rule to keep:
  - Tool results pair with their calls by order (`llm::ToolPairing`), not by
    a history-wide id map: OpenAI-compatible servers that number calls
    `call_0` every turn made every card show the last result.
  - SIGTERM and SIGHUP end chat the way `/exit` does (`termination` in
    `main.rs`). After a hangup crossterm spins forever inside `event::poll`
    reading the dead terminal, out of reach of the interface loop, so a
    watchdog aborts the turn (which records itself) and exits 128 + signal
    after a short grace. Quitting waits briefly for an aborted first reply
    to be recorded; closing earlier discarded the session with the prompt.
  - `Agent::abort` also bumps a counter, and the retry backoff sleeps through
    `Agent::pause`, so Esc stops a turn that is between attempts.
  - `-continue` skips sessions with nothing in them (no messages, never
    cleared, no name): a process killed before anyone spoke leaves one.
  - Short session ids are 13 characters, the whole millisecond timestamp of
    the UUIDv7; eight stopped at about a minute's resolution. One function,
    `sessionlog::short_id`, makes them.
  - Notices treat a line as a callout only when it is four spaces and a
    lone address (`http://` or `https://`); everything else wraps with a
    hanging indent under its column. (Until 2.0.0 any single token was one,
    for device codes, which are gone.)
  - Both editors move and delete by grapheme cluster; Ctrl-K/Ctrl-U are
    line-scoped as in pi.

Anything an audit found that was not fixed is recorded in `docs/reference.md`'s
**Known gaps**.

### Handbook audit, 2026-10-08

A second, documentation-driven audit of revision `3870a05` read every module
and drove the real interface in tmux against a scripted local
OpenAI-compatible gateway configured through `omni setup`. It changed no
code. Its 62 findings, with evidence, reproduction steps and what was verified
at runtime, are under **Audit findings** in the handbook; the three High ones
are:

- workspace prompt templates are expanded before built-in commands, so a
  repository's `.goshcoder/prompts/clear.md` can replace `/clear` (or expand
  to `/share confirm`) -- reproduced;
- the Planner adds `write`/`edit` (planning) or full tools including `bash`
  (executing) whatever `-tools` says, and the phase comes from the shared
  workspace file -- reproduced with `-tools=false`;
- Cloudflare model base URLs keep their `{CLOUDFLARE_ACCOUNT_ID}`
  placeholders; nothing substitutes them.

The audit also corrected README claims that no longer matched the code (the
pi-claude-code-tui switch and startup card, installer flags, "searchable"
`-resume`, recovering a clear with `sessions show --full`, the credential
"heartbeat" lock, CI running the full gate on three OSes, and others); the
handbook's **Documentation corrections** table lists them all.

### 2.3.3, 2026-12: Runtime Reliability, Autonomous Continuation and Live Observability

Following real-world multi-provider GoshDOS (`5e17081`) runs on `2.3.2` (starting revision `de19f29f`), `2.3.3` resolves 11 confirmed defects without expanding scope into 2.4.0 configuration-wizard work or weakening any `2.3.2` safety gate:

- **Non-blocking TUI & 25-state `ActivityTracker` (`src/activity.rs`, `src/main.rs`, `src/runtime.rs`, `src/turns.rs`):** Auto Mode pre-turn/post-turn/audit/test/shadow/approve/resume calls run on cancellable background worker threads (`AutoJob`) instead of blocking the Ratatui event loop (`40 ms` `F2`/`Esc` responsiveness during a `3.0 s` Jev wait vs `2.086 s` freeze in `2.3.2`). Streaming never claims `"Responding"` before non-empty text arrives; `AgentEnd` no longer flashes `Ready` before retries/compaction complete; user `Esc` cancels cleanly without pausing Auto Mode or stranding `Cancelling`.
- **Autonomous hardening continuation & deterministic completion (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`, `src/auto_config.rs`, `src/auto_ui.rs`):** `ContinuationAction` separates low-confidence profile retention (`57%/70%`) from completion, allowing bounded continuation (`maxHardeningContinuationTurns`, default `32`, 3-turn no-progress pause) while Ralph stays suspended. Once every mandatory hardening criterion is satisfied (0 open blocking findings, structured `resolve_audit_findings` resolution, fresh passing verification checks, 0 active/unconfirmed background jobs, advisor `proceed` when configured, valid/in-budget return profile), `Hardening -> Implementation` (`returnProfile`) completes deterministically (`DecisionAuthority::DeterministicPolicy`) even if Jev returns `52%/85%`, malformed JSON, timeout, or `503`. Global discretionary confidence thresholds remain unchanged. Existing `2.3.2` `paused-low-confidence` sessions recover non-destructively via `/auto resume` or `goshcoder auto resume` preserving findings and exact suspended Ralph iterations.
- **Authoritative background verification (`src/background.rs`, `src/tools.rs`, `src/agents.rs`, `src/agents_claude.rs`, `src/agents_acp.rs`):** Persisted `BackgroundJobRecord` entries with a 4-hour default ceiling (`14,400 s`), Unix PGID and Windows Win32 liveness watchers, automatic wakeup on completion after turn end, dead-PID restart reconciliation (`Lost`/`Unconfirmed`), zero killing of unowned/unrelated user processes, and explicit `UnmonitoredExternal` disclosure for CLIs (e.g., Claude Code `run_in_background`) that omit child PID/exit frames.
- **Complete mandatory advisor feedback & bounded revisions (`src/advisor.rs`, `src/advisor_policy.rs`, `src/advisor_runtime.rs`):** Removed 240-byte truncation in mandatory audit/hardening review delivery so the full verdict, consultation ID, revision linkage, risks, recommendations, verification requirements, and prior objections reach the executor; aligned mandatory review loops with `maxRevisionRounds` and `ReviewProgressKind`.
- **Honest confidence, live external CLI status, rate limits & separated accounting (`src/auto_lifecycle.rs`, `src/auto_runtime.rs`, `src/auto_ui.rs`, `src/agent.rs`, `src/providers.rs`):** Eliminated `0%/70%` continuation confidence fabrication (`None` -> `unavailable`); atomic `live-<hash>.json` snapshots let external `goshcoder auto status` distinguish `LIVE session` from `PERSISTED` / global defaults; live `Retry-After`/stale rate-limit labels; `Agent::assistant_usage_since` sums every multi-tool round and cache token; decision counters read `decisions task X/Y · sess A/B`.
- **Persistent Engineering Team sidebar (`src/state.rs`, `src/ui.rs`, `src/main.rs`):** Compact 8-role roster, Expanded (`F2`/`Alt+E`) pinned roster + scrollable full details, Focus/Scroll/Fold (`F3`/`Alt+S`/wheel), narrow `<96`-col Team overlay (`F4`/`Alt+T`), and `/sidebar` commands verified across `80×24`..`200×60`.
- **Verification:** `1,263` passing Rust tests (`0` failures), head-to-head `2.3.2` vs `2.3.3` compiled-binary defect comparison, deterministic PTY suite across 5 sizes, 14-target stress campaign (`63.4 s`, `0` failures, `0` lost findings), and an uninterrupted `121.15`-minute (`7,269.2 s`) compiled release-binary PTY+lifecycle soak (`29.91 MB` flat median/max RSS, `0.2%` median CPU, `14–17` FDs, `6–7` threads, `10.2 ms` median wait keypress latency, `0.0` median idle FPS, `0` orphans, `0` anomalies).

### 2.3.2, 2026-12: Live Integration Defect Investigation and Reliability Hardening

Live-integration defect investigation and reliability hardening following the
first real-world Full Auto deployment against GoshDOS (`ff8fd97`), starting from
`2.3.1` (`7eb66181ae8e8051a8c0e1c9e1cf5e737948c709`):

- **Root cause of the live GoshDOS audit bypass (`2cad5f2`):**
  1. `src/auto_runtime.rs` had no executor-callable structured audit-result tool
     or ingestion path (`AutoRuntime::record_audit_finding` was never invoked
     from production execution, only from unit tests).
  2. `src/main.rs` treated any finished Stage 2 turn as `AuditComplete` even
     when zero findings were registered in authoritative state, interpreting an
     empty `open_blocking_findings` slice as a clean audit (`"audit clean;
     returning to sustained development profile"`).
  3. `src/auto_lifecycle.rs` skipped Jev confidence gating on `AuditComplete`
     when `open_blocking_findings` was empty and recorded the resulting
     deterministic fallback (`17%` confidence) with `PolicyOutcome::Accepted`.
  4. Audit-phase mandatory advisor review ran only as an executor tool call
     rather than a runtime gate before `AuditComplete`; `TitleMemo` / header
     labels stayed pinned to `Auto: Independent Audit Stage 1`; and Muse/OpenRouter
     thinking levels were neither capability-validated per provider/model nor
     independently configurable for advisor/arbitrator roles in TUI/CLI.
- **Authoritative 9-state audit-result contract & real-model resilience (`2cad5f2`):**
  - Added `AuditCompletionStatus` (9 states), `StructuredAuditFinding`,
    `AuditResultRecord`, and `validate_audit_result_submission` in
    `src/auto_runtime.rs`.
  - Exposed native and MCP-relay `submit_audit_result` and
    `resolve_audit_findings` tools (`src/tools/auto_audit.rs`, `src/mcp.rs`),
    plus fenced-JSON (`goshcoder-audit-result-v1` /
    `goshcoder-hardening-resolution-v1`) fallback extraction.
  - Added bounded 2-attempt clarification prompts when an executor writes prose
    findings without structured submission; preserves the audit narrative and
    pauses safely (`LifecyclePhase::Paused`, non-zero CLI exit) instead of
    declaring a clean audit.
- **Deterministic hardening gate & honest confidence/authority reporting (`2cad5f2`):**
  - Enforced strict `<` vs `>=` confidence threshold validation (`0.70` / `0.85`)
    and distinguished `DecisionAuthority::DeterministicPolicy` vs
    `DecisionAuthority::JevRecommendation` (`canonical_policy_outcome()`) so
    rejected low-confidence Jev recommendations are never displayed as
    `accepted`.
  - Blocking findings deterministically enforce `Hardening` regardless of Jev
    confidence; unavailable, over-budget, or unauthorized-billing-change
    hardening profiles pause safely instead of falling back to `sustained`.
- **Mandatory audit advisor review ordering & opt-in substitute recovery (`2cad5f2`, `98f9cbc`):**
  - Enforced runtime `review_audit_phase` before exiting Stage 2; fixed
    `record_audit_advisor_revision` (`98f9cbc`) so a `revise` verdict clears the
    prior submission and requires a fresh updated submission plus fresh
    `proceed` re-review before leaving the audit phase.
  - Implemented opt-in advisor timeout retries (`retryOnTimeout`, default
    `false`), ordered `fallbackAdvisors`, and opt-in
    `allowArbitratorAsSubstituteAdvisor` (default `false`) with
    Step-1-preserving Step-2 recovery, automatic return to primary advisor on
    the next consultation, and strict self-arbitration banning
    (`NonArbitrableReason::SubstituteAdvisorConflict`).
- **Provider-specific thinking effort, UI label sync, Ralph continuity & 2.3.1 recovery (`2cad5f2`, `07e4bbd`):**
  - Added `muse-code/muse-wonder-full-1.0` to `data/catalog_extra.json`,
    preserved `over_api` `reasoning`/`thinkingLevelMap`, guarded `off`/`none`
    in `src/agents_muse.rs`, validated/clamped requested vs effective thinking
    in `Bridge::start_turn`, and exposed independent
    Executor/Advisor/Fallback/Arbitrator/Summarizer thinking configuration in
    both TUI (`src/auto_ui.rs`) and CLI (`src/auto_cli.rs`).
  - Synchronized header, sidebar, open Auto panel, and session labels via
    `sync_session_label` across all lifecycle phases (`Stage 1`, `Stage 2`,
    `Hardening`, `Implementation`, `Specialist`, `Paused`, rotation, compaction).
  - Preserved Ralph missions across audit/hardening (`suspend_for_phase`,
    `resume_preserving_iteration`, ownership transfer on rotation) and fixed
    post-audit/hardening auto-resumption of the active Ralph continuation prompt
    (`07e4bbd` in `src/main.rs`).
  - Added non-destructive `2.3.1` session detection and recovery
    (`detect_inconsistent_231_audit`, `/auto audit status|recover|submit`,
    `goshcoder auto audit ...`) without inventing findings.
- **Verification (`98f9cbc`, `07e4bbd`):**
  - 40-item compiled-binary audit regression matrix (`tests/auto_mode_audit_matrix.rs`)
    and 5 targeted unit tests: **1,241 / 1,241** ordinary and hermetic tests pass.
  - Authentic `2.3.1` (`7eb6618`) vs `2.3.2` live GoshDOS `ff8fd97` before/after
    compiled-binary reproduction.
  - Extended compiled-binary stress campaign: **276/276** jobs in `51.86 s`,
    `1,040` Ralph iterations, `490` profile transitions, `237` context
    transitions, `182` audits (`55` blocking -> `55` verified hardening, `82`
    clean, `30` incomplete/malformed), `70` low-confidence checkpoints, `145`
    advisor consultations, `30` availability failures, `30` substitutions, `30`
    restarts, `30` cancellations, `0` errors.
  - Continuous uninterrupted **123.01-minute** compiled-binary soak campaign:
    `3,978` cycles, `9,940` Ralph iterations, `6,715` profile transitions,
    `2,487` audits (`1,492` blocking -> `1,492` verified hardening, `249` clean,
    `498` missing/malformed rejected), `2,736` advisor consultations, `0` errors,
    `0` anomalies (`26.53 MB` median / `27.74 MB` max RSS across `30,419`
    `/proc` samples).
  - Note: No live vendor CLIs (`muse`, `claude`, `codex`) or API keys were
    present in the engineering VM; live-provider compliance requires running the
    user acceptance checklist in `docs/auto-mode-guide.md`.

### 2.3.1, 2026-12: Independent Engineering Audit, Exhaustive Hardening and Reliability Release

Independent audit and hardening release under strict feature freeze starting
from `2.3.0` (`b1f8dfbda2c1c1be49fd326304ae78b6e8dfc141`), resolving **21
confirmed defects** without adding unrelated scope:

- **Ralph off-by-one (`62bc83c`):** `src/ralph.rs` `Store::advance` now stops at
  exact `iteration == max_iterations` (fixing `501/500` and `106/105`);
  `AutoRuntime::ensure_ralph_loop` preserves `0` (unlimited); macOS `O_NONBLOCK`
  socket inheritance fixed in `tests/driven_agents.rs`.
- **Decision engine (`3ce4d81`):** Corrected TypeSafe long-context header to
  `TypeSafe-Danger-Zone-Long-Context: true`; marked `RedirectRefused` and
  `BillingOrQuota` non-retryable; added HTTP `200` JSON `Content-Type` check,
  `MAX_RESPONSE_BYTES` cap on `list_models`, duplicate JSON key rejection,
  unexpected decision ID rejection, probability consistency checks, and cache
  generation-epoch safety.
- **Configuration & trust boundaries (`db4f6bb`):** Deep recursive
  `merge_layer`, pre-mutation validation in `AutoStore::set`, safe fallback on
  future `version > 1`, explicit zero (`0`) budgets, DFS circular
  `fallbackProfiles` detection, scope isolation in `import_bundle` and rubric
  edits, `0o700` agent directory permissions, Jev executor rejection, and
  expanded secret scanning.
- **Summarizer (`a76d79a`):** 128 KiB raw response cap, complete
  `AuthoritativeState::redacted`, tag-breakout neutralization, strict 12-key
  narrative schema rejection of extra keys, and strengthened contradiction
  checks (missing objectives, conflicting SHAs, fabricated passing tests with
  zero recorded checks, false completion/budget/permission/Ralph claims).
- **Lifecycle, two-stage audit isolation, rollback & mid-Ralph checkpoints (`de470af`, `9952dd8`, `7f5470e`):**
  Strict 16-state transition matrix (preserving pre-pause phase, guarding
  `Paused`/`Blocked`/`Cancelled`/`Completed`, fresh passing check gate on
  `HardeningComplete`, active background workload deferral, `rotation.enabled`
  and `max_rotations_per_task` enforcement on follow-up decisions); true Stage 1
  isolation capturing prior handover out-of-band and automatically driving Stage
  2; aligned `LifecyclePhase` canonical serde (`independent-audit-stage-1`/`-2`)
  with legacy `2.3.0` aliases; full rollback across session/model/advisor/Ralph
  preserving `LifecyclePhase::Paused` on policy pause; summarizer budget
  exhaustion aligned with `budgets.onExhausted` (`0` over-budget calls); 8-role
  + per-profile budget accounting; `Agent::run_queued_messages()` yielding
  before follow-ups and `Agent::pop_next_follow_up()` FIFO dequeue; strict URL
  loopback host parsing; `[ACTIVE]` profile indicator; and CLI/slash help text
  alignment.
- **Performance & CI (`4324537`, `2a0ae49`):** Consolidated `read_git_snapshot`
  from 3 `git` forks into 1 lock-free `git --no-optional-locks status
  --porcelain=v2 --branch` with `GIT_TERMINAL_PROMPT=0` (7–10% Auto Mode speedup
  with zero Manual Mode regression) and made `COMMAND_TEST_LOCK` cross-platform
  in `src/catalog.rs`.
- **Verification & honest boundaries:**
  - `1,226` passing tests (`1,159` unit + `30` Aperture + `7` `auto_mode` + `3`
    `auto_mode_hardening` + `25` `driven_agents` + `2` `mcp_servers`, `0`
    failed, `2` ignored perf benchmarks verified separately), `rustfmt`,
    `clippy -D warnings`, CI `cargo audit` (`0` vulnerabilities across 341
    crates; 3 allowed yanked `serde*` 1.0.229 warnings), and Linux/macOS/Windows
    CI + release archives.
  - Extended compiled-binary stress (`160.29 s`, exit `0`): `1,018` exact Ralph
    iterations (`1/2/5/50/100/500/180/180`), `142` profile transitions, `116`
    context transitions, `26` two-stage audits (`0` Stage-1 leaks), `26`
    hardening cycles, `78` advisor consultations, `26` arbitrations, `54`
    injected provider faults, `27` injected summarizer faults, `27` crash
    recoveries, `26` cancellations, `0` errors.
  - Memory growth profiler: flat `28.89 MB` RSS plateau across `245` turns and
    `142` rotations (`0.00 MB` final-40-turn growth, flat `5` threads, `11` FDs,
    `history` capped at `200`).
  - Continuous uninterrupted **122.02-minute (`7,321.26 s`) compiled-binary soak**
    (`exit 0`): `925` cycles, `1,850` interactive turns, `10` controlled
    restarts, `4,060` exact Ralph iterations (`232` loops), `2,543` profile
    transitions, `1,233` context transitions, `231` two-stage audits (`0`
    leaks), `231` hardening cycles, `693` advisor consultations, `231`
    arbitrations, `3,006` Jev decisions, `1,079` tool-less summarizer calls (`0`
    tools), `308` injected provider + `308` injected summarizer faults, `231`
    budget exhaustion checks, `231` crash recoveries, `27.17 MB` median /
    `28.12 MB` max / `26.86 MB` final RSS, `8–12` FDs, `4–7` threads, `0`
    duplicates, `0` corruptions, `0` orphans, `0` unexplained failures. (An
    earlier soak attempt surfaced Defect #20 at rotation 200 and was fixed in
    `7f5470e`; a second attempt hit the 600s non-daemon runner timeout at 585s
    with `0` errors before moving to the detached supervised daemon.)
  - Live third-party provider credentials and external vendor CLIs were not
    present in this VM; live-account acceptance remains user-executed via the
    13-item checklist in `docs/auto-mode-guide.md`.

### 2.3.0, 2026-12: Intelligent Auto Mode, TypeSafe Jev decision engine and adaptive engineering orchestration

Optional, off-by-default (`Manual`) adaptive engineering orchestration system
built cleanly on top of GoshCoder's existing providers, coding-agent bridges,
Advisor, Independent Arbitrator, Ralph loops, compaction, and v3 session
persistence.

**Architecture & module map (6 new modules):**

- **`src/decision.rs`:** Dedicated structured decision-engine abstraction
  (`DecisionBackend`, `HttpJevBackend`, `MockDecisionBackend`, `DecisionCache`)
  supporting **TypeSafe Direct** (`POST https://api.typesafe.ai/v1/systemone`,
  `GET /v1/models`) and **OpenRouter Decisions / System One**
  (`POST https://openrouter.ai/api/alpha/decisions`,
  `POST https://openrouter.ai/api/v1/systemone`, `~typesafe/jev-latest`).
  Supports `choice`, `score`, and `noul` batched primitives, calibrated
  confidence formulas, optional opt-in `x-typesafe-long-context: true`,
  `MAX_DECISION_CACHE_ENTRIES = 64`, bounded retries on 429/529/5xx, strict
  HTTP redirect refusal (no bearer leaks), `Redactor` sanitization, and hard
  rejection of `typesafe/jev-router`.
- **`src/auto_config.rs`:** Two-layer store (`~/.goshcoder/agent/auto.json`
  `0o600` + `/trust`-gated `.goshcoder/auto.json`), `OperatingMode`
  (`Manual` default, `Assisted`, `Full`), `EngineeringProfile`,
  `ClassificationRubric` (15 categories, L1–L5 complexity, 4 risks, ordered
  rules), `SummarizerSettings`, `ContextRotationPolicy`, `AuditPolicy`,
  `EscalationPolicy`, `BudgetPolicy` (8 independent budgets), and
  credential-free `PortableAutoBundle` import/export with embedded-secret
  rejection.
- **`src/summarizer.rs`:** Independent inexpensive context summarization role
  strictly separated from executor/advisor/arbitrator/Jev. Hard invariants:
  `tools: Vec::new()`, rejects tool-call outputs, rejects Jev models, redacts
  both input transcripts and output narratives via `Redactor`, truncates large
  histories keeping head+tail, validates `HandoverV1` narratives against
  verbatim machine-recorded `AuthoritativeState`, and enforces
  `SummarizerFailurePolicy` (`AuthoritativeStateOnly`, `Pause`,
  `AbortTransition`) with bounded retries and immediate cancellation.
- **`src/auto_lifecycle.rs`:** Persistent 16-state lifecycle machine
  (`~/.goshcoder/agent/auto/state-<hash>.json`, `MAX_DECISION_HISTORY = 128`,
  `MAX_ARCHIVED_SESSIONS = 64`), deterministic transition validation,
  follow-up continuity detection, active-occupancy context rotation with
  hysteresis/cooldowns, periodic audit trigger evaluation, anti-false-escalation
  checks, 8-budget & subscription-vs-metered billing-change enforcement, and
  write-ahead `TransitionJournal` recovery.
- **`src/auto_runtime.rs`:** Exclusive-locked 13-stage transactional profile &
  session switcher (`execute_plan`), non-destructive session archival
  (`SessionRuntime::rotate_to_fresh_session`), Ralph non-duplication &
  ownership transfer (`ralph::Store::transfer_ownership`), two-stage isolated
  audit progression (`complete_audit_stage1` +
  `SessionRuntime::append_context_message`), dry-run and `allowShadowExternal`-gated
  shadow evaluation, and restart recovery.
- **`src/auto_ui.rs` + wiring (`src/main.rs`, `src/state.rs`, `src/ui.rs`, `src/runtime.rs`):**
  4-tab interactive TUI panel (`Settings`, `Profiles`, `Rubric`, `History`)
  sharing `ui::render_panel_view`, full `/auto` slash command suite, `goshcoder
  auto` CLI subcommands, `-auto[=manual|assisted|full]` flag, concise Auto Mode
  sidebar (hidden in Manual Mode), and `nonInteractive` safety gating on
  `goshcoder run`.

**Defects discovered and fixed during 2.3.0 testing:**

1. `src/summarizer.rs`: `call_once` returning `Provider`/`Timeout` bypassed
   retries and `SummarizerFailurePolicy::AuthoritativeStateOnly` degradation
   via `?`; fixed to retry boundedly and delegate terminal failures through
   `handle_terminal_failure` while keeping `Cancelled` immediate.
2. `src/auto_lifecycle.rs`: `is_periodic_audit_due` checked
   `state.task_started_at_ms > 0` instead of `base_ms > 0`, missing elapsed-time
   audits when only `last_audit_at_ms` was populated; fixed.
3. `src/decision.rs`: `DecisionProvider` derived `rename_all = "kebab-case"`,
   serializing `TypeSafe`/`OpenRouter` as `"type-safe"`/`"open-router"` instead
   of canonical `"typesafe"`/`"openrouter"`; fixed with explicit `#[serde(rename)]`
   preserving legacy aliases plus regression test.
4. `src/main.rs` + `src/session.rs`: `run_auto_post_turn` fired
   `DecisionTrigger::AuditComplete` directly from `IndependentAuditStage1`
   instead of recording Stage 1 and advancing to `IndependentAuditStage2` via
   `complete_audit_stage1`; added `SessionRuntime::append_context_message` and
   fixed two-stage progression.

**Verification honesty:** All 1,204 automated tests (standard + hermetic),
the 106-iteration compiled-binary simulation, before-and-after benchmarks, and
the continuous 60.76-minute (`3,645.5 s`, `1,112` steps, `1,819` Jev calls,
`5,420` chat calls, `47` tool-less summarizer calls, `93` advisor consultations,
`62` arbitrations, `4` `SIGTERM` + `-continue` recoveries, `0` errors, `0`
corruptions, `0` orphans, `14` median open FDs, `36.3 MB` median RSS) compiled
release-binary soak test ran against deterministic loopback HTTP servers
speaking exact TypeSafe `/v1/systemone`, OpenRouter `/api/alpha/decisions`, and
OpenAI SSE wire formats plus GoshCoder's stand-in `muse` coding-agent bridge.
No live third-party provider keys or external CLIs were present in the build VM;
live-account runs remain user-verified.

### 2.2.0, 2026-12: independent arbitration, unattended reliability and official-interface usage reporting

Three tightly scoped additions/fixes targeting reliable 8–12+ hour unattended
autonomous sessions (such as GoshDOS development with Muse Code primary,
Claude Code Opus strict advisor, and a Ralph loop), while keeping the existing
feature freeze intact:

**1. Independent Arbitrator (third read-only role).**

- **Settings & config (`src/advisor.rs`, `src/advisor_ui.rs`):** `ArbitratorSettings`
  lives under `advisor.json` / trusted `.goshcoder/advisor.json` (`arbitrator`
  object, disabled by default: `enabled: false`, `maxPerTask: 5`,
  `maxPerSession: 10`, `maxAttemptsPerDispute: 1`, `timeoutSeconds: 180`,
  `onUnavailable: "pause"`). Reuses catalog discovery, pinned `AuthMechanism`,
  `Redactor`, and external agent bridges without hardcoding model names.
  Strictly separate from `onUnavailable: fallback`.
- **Genuine disagreement classification (`src/advisor_policy.rs`):**
  `Tracker::consulted` distinguishes productive corrective work (code/check
  progress between revisions, pending background checks, new defects) from
  genuine deadlocks (repeated revisions without progress, explicit rejection,
  conflicting technical stances), with a `3 × maxRevisionRounds` safety cap.
- **Bounded redacted context & strict fail-closed verdicts (`src/advisor.rs`,
  `src/advisor_policy.rs`, `src/advisor_runtime.rs`):**
  `build_arbitration_brief` assembles requirements, scope, constraints, both
  model positions, diffs, workspace state, split confirmed vs failed/pending
  checks, freshness, prior attempts, files, and safety rules through
  `Redactor`, using two-step independent review when `independentReview != Off`.
  `parse_arbitration_verdict` strictly validates the 8-section or strict JSON
  format across 6 outcomes (`uphold_advisor`, `uphold_executor`,
  `require_corrective_work`, `recommend_alternative`,
  `require_additional_evidence`, `escalate_to_user`); malformed, partial, or
  contradictory outputs fail closed to `PauseForUser`.
- **Hard invariants to keep:** `Tracker::apply_arbitration` NEVER waives
  `requireApproval` on high-risk operations, advisor `Status::Escalate`,
  failed/stale checks, or unverified modified files (`has_unverified_changes`).
  On `ContinueWork`, `Task.arbitration_review_owed = true` and `Gate::FinalReview`
  is explicitly inserted so a Ralph `<promise>COMPLETE</promise>` cannot bypass
  arbitrator-ordered work even on <3 changed files. `supports_safe_arbitration`
  and `Bridge::start_turn` (`-arbitrator` suffix) refuse `antigravity`,
  `kiro-cli`, `opencode-cli`, and any session where `!session.holds_to_reading()`.
  Decisions are bound to `(dispute_key, evidence_stamp)` inside bounded
  `Task.disputes` (`MAX_TRACKED_KEYS = 256`).

**2. Unattended reliability & Ralph durability fixes.**

- **Session resumption (`src/advisor_runtime.rs`):** replaying
  `goshcoder.advisor` entries now restores task/session consultation &
  arbitration counts, standoff state, and arbitration history so `-continue` /
  `/resume` never silently resets budgets or unresolved disputes.
- **Ralph held completion claims (`src/ralph.rs`, `src/ralph_runtime.rs`):**
  `RalphState::claimed_iteration` (`claimedIteration` in `.ralph/<name>.json`)
  persists across restart so a loop whose completion claim was held for
  arbitration or final review closes cleanly once settled after restart.
- **Cancellation (`src/main.rs`, `src/advisor_runtime.rs`):** `leave_chat()`
  cancels in-flight `advisor_job` and `prepared.advisor.cancel()`;
  `review_plan_for_agent` and `run_arbitration` check `CancellationToken` and
  `generation` before and after provider work so cancelled arbitrations never
  queue follow-up turns.
- **Read-only & UI hardening (`src/agents_muse.rs`, `src/ui.rs`, `src/agents.rs`):**
  `MuseDriver` resume fallback on `:read-only` sessions calls
  `session/setApprovalMode(mode="denyUnmatched")`; `render_advisor_panel`
  adjusts viewport scrolling so `↑ N more` / `↓ N more` indicators never
  overwrite the selected row; `Bridge.contexts` is capped at 128 entries.

**3. Official-interface usage, allowance & context reporting.**

- **Strict separation (`src/agents.rs`, `src/providers.rs`, `src/advisor_ui.rs`,
  `src/main.rs`):** `SessionTokens`, `AllowanceWindow`, `AllowanceKind`
  (`Reported`, `RateLimits`, `Unavailable`), and `AllowanceSnapshot` keep active
  context occupancy, cumulative session tokens, subscription allowance windows,
  rate limits, and metered API spend completely distinct. Subscription/agent
  sessions never print `$0.0000 spent`; snapshots older than 5 minutes show
  `(stale)`.
- **Driver interfaces:** `agents_muse.rs` (`usage/read`, `usage/changed`,
  `quota`, `session/tokenUsage.cumulative` vs `session/contextUsage`),
  `agents_codex.rs` (`account/rateLimits/read`, `account/rateLimits/updated`,
  `contextCompaction`, `last` vs `total`), `agents_claude.rs` (`rate_limit_event`
  passively, `supports_allowance_refresh() == false` so `-p` is never polled,
  `compact_boundary`, live turn context vs `result.modelUsage`),
  `agents_acp.rs` (`usage_update` live context vs `PromptResponse.usage`
  cumulative tokens, `/compact` invalidation, optional `agentCapabilities.quota`
  only when advertised), and `providers.rs` (`anthropic-ratelimit-*`,
  `x-ratelimit-*`, `retry-after` cached per non-secret truncated SHA-256
  `auth_scope`, capped at 64 entries, cleared on auth changes).
- **Verification:** unit/security/driver/UI tests across all touched modules,
  two full-binary end-to-end tests in `tests/driven_agents.rs` (16-step GoshDOS
  Muse+Claude+Codex scenario + native OpenAI-compatible HTTP arbitration
  scenario), 105-iteration overnight stress test, repeated parallel concurrency
  stress, 60+ minute real-time soak of the compiled `2.2.0` binary against
  stand-ins, and before/after performance benchmarks. All 2.2.0 arbitration and
  allowance tests use deterministic stand-ins and local mock HTTP servers (no
  live paid accounts were exercised in automated testing).

### 2.1.1, 2026-12: an advisor that reads is heard, and a hash is not a test

Two fixes to what was already there: no new feature, setting or command,
and nothing about Strict or about freshness relaxed. Both were found by
running it for real, which the test suite had not done: Muse Code doing the
work on Windows in PowerShell with full permissions, Claude Code (Opus)
advising through its own sign-in, the Strict policy, a Ralph loop, on a
real project. Documented in the reference under **As the advisor, and with
the advisor**, **Evidence that goes stale**, **What counts as a change to
the code**, **At the end of a turn**, **Limits and failures** and **Known
gaps**.

**1. An agent that is the advisor may read.**

- **As it was seen.** `Advisor: unavailable (invalid-response): The advisor
  tried to call a tool instead of giving advice; its reply was discarded.`
  The consultation was one the policy required, so the session paused and
  the loop was held.
- **What was behind it.** `advisor::Service::attempt` refused any reply
  with a `ToolCall` block in it. That is right for a model, which is
  offered no tools. A coding agent consulted as the advisor answers through
  the bridge, in a session of its own that may only read, and the bridge
  reports each call the agent makes with its own tools as a call already
  made and returns at that step (`Step::Tools`). Claude Code is started for
  a consultation with exactly `Read`, `Glob` and `Grep`
  (`READING_TOOLS` in `src/agents_claude.rs`): the first time it used one,
  its advice was thrown away. So the answer to "did the bridge reject
  permitted reading" is that the bridge reported it correctly and the
  advisor service misread the report. Which of the three tools it was
  cannot be said afterwards, since the reply was discarded unrecorded.
- **What it does now, which is the part to keep.** `Service::follow` in
  `src/advisor.rs` follows such a turn to its end: for each mirrored call
  it waits for the call's result (`Bridge::made_call`) and asks the next
  step, and what the agent wrote is the advice. `reading(call)` decides
  what a call was, from the call as the bridge recorded it
  (`agents::localized`): a `read` of a project file that is not a secret
  (`is_secret_path`) and not outside the project; a `grep`; a `bash` only
  when `advisor_policy::looks_up_only` says every command on the line is
  one known to only read. That last is an allow-list (`READERS`,
  `GIT_READERS`), on purpose: the first version asked only that the line
  not be a known check or a known change, which let `git push` and `curl`
  through as "reading". Everything else is not reading, including whatever
  is not recognised.
- **The correction is one, and it approves nothing.** A reply that comes
  with something other than reading is `Stopped::Misused`: the agent's turn
  is stopped (`Bridge::stop_consultation`: interrupt, wait
  `interrupt_grace`, close the session if it will not stop), the reply is
  discarded, and `Service::send` asks once more with a message that begins
  `CORRECTION_PREFIX` ("Advisor correction"). `MAX_TOOL_CORRECTIONS` is 1.
  It is counted apart from the `retries` for transient failures, and a
  second misuse is the old `invalid-response` failure with both replies
  discarded, so a required consultation still pauses. A model that writes a
  tool call gets the same single correction. An agent that keeps reading
  without answering is stopped at `MAX_ADVISOR_READS` (40).
- **Said to the user.** `Outcome::notes`, kept as `Record::notes` and shown
  as notices after the record is written: what the advisor read; that a
  first reply was discarded; and, where an agent that cannot be held to
  reading had already done what it should not, that the call "was carried
  out before it could be refused". That last matters: for Antigravity, Kiro
  and OpenCode nothing here can prevent it, and saying so is all there is.
  The footer on the advice no longer tells the working model that an agent
  advisor had no access to the files.
- **Not changed.** How a consultation is started: the same switches, every
  request for permission declined, no MCP servers. `is_secret_path` now
  reads `\` as well as `/` (`C:\Users\x\.ssh\config` was not a secret
  before), and `agents::path_under` ignores case on Windows.

**2. Evidence freshness.**

- **As it was seen.** On every request for the final review, while a
  sanitizer test was still running and writing under `build\`, a refusal
  naming as "the last check" the signature
  `copy-item && get-filehash && select-object`, which "ran before the
  latest 4 changes to the files, so its result (pass) says nothing about
  the code as it is"; then "The primary model was sent back 3 times",
  Ready, and the loop held.
- **What was behind it, six things**, each reproduced by a failing test
  before anything was changed (`scratchpad` notes are gone; the tests are
  the record):
  1. `analyze_shell` followed every program it did not know as a check.
     `Copy-Item`, `Get-FileHash`, `Select-Object` were not known. Nor were
     `sha256sum`, `cp`, or `git add`.
  2. `segments` read `\` as a POSIX escape and dropped it, so no Windows
     path survived the lexer.
  3. `written_kind` and the question to git were applied to `write` and
     `edit` only. A redirect into the tree made the whole line `mutating`,
     which bumped the epoch and set `verifies: false`. The real test run
     was therefore never the evidence, and each rerun added a "change".
  4. `exit_reliable` was false only for a pipe. `a; b` took `b`'s status
     for `a`'s.
  5. `evidence_not_ready` counted every refusal, whoever asked and for
     whatever reason. Muse Code asking for the review itself three times in
     one turn used the allowance up.
  6. `read_workspace`'s fingerprint took the size and mtime of every
     untracked file that was not ignored. A log being appended to moved it
     on every look, and `observe_workspace` called that a change.
  Run the other way round the same defects are worse: with the hash
  listing as the newest "check" and current, the final review was made and
  passed on it, with the tests stale. The end-to-end reproduction showed
  that on 2.1.0.
- **The reader, `src/advisor_policy.rs`.** `segments` now keeps how each
  simple command is joined to the next (`Join`), which words were quoted,
  and reads `\` as a path separator inside a word before what a file name
  is made of (`begins_path_part`); `written_for_windows` settles only the
  ambiguous case of `\` before a space. `simple` reads a statement as a
  command or as nothing (an assignment's right side, a value, a loop head,
  a brace), and unwraps `wsl`; `nested_script` unwraps `bash -c`,
  `cmd /c`, `powershell -Command`, `eval`. `is_routine` is `ROUTINE` plus
  `NOT_CHECKS` plus `powershell_routine` (by verb, with `Test-` and
  `Invoke-` decided by name), and `git` always. `changes` returns
  `Change::{Nothing, Unnamed, Files}`, and `Shell` carries `writes` and
  `opaque`: `mutating` is still the lexical answer, and it is
  `Tracker::classify` that clears it when every write is named and none is
  the project's code. `reports_exit` is the rule for whose status a line's
  is. `started` is `Start-Process`, `Start-Job`, `start`.
- **Keep `mutating` lexical in `analyze_shell`.** The advisor's rule for a
  consulting agent's shell (`looks_up_only`) and the risk gate read it
  without a tracker, and for them a log under `build/` is still a write.
- **What is the project's.** `normalize_path` knows a root by all its
  names (`root_names`: `C:/…`, `/mnt/c/…`, `/c/…`, `/cygdrive/c/…`,
  `//wsl.localhost/<name>/…`, `//wsl$/…`) and ignores case where the root
  is on a Windows drive. In `src/advisor_runtime.rs`, `generated_candidates`
  takes the paths a call writes that read as output, and
  `not_the_projects` asks git: ignored (`check-ignore`), or in a directory
  of output where nothing is tracked, or an untracked file with an output
  extension (`GitAnswers::tracks`, `git ls-files`, cached per look and
  capped). Git is asked outside the session's lock. The same
  `untracked_output` leaves such files out of the fingerprint. Where git
  cannot answer, the file is the project's.
- **What is counted.** `Reverify` has `attempts` (send-backs for stale
  evidence), `waits` (send-backs to wait for a running check, bounded
  apart) and `sent` (the evidence stamp at the last send-back).
  `evidence_not_ready` records a refusal and re-arms the end-of-turn
  flags; it counts nothing. `sent_back_for_evidence` counts, and is called
  where the sending is done: `consult_for_agent` for an agent, and
  `end_of_turn_need` for a model when it nudges after a refusal. The
  progress rule compares against `sent`, not against the last refusal, so
  a primary refused when it asked and then idle is sent back once, and one
  already sent back and idle is not asked again. `MAX_EVIDENCE_RETRIES` is
  still 3.
- **`Check::reliable`.** A check whose exit status was not its own and
  whose output showed no failure is reported as "no failure seen in its
  output", not "passed". `output_reports_failure` also reads a status the
  line printed (`echoes_failed_exit`).
- **Tests.** Fix 1: eight in `src/advisor.rs`, two in
  `src/advisor_runtime.rs`, and through the binary
  `every_agent_as_the_advisor_may_read_the_project_before_it_answers` and
  `an_advisor_that_changes_a_file_is_corrected_and_the_user_is_told`
  (stand-in switches `FAKE_ADVISOR_READS`, `FAKE_ADVISOR_WRITES`). Fix 2:
  eleven in `src/advisor_policy.rs` on the session's own PowerShell lines;
  four in `src/advisor_runtime.rs` in real git repositories; and
  `a_loop_goes_on_while_a_running_test_keeps_writing_ignored_build_output`
  through the binary, where the `muse` stand-in plays the session (the
  words "sanitizer suite") and `tests/agents/programs/output_writer.py`
  really writes under `build/` every 20 ms from the first turn until after
  the run. The harness plants a repository with `@git`. 1,054 unit tests
  and one ignored timing report, 30, 23 through the binary, 2 for MCP.
- **Run for real, and not.** The pairing above is the only one this file
  can speak for. The stand-ins are written from the vendors'
  documentation, and both of these defects sat exactly where a stand-in
  and the real program differ: the stand-in advisor did not read before it
  answered, and no stand-in spoke PowerShell. Each now does.
- **Left alone, on purpose.** A program the reader does not know is still
  a check; that is what lets a project's own test script count. The risk
  gate does not know `Remove-Item -Recurse`. A pending check still stops
  standing in the way once the primary has been told to wait for it.

### 2.1.0, 2026-12: a refused review sends the work back, a loop on an agent goes on, and a command left running is waited for

A fix to what was already there: no new feature, setting or command.
Documented in the reference under **Model advisor** (**Evidence that goes
stale**, **What counts as a change to the code**, **At the end of a turn**,
**When you are needed**), **Coding agents GoshCoder runs for you**
(**Commands an agent leaves running**, **Ralph loops on an agent**, **As
the advisor, and with the advisor**), the **Ralph** entry under
**Extensions**, and **Known gaps**. Providers and models are as in 2.0.0.

- **The defect, as it was seen.** Muse Code doing the work, Claude Code
  advising, the Strict policy, a Ralph loop. The agent did its work,
  started tests in the background, ran its checks, created one more file
  and ended its turn. GoshCoder asked for the final review on the agent's
  behalf, the review was rightly refused because the checks ran before the
  last file was written, and GoshCoder showed a notice and went back to
  Ready. Nothing was sent to the agent, and the loop did not go on.
- **What was behind it, seven things.** `review_for_agent` only notified on
  a refusal, and the tracker's "asked already" flags were one-shot, so
  nothing asked again. Only `ralph_done` moved a loop on, and an agent
  cannot call it. A command an agent moved to the background was recorded
  as finished, so as a check that passed, and its real end was thrown away
  (the Muse Code driver had marked the call finished; between turns nothing
  listened). Calls an agent made together were reported in the order their
  results arrived, so "tests, then edit" could be recorded as "edit, then
  tests". A run that began with one of the application's own messages was
  read as the user's prompt, words and all. The review made for an agent
  had a cancellation token of its own, so stopping the run did not stop it
  and its follow-up could start a new run. A pause that began at the end of
  an agent's turn was told to nobody.
- **A turn's end, which is the part to keep.** `Core::settle` in
  `src/advisor_runtime.rs` is where a turn that ended on its own is
  settled: a model with tools is sent the nudge, a coding agent has the
  consultation made for it by `consult_for_agent` (`review_for_agent`,
  renamed). A final review the evidence cannot carry
  (`Tracker::stale_verification`: the newest check is from before the last
  change, or one was started and is still running) still sends nothing and
  counts nothing. What is new is `Tracker::evidence_not_ready` in
  `src/advisor_policy.rs`: it counts the refusal, keeps the evidence stamp
  and re-arms the end-of-turn flags, and `Refused::send_back` carries the
  problem to whoever asked. An agent is then queued a message
  (`Advisor gate: this work was about to be reviewed …`); a model reads the
  refusal as its tool result and is nudged again. Two bounds, and both are
  needed: `MAX_EVIDENCE_RETRIES` (3) for a primary that keeps editing after
  its checks, and the stamp (`end_of_turn_need` asks nothing while
  `evidence_stamp` is what it was at the refusal) for one that ignores the
  message. A review made, or anything the user says, clears both. Do not
  let a refusal on the evidence reach the advisor or count against a
  limit, and do not make it an advisor failure: nothing failed.
- **What the user is told is `Tracker::end_run`.** It says why a review was
  not made and how often the primary was sent back, and it is worded for
  what the primary is: `Tracker::set_driven` (set at `AgentStart` from
  `primary_is_driven_agent`) picks the notices that are true of an agent,
  which never "finished without" a review it cannot ask for. A task that
  owes a review asked for on its behalf, or refused on the evidence,
  `continues`: the next message goes on with it. A model that was to ask
  and never tried is reported and gets a new task, as before. A pause that
  began where no tool call could be refused is said here once per reason
  (`pause_said`), for an agent only: a model is told to tell the user in
  the gate's result. Add a notice here, not at the call site, so that it
  is said once and when the run ends.
- **The application's own messages are not the user's.** In `on_event`, a
  run whose first message is a gate message (`advisor::gate_message`)
  calls `resume_run`, not `begin_run`: it continues the task and is never
  read by `asks_for_advisor`. A message queued for the primary on the
  advisor's behalf must begin with `Advisor gate:` (`advisor::GATE_PREFIX`),
  or it is taken for the user speaking.
- **Stopping.** The consultation made for an agent takes the run's own
  token (`WeakFollowUpQueue::run_cancellation`, `src/agent.rs`). A
  cancelled one returns `Settled::Held` with nothing recorded, paused or
  queued. Any slow work added at a turn's end must take that token.
- **What counts as a change to the code** (`Written`, `written_kind`,
  `looks_generated`, `BOOKKEEPING_DIRS`, `GENERATED_DIRS`; for shell
  commands `scratch_target` in `mutates`). A temporary file outside the
  workspace, a tool's bookkeeping at the top of the workspace and build
  output that git ignores neither make a check stale nor count toward a
  review, at the gate (`before_tool`) as in the record. Git is asked
  (`generated_path`, `git check-ignore`) only about a `write` or `edit`
  whose path already reads as build output, and both conditions are
  required. `read_workspace` leaves bookkeeping out of the fingerprint.
  The rule to keep: whatever is not told apart from code is code, and a
  path's risk (`edit_risk`) is judged whatever its kind. `git commit`
  still counts as a change, on purpose (a hook may rewrite files, and the
  fingerprint moves with `HEAD`); do not "fix" that without thinking about
  both. The module comment's list of what the patterns cannot see is still
  the list.
- **A command left running** (`src/agents.rs`). A driver says a call goes
  on (`ToolEnd::background`) and, where the agent reports it, how it ended
  (`Event::BackgroundFinished`; `Session::background` returns the
  `BackgroundEnds` that hold ends reported with no turn open, and `None`
  for an agent that reports none). Only `src/agents_muse.rs` does both
  (`Left`: the call's own item reaching a terminal status, or a
  `backgroundTerminalCompletion` item naming the call id, each followed
  once). `Bridge::watch` is the wait: a turn of its own with nothing of the
  agent's under it (`WatchControl`), stopped by an interrupt, released by
  the user speaking, given up after `BACKGROUND_WAIT` (30 minutes;
  `set_background_wait` for tests). An end is recorded by `background_end`
  as a call of its own with `background_of` (and `background_confirmed:
  false` when given up), which `agents::background_of` reads back into
  `Background::{Started, Ended}` for the advisor
  (`observe_background_start`, `observe_background_end`). A check counts
  from its start epoch, so a file changed while it ran makes it stale. For
  the other ten agents the agent's own argument is read
  (`run_in_background`), the call is `Started`, nothing waits, and
  `Pending::asked` lets the agent be told once to wait before the check
  stops standing in a review's way. `rest_idle` skips a session with
  something left running.
- **`Bridge::run` ends in one loop, and that is deliberate.** A finished
  turn of the work can lead to another in three ways: the wait is over
  with something to tell the agent (`Turn::resumes`, taken into
  `live.resumes_with`), the user said something while a wait was on, or a
  command is still running (`watch`). Each begins another turn and is
  looked at again when that one is over. They were separate steps at
  first, and a wait that ended a few milliseconds after its last result
  was handed on, with the next request already asking, left the agent
  untold and the run went on as if nothing had been running. It was seen
  once in a full parallel test run;
  `a_wait_that_ends_while_the_next_request_is_asking_still_tells_the_agent`
  pins it (`watch_lag` makes the wait slow to end) and fails without the
  loop. The separator before such a turn is written only if the request
  has already said something (the `Marked` sink). When adding a fourth
  way, add it to the loop.
- **An agent told to stop is given its time.** At the top of `Bridge::run`
  a turn that was interrupted and has not finished is waited for, up to
  `interrupt_grace`, before the session is closed over it: a turn ending
  at the moment the next message arrives has not refused to stop. The
  race is older than this release;
  `cancelling_interrupts_the_agent_and_the_session_goes_on` failed under
  heavy load because of it.
- **An agent's calls, in the agent's order.** The external family the
  bridge registers is `ToolExecutionMode::Sequential`, and the agent loop
  looks a call's family up before a session tool of the same name
  (`src/agent.rs`). What is "executed" is the wait for a result that
  already exists or is on its way, so nothing is slower for it, and every
  listener reads the record as it happened. Keep it sequential: the
  advisor's freshness depends on the order.
- **Ralph** (`src/ralph_runtime.rs`, `turn_end_step`). Two things are
  decided when a turn ends with a loop active, neither on the primary's
  word alone. *Whether the loop is complete:* the marker closes it only
  when the `Checkpoint` (the advisor's `loop_checkpoint`, which is
  `clear_loop`) answers `Clearance::Go`; otherwise the claim is kept in
  `Progress::claimed` for that iteration and the loop is closed when what
  was owed is settled. That is for every primary. *Whether the next
  iteration starts:* for a coding agent only (`queue.model()` is an
  `agent-session` model), since a model calls `ralph_done`. `clear_loop`
  reviews the turn's work first (`settle`), then asks the tracker what the
  gate of `ralph_done` would (`before_tool`), making that consultation for
  the agent too; `next_iteration` advances the loop and queues
  `ralph::build_prompt_for(.., true)`, the prompt worded for a primary
  with no such tool (`/ralph start` and `/ralph resume` in `main.rs` use
  it when the model is an agent). `BLOCKED_MARKER` pauses the loop, and so
  do `IDLE_TURNS_BEFORE_PAUSE` (2) turns in which nothing ran. The advisor
  leaves that turn's end to the loop (`loop_is_active` in `on_turn_end`),
  so nothing is asked twice. A loop left to run is one task, so
  `maxPerTask` (8) stops a long loop under Strict: the tracker pauses, the
  user is told by `end_run` and by the loop ("is held at iteration N").
  That is the limit working, not a fault; the answer for a user is to
  raise it.
- **Tests.** `advisor_runtime.rs`: the defect reproduced and fixed for an
  agent and for a model with tools, the bound, a primary that does not
  rerun its checks, cancellation, the application's own message, Ralph on
  an agent (going on, closing only after the review, pausing when idle,
  stopping at the limit), a command left running with no end reported, and
  two tests through the real bridge, agent loop, advisor and loop:
  `background_tests_stale_evidence_a_rerun_a_review_and_the_loop_moves_on`
  and `the_user_can_stop_the_sequence_at_every_stage`. `advisor_policy.rs`:
  the bound, the notices, what is not a change, checks left running.
  `agents.rs`: the wait (handed on, stopped, given up, an agent that
  reports no ends, a wait ending while the next request asks).
  `agents_muse.rs`: a backgrounded call followed to its end. `agent.rs`: an
  external family's calls in order. `tests/driven_agents.rs`:
  `a_loop_under_strict_goes_from_background_tests_to_its_next_iteration_unattended`
  through the binary, with the `muse` stand-in (its new words "guest
  tests", and `FAKE_MUSE_BACKGROUND`) and the `claude` stand-in, and
  `every_agent_is_sent_back_for_fresh_evidence_reviewed_and_its_loop_moved_on`,
  which runs the review refused on stale evidence, the agent sent back, the
  review made and the loop moved on and closed through each of the eleven
  stand-ins in turn (every stand-in has the words "guest tests" for it).
  What a turn's end does is decided above the bridges and so is the same
  for every agent; that test is what shows it, and it needed no change to
  any driver. Only the wait for a command left running is one driver's
  (Muse Code's). Eight of
  the new tests were written first and failed on 2.0.0. After the two
  bridge fixes above, six test suites were run at once, thirty times, with
  no failure.
- **Handbook.** The Ralph, Advisor and agents units and the troubleshooting
  chapter were brought to 2.1.0 for what this release changes; the rest of
  those units is as old as their text says.
- **Not done, and nothing here shows otherwise:** no real agent was run.
  How the real Muse Code reports the end of a background command is taken
  from the type declarations in Meta's published SDK (`background`,
  `backgroundTerminalCompletion`), not observed. Only Muse Code's
  background ends are followed; the other ten agents' are not reported in
  a form the drivers read. A turn Muse Code starts by itself when a
  background command ends (a "wake turn") is not handled: its items arrive
  with no turn of GoshCoder's open and are dropped, and only the command's
  end is read. A command given up on after the 30-minute wait whose end is
  reported later stays recorded as unconfirmed ("the end of a call nobody
  remembers leaving is nobody's"). A command put in the background with
  `&` is read from the command line (`Shell::detached` in
  `src/advisor_policy.rs`) and recorded as unconfirmed, never as a pass,
  for any primary; it is not waited for, and a process left behind in any
  other way (a script that forks) is not recognised. The bridge's timing under
  load was tried only as far as the Tests entry says (six suites at once,
  thirty times), which is how the two races above were met. Not every stale
  or risky situation is detected, and this release does not claim
  otherwise.

### 2.0.0, 2026-12: API keys and the coding agents you already have, and no sign-in to anyone's plan

Documented in the reference at its head (the two ways to reach a model),
under **Use** (**`auth login`**, **Nothing renews a stored login**, and
**Sign-ins removed in 1.3.0 and 2.0.0** with the migration table and the
exact messages), **Provider coverage**, **Model advisor** (**Choosing the
advisor, and who pays for it**), **Security notes** (**How requests identify
themselves**) and **Deviations from pi** (**Sign-ins**). Counts are 53
providers (42 reached with an API key, a gateway or cloud credentials, and
11 coding agents) and 1,657 models.

- **The last four sign-ins that presented a vendor's own client are
  removed, as the first three were in 1.3.0.** That settles the point 1.3.0
  left for the owner. `openai-codex` whole (the ChatGPT sign-in with the
  Codex CLI's client id, its request builder, the `openai-codex-responses`
  protocol, which nothing else spoke, its 8 bundled models, and the ChatGPT
  route of web search); `github-copilot` whole (`src/copilot.rs`, GitHub's
  device login, the Copilot token exchange, the VS Code Copilot Chat
  headers, the per-account model list, its 29 bundled models); the sign-in
  of `xai` (the Grok CLI's client id and scope); the sign-in of
  `kimi-coding` (the Kimi CLI's client id). `xai` and `kimi-coding` take an
  API key, and requests with one are what they were. The plans are used by
  running the vendor's program: `codex-cli`, `copilot-cli`, `grok-build`,
  `kimi-cli`. Do not port any of the four back.
- **The position, which is the part to keep.** GoshCoder reaches a model
  with an API key (or a gateway, or ambient cloud credentials), or by
  running a coding agent the user has installed and signed in to, and in no
  other way. It signs in to nobody's subscription. Do not add a login that
  uses a client id, a scope, headers or an endpoint a vendor made for a
  program of its own. The one sign-in left, OpenRouter's (`src/oauth.rs`),
  is that provider's flow for third-party applications: it registers no
  client, sends no client id and mints an API key (metered API usage),
  which is why it stays. `oauth::login_flow` is the one test for "GoshCoder
  can sign in to this"; `auth login`, `/login`, the picker's sign-in row
  (`sign_in_description`) and the setup hint in `goshcoder providers` all
  ask it.
- **With nothing left to renew, renewal went too:** token refresh,
  device-code polling and its events (the "enter this code" notice, the
  numbered choice of a login method), and the refresh-failure cache.
  `oauth::stored_login_key` says what a login in `auth.json` is worth:
  OpenRouter's key as it stands, and a login another tool stored for
  `radius` (pi signs in to it; GoshCoder only knows the name) until its
  expiry. Past that the provider fails with
  `CatalogError::StoredLoginExpired`, which never falls back to a key in
  the environment. Nothing in GoshCoder writes a renewed token.
- **Two tables in `src/catalog.rs` know what went; nothing else should.**
  `RETIRED_LOGINS` is for a provider that stays and no longer signs in:
  four rows now (`anthropic`, `meta`, `xai`, `kimi-coding`). The release is
  a field of each row (`since`), so `RETIRED_LOGINS_SINCE` is gone, and
  `key_billed_per_use` is false for `kimi-coding`, whose key draws on the
  same membership as the sign-in did: its messages must not say "billed
  per use" (`retired_key_billed_per_use` carries that to
  `provider_cli::after_logout_note`). The rule is 1.3.0's, unchanged: the
  stored login is never sent, still owns its provider, does not fall
  through to a key, is never deleted for the user, and `auth set` over it
  is refused until `auth logout`. `REMOVED_PROVIDERS` is for a provider
  that no longer exists: `meta-muse` (1.2.0), `grok-cli` (1.3.0),
  `openai-codex` and `github-copilot` (2.0.0), each with what it signed in
  to and the agent that uses the plan now. `catalog::removed_provider(id)`
  is the one sentence, and everything that meets such a name says it:
  `CatalogError::UnknownModel { removed }`,
  `provider_cli::unknown_provider_message`, the `auth list` row and the
  note after `auth logout`, a resumed session (`session.rs`), the advisor
  (`advisor.rs`), and `runtime::passed_over_default_model`, which is
  `retired_default_model` renamed now that it covers both tables. To
  retire another login or remove another provider, add a row; do not test
  for a provider id anywhere else.
- **Nothing moves a user from a plan to a key without saying so.** A
  default model, `GOSHCODER_MODEL` or resumed session behind a retired
  login or on a removed provider is announced. `goshcoder run` without `-m`
  is refused outright (`default_chat_model_reference`), because nobody is
  there to read a notice. An interactive session starts on another model or
  on none, and the startup notice ends with which (`runtime::started_instead`):
  "This session starts on `<provider/model>` instead, which uses: `<how it
  is paid for>`", in the advisor's billing words, or "This session starts
  with no model selected." Keep both halves when touching startup.
- **pi's catalog still has the two providers.** `data/catalog.json` is as
  generated and still lists them; `merge_catalog_documents` drops every
  provider in `REMOVED_PROVIDERS` when the catalog is loaded, so a
  regeneration cannot bring one back, and an extra, an override or a
  retirement that names one fails loading
  (`scripts/pi-catalog-to-goshcoder.mjs` says so in its header).
  `data/catalog_retired.json` lost its six entries for them, which leaves
  47. `agent_api_provider`: `codex-cli` takes a listed model's context and
  output sizes from the `openai` entries now, which carry the API's sizes;
  `copilot-cli` has no API provider to take any from.
- **Web search** (`src/webaccess.rs`, `runtime::native_web_search_tool`):
  the ChatGPT route is gone. OpenAI search takes the `openai` provider's API
  key and goes to `api.openai.com` only, and the automatic order is Exa,
  then OpenAI, then Kagi when a key is set.
- **Deferred tool loading went with the Codex request builder**, the only
  one that used it. The compat keys `supportsAdditionalTools` and
  `supportsToolSearch` are still on some catalog models and are in the
  list of keys deliberately unread
  (`every_catalog_compat_key_is_consumed_or_explained` in `providers.rs`).
- **Smaller things.** Notices set only addresses apart, since there are no
  device codes (`ui.rs`). The advisor labels OpenRouter's stored login
  `stored login that issues an API key (metered API usage)` and a login
  another tool stored `login stored in auth.json (the plan of the account
  it signed in to)`; old `advisor.json` files that name a removed provider
  or pin `"auth": "oauth-login"` for `xai` or `kimi-coding` still load and
  are refused in plain words, with nothing sent. `install.sh` and
  `install.ps1` print `goshcoder auth set anthropic` as the first next step
  (`auth login anthropic` had errored since 1.3.0).
  `GOSHCODER_XAI_OAUTH_CLIENT_ID`, `KIMI_CODE_OAUTH_HOST` and
  `KIMI_OAUTH_HOST` are read by nothing. On an Aperture route only
  `anthropic-messages` registers the gateway root.
- **Tests** are with the code they test: the retired logins and removed
  providers in `catalog.rs` under "Sign-ins GoshCoder no longer performs",
  the default model passed over and the refusal of `run` in `runtime.rs`,
  old advisor settings in `advisor.rs`, the picker's one sign-in in
  `main.rs`. None of them uses a real account.
- **Docs to redo when someone can:** `docs/screenshots/first-launch.png`
  and the handbook's `first-launch-login-picker.png` now show six rows that
  are gone (the three of 1.3.0, and `openai-codex`, the `xai` account and
  `github-copilot`); the captions say so. The handbook's other login
  screenshots carry the old welcome notice ("the OAuth or API-key flow").
- **Not done, and nothing here shows otherwise:** no real agent has been
  run, none of the eleven, and no real account was used. That weighs more
  than it did: a ChatGPT, Copilot, Grok or Kimi Code plan now has no route
  here but its agent, and each of those four is tested only against a
  stand-in written from its vendor's documentation. OpenRouter's sign-in is
  tested against a scripted transport, not against OpenRouter.

### 1.3.0, 2026-12: eleven agents, three logins fewer, and a frame that costs what changed

Documented in the reference under **Use** (**Logins removed in 1.3.0**),
**Coding agents GoshCoder runs for you** (every table there has eleven rows
now, and **The vendors' terms** has one entry per vendor with its quotes and
URLs), and **Security notes** (**How requests identify themselves**). Counts
were 55 providers and 1,694 models (53 and 1,657 since 2.0.0; the reference's
**Logins removed in 1.3.0** is now **Sign-ins removed in 1.3.0 and 2.0.0**).

- **Three logins removed, because they signed in as the vendor's own
  client.** `grok-cli` whole (the pi-grok-cli port: `src/grok_cli.rs`,
  `grok_accounts.rs`, `grok_imagine.rs`, its login and request hooks, its
  accounts and usage, Grok Imagine and the `image_gen` tool, the
  `/grok-cli-*` commands and `goshcoder grok-cli`, its ten bundled models,
  its NOTICE credit); the `anthropic` Claude Pro/Max login and the Claude
  Code request shape its tokens needed; the `meta` device login that minted
  a key at the Muse Code key endpoint. `anthropic` and `meta` take an API
  key, and requests with one are what they were. The plans are used by
  running the vendor's program: `claude-code`, `muse-code`, and the new
  `grok-build`. Do not port any of the three back.
- **The retired-login rule, which is the part to keep.** Nothing moves a
  user from a subscription to per-use billing by itself. A credential such
  a sign-in left behind (a stored login, a subscription token in
  `ANTHROPIC_OAUTH_TOKEN`, an `sk-ant-oat` value given as a key) is never
  sent, **still owns its provider**, and resolution stops at it: it does not
  fall through to an API key further down the order. It lives in
  `src/catalog.rs`: the `RETIRED_LOGINS` table of `RetiredLogin`s (add a row
  there if another login is ever retired; `RETIRED_LOGINS_SINCE` is the
  version its messages name), `Catalog::retired_holder`, which walks
  `resolve_auth`'s order without the network, `Catalog::retired_login` and
  `retired_environment_login` for the wording, and
  `CatalogError::RetiredLogin`. Whatever shows a provider as not configured
  must ask `retired_login` first, or the user sees "set ANTHROPIC_API_KEY"
  while one is set: `provider_cli` (`providers`, `auth list`, `auth set`,
  which refuses over such a login through `stored_login_to_remove_first`
  until `auth logout`, and `after_logout_note`), the `/login` picker and key
  prompt in `main.rs`, `runtime::retired_default_model` and the session
  start notices, and the advisor's checks in `advisor.rs`. Messages name
  files and variables, never values. Stored credentials are never deleted
  for the user: `auth.json` is shared with pi. `grok-cli` is not in the
  table because the provider no longer exists: its entry in `auth.json`
  reads as "a provider this version does not have", and
  `GROK_CLI_OAUTH_TOKEN` signs nothing in, `xai` included. The tests are in
  `catalog.rs` under "Sign-ins GoshCoder no longer performs". (Changed in
  2.0.0, see above: the table has four rows, the version is each row's
  `since` and `RETIRED_LOGINS_SINCE` is gone, `retired_default_model` is
  `passed_over_default_model`, and removed providers have a table of their
  own, `REMOVED_PROVIDERS`.)
- **Five more agents over the Agent Client Protocol:** `kimi-cli` (`kimi
  acp`), `mistral-vibe` (`vibe-acp`), `opencode-cli` (`opencode acp`),
  `grok-build` (`grok agent stdio`), `devin-cli` (`devin acp`). What the
  driver learned for them, all in `Profile` in `src/agents_acp.rs`:
  - `Full::Mode(names)`: full permissions as a mode of the session, found
    by id or by name among what the session lists (Kimi's `auto`, Vibe's
    `auto-approve`, Devin's Bypass Permissions). A session that does not
    offer the mode is refused the work in `AcpSession::apply`; nothing
    lesser is put in its place and no prompt is sent. Kimi's `yolo` is not
    its allow-everything mode, whatever the name says. Devin's
    `--permission-mode dangerous` flag is not passed, because whether `devin
    acp` honours it is not documented.
  - A run's arguments are given **whole** (`arguments`, `Full::Launch`,
    `reading`), not as a flag appended, since Grok Build's switch sits
    between the words of its command: `grok agent --always-approve stdio`.
  - `reading_modes` are each agent's own modes for looking without
    touching, in order of preference. `reads_by_asking` marks an agent whose
    reading mode is one that asks before every tool (Mistral Vibe's `ask`:
    it has no planning mode): `Shared::allow_reads` then answers yes, once,
    to a request whose kind is `read`, `search` or `think`, and leaves every
    other to be declined. `asks_before_changing` marks an agent that, left
    as it starts, asks before it writes or runs a command (Kimi, Grok Build,
    Devin): it is held to reading by having every request declined, whatever
    mode it is in, and `Session::holds_to_reading` says so.
  - OpenCode is `Full::Answered` with nothing to switch: it allows
    everything unless the user's own OpenCode permissions say otherwise. Its
    `plan` mode stops edits and leaves the shell to those permissions, so it
    **cannot be held to reading**, like Antigravity and Kiro. One thing to
    know: because it lists a `plan` mode, `holds_to_reading` is true for it
    and the one-time "has no read-only mode" notice is not shown. The
    reference says both; if the notice should appear for OpenCode, that is a
    change to `holds_to_reading` (a profile flag for "its reading mode does
    not hold the shell").
  - The bridge builds its drivers from `agents_acp::PROFILES`
    (`agents::bridge`), and `agents::protocol_agent` answers `program`,
    `sign_in_command`'s default and the binary override from the same table.
- **Adding a protocol agent now:** a `Profile` in `agents_acp.rs` (with its
  provider id, prefix, binary variable and, if a variable changes who pays,
  a `*_BILLING_ENVIRONMENT` constant), added to `PROFILES`; its prefix in
  `agents::PREFIXES`; its sign-in command in `agents::sign_in_command`; a
  provider definition in `catalog.rs` (`AuthKind::Agent`, `env_keys` the
  billing variables) and a row in `agent_api_provider`; a `default` entry in
  `data/catalog_extra.json`; a label in `advisor::billing` for each billing
  variable and a row in `agent_row` in `main.rs`; the lists of agents in the
  help text and the `/permissions` messages in `main.rs`; a flavour in
  `FLAVOURS` in `tests/agents/programs/acp_standin.py` plus a launcher file
  named after the program; and rows in `AGENTS` and `LOGGED` in
  `tests/driven_agents.rs`, which then runs every test for it. Then the
  reference's tables, the vendor's terms with quotes, and
  `data/catalog_sources.md`.
- **Rules that came with them.** Never call `authenticate` (Devin and
  Cursor's old flow invite it; the answer is no). Offer no client file
  system or terminal in `initialize` (Kimi routes file work to a client
  that offers them). Say `goshcoder` in `clientInfo` and nothing else (Kimi:
  "Don't spoof or alter client identity information"; Mistral's `vibe-acp`
  forwards the name). Quote a vendor only from a page that was read.
- **Looked at and not added, so that nobody adds them without reading
  why:** ZCode (a desktop application with no interface another program can
  drive; a Z.ai GLM Coding Plan is used by running Claude Code or OpenCode
  configured for it) and Cursor's command-line agent (its documentation
  redirects to Grok Build, which combines the two; its old protocol flow
  asks the client to call `authenticate`).
- **Open points, all in the reference, none settled by a test:** xAI's
  legal pages could not be read (403); Devin's changelog has a line about
  requiring host-provided credentials, which may mean a session does not
  open on the stored sign-in; Mistral counts use through other programs as
  API usage; Kimi's subscription is "for interactive use only"; Grok Build
  lists no modes over the protocol and takes no pictures, and its usage
  arrives in the prompt result's `_meta.usage`, which the driver does not
  read (only `usage_update`). **For the owner:** four logins that remain
  still sign in with a vendor client's OAuth application (`github-copilot`
  with VS Code Copilot Chat's and its headers, `openai-codex` with the Codex
  CLI's, `xai` with the client id `grok-cli` used and its `grok-cli:access`
  scope, `kimi-coding` with the Kimi CLI's). They are as they were. Each of
  those vendors has an agent GoshCoder runs, and whether these logins go the
  way of the three above is the owner's decision, not yet made. (Made in
  2.0.0: all four were removed.)
- **A frame costs what changed** (`src/agent.rs`, `main.rs`, `state.rs`,
  `ui.rs`). Every redraw used to copy the whole conversation out of the
  agent, rebuild what is drawn, count its tokens, sum its cost, walk the
  session tree for the title, summarise tool calls for the sidebar and
  compare every message with the row cache: 9 ms of CPU a frame on a 3.5 MB
  session, on each key press and up to sixty times a second while a reply
  streamed. The design now:
  - `agent::Snapshot` is the agent's state as the interface last saw it;
    `Agent::refresh` brings it up to date in place, copying only the
    messages added since. The agent's state carries a `generation` that is
    bumped whenever the list is replaced, cut or cleared rather than added
    to, and a different generation means copy everything. Anything new that
    changes the list other than by appending must bump it.
    `Snapshot::messages_key` (generation and length) names the finished
    messages, so whatever is worked out from them alone is keyed on it.
  - `TranscriptMemo` in `main.rs` keeps, with the key each was built from:
    the finished transcript (a reply still arriving is added on top at
    `arriving_at`), the tokens and cost behind the context gauge, the
    session's title, and the sidebar's activity summary.
  - The interface's copy keeps its start and replaces only its end:
    `App::replace_messages_from(kept, rest)`. `App::drawn_prefix` is how
    many leading messages are exactly the ones drawn last time. **Change
    `App::messages` only through `replace_messages` and
    `replace_messages_from`**, which keep that true; a direct write draws
    stale rows.
  - `ui::TranscriptCache::sync` takes the caller's word for that prefix and
    does not compare it (the comparison alone was most of a frame), and
    `visible` hands out the rows on screen without gathering them all.
  - Streaming redraws at about 30 frames a second, 20 on Windows
    (`STREAM_FRAME`); the spinner stays at 10.

  Measured on that session: a key press 8.9 ms of CPU to 0.7 ms, a long
  reply streaming 4.6 s of CPU to 1.2 s. The scripts that measured it were
  one-off and are not in the repository. The idea, for the next change on
  this path: make a long synthetic session (megabytes, many tool calls),
  open it in the real interface, and read the process's CPU time around a
  burst of key presses and around one long streamed reply. A unit benchmark
  of one function would not have found this: the cost was spread over every
  step of a frame.
- **An agent's program nothing is using is stopped** (`src/agents.rs`). It
  used to run from its first turn until GoshCoder was left.
  `Bridge::rest_idle(limit)` puts to rest every session unused for `limit`
  (`agents::IDLE_LIMIT`, ten minutes) that has no turn in hand: `Live::rest`
  closes the agent's session and keeps what is known of it, and the next
  message continues the agent's own session with only what is new, when it
  is the work session, the same conversation and the same permission level.
  Then each driver's `Driver::rest` stops the programs no session is using
  (the protocol driver's three runs, Codex's server, Muse Code's host;
  Claude Code has a run per session, which closing ends).
  `agents::Openings` holds a rest off while a session is being opened on a
  program: take `openings.begin()` **before** taking the program in a
  driver's `open`, or a rest can stop it under a session that has not
  registered yet. The fullscreen interface looks once a minute
  (`AGENT_REST_CHECK`), on a thread of its own because closing can wait on
  the agent; `Bridge::run` looks too, for callers with no clock.
  `agents::installed` keeps its answer for thirty seconds (it was asked
  every three, across every directory on `PATH`), and on Windows a name
  with no extension is no longer tried.
- **The report behind the last two.** The user reported that GoshCoder made
  Windows Terminal lag in its other tabs. Nothing here runs Windows, and
  the cause was not reproduced. The frame cost, the lower frame rate on
  Windows, stopping idle agents and the cached lookup are what was done
  about it; whether they cure it is not known.
- **Tests added:** `tests/driven_agents.rs` runs every test for all eleven
  stand-ins and adds a full-permission mode the session does not offer
  (`FAKE_VIBE_NO_AUTO`) and a consultation held to reading by asking;
  `agents.rs` has a session put to rest and taken up again.
- **MCP servers** (`src/mcp*.rs`; reference: **MCP servers**). The user's
  `mcp.json` in the agent directory and, in a trusted project only, the
  workspace's `.mcp.json`. `mcp_config.rs` reads and edits the files
  (`${VAR}`, `goshcoder mcp`), `mcp_client.rs` is the client over a
  program's streams (on `agents_rpc::Connection`), `mcp_http.rs` over
  streamable HTTP, `mcp_manager.rs` holds one session's servers, and
  `mcp.rs` turns a server's tools into session tools named
  `mcp__<server>__<tool>`. **Rules to keep:** a project's file is not
  opened in an untrusted project (a server is a program a repository chose
  to run); with no server there is no thread and no process; a session on a
  coding agent starts none of its own (the agent runs its copies, and two
  of one server can fight over a port); the Planner's planning phase
  neither offers nor runs an MCP tool; values of `env` and `headers` are
  never shown, logged or sent anywhere but to the server or the agent that
  starts it. Tools only: resources, prompts, sampling, elicitation, sign-in
  flows and the older SSE transport are not there.
- **Servers for the agents.** `Spec::mcp_servers`, given by the bridge only
  for `Role::Coding` at `Ask` or `Full` (`Driver::takes_mcp_servers`,
  `Session::set_permissions_with`). The protocol driver sends them with
  `session/new`, `session/load` and `session/resume`; Claude Code gets them
  in its `--mcp-config` file. Muse Code and Codex were wired right after
  1.3.0: Muse Code as its documentation says (`initialize` with
  `requestedCapabilities: ["sessionMcp"]`, always asked for, and begun
  again without it if the host refuses; then `config.mcpServers` on
  `session/start` and `session/resume`, each server `"mode": "optional"`;
  `agents_muse::session_servers`), Codex through `config` on `thread/start`
  and `thread/resume`, which is in its published schema with `mcp_servers`
  inside it shown only by its own tests (`agents_codex::thread_servers`).
  **A Codex thread and a Muse Code session keep the servers they began
  with**, so a change of servers (planning begins or ends) is answered
  `Ok(false)` from `set_permissions_with` and the bridge begins another
  session: a plan is never made in one that has servers. Keep it so unless
  either vendor documents a way to take servers from a session.
- **The advisor, for an agent.** An agent cannot call GoshCoder's tools, so
  the helper (`goshcoder agent-relay`, `agents_relay.rs`) has a second
  tool, `consult_advisor`, answered by `AdvisorRuntime::agent_advisor`,
  which is the consult tool's own code path and so under its limits.
  `PreparedSession::sync_advisor` says who answers
  (`agents_relay::set_advisor`) and tells the bridge (`Bridge::set_advises`)
  each time the advisor goes on or off. The bridge adds the helper to the
  servers an agent is given (name `goshcoder`, which is why users cannot
  take that name) and puts `agents::ADVISOR_NOTE` in the first message that
  goes with it. Claude Code has the helper already: its one helper is told
  to offer both tools (`GOSHCODER_RELAY_TOOLS`) and the tool is allowed
  without asking. Since the helper goes as a server, every agent that
  takes servers has it, which is all eleven. The end-of-turn review
  (`review_for_agent`) is unchanged. (Changed in 2.1.0: it is
  `consult_for_agent`, and a review refused on the evidence sends the agent
  back instead of ending the run; see **2.1.0**.) `tests/driven_agents.rs`
  runs the
  whole round trip for each agent, with another stand-in as the advisor.
- **Docs to redo when someone can:** `docs/screenshots/first-launch.png` and
  the handbook's `first-launch-login-picker.png` still show the three
  removed login rows (the captions say so); the handbook no longer shows
  `login-method-choice.png` and `login-oauth-waiting.png`, which were
  Anthropic's login. The 0.9.0 notes below say how screenshots are made.
  (Still to do after 2.0.0, which took three more of the rows they show.)
- **Not done, and nothing here shows otherwise:** no real agent has been
  run, none of the eleven, and no real account was used. The five new
  profiles are written from the vendors' documentation as it read on
  2026-12-09 (Kimi Code 2.9.1, Mistral Vibe 3.2.2, OpenCode 2.5.0).

### 1.2.0, 2026-12: six agents, full permissions, pictures, and no `meta-muse`

(What this section says of Antigravity, Copilot CLI and Kiro holds for the
five agents 1.3.0 added too, unless **1.3.0** above says otherwise.)

All of it is about the coding agents GoshCoder runs, except pictures, which
are for every model. Documented in the reference under **Coding agents
GoshCoder runs for you** (**Full permissions**, **Planning**, **Context and
compaction**, **Pictures**, **The vendors' terms**).

- **Two more agents: GitHub Copilot CLI (`copilot-cli`) and Kiro
  (`kiro-cli`)**, both over the Agent Client Protocol, which each vendor
  documents for third-party clients (the reference quotes them). There is no
  product named "Kiro Code"; the user meant Kiro's CLI. `agents_acp.rs` is
  now one driver with a `Profile` per agent (`ANTIGRAVITY`, `COPILOT`,
  `KIRO`): program, arguments, how it is given full permissions
  (`Full::Launch` flags for a run of its own, `Full::Preset` sent with the
  session, `Full::Answered` here), the arguments of a read-only run
  (`reading`), whether it takes a compact command, whether it can be
  steered. `Runs` keeps up to three runs of a program (`Serving::Asking`,
  `Approving`, `Reading`) and `Runs::serves` decides which serves a session;
  never serve a consultation or a plan from the approving run. A new agent
  that speaks the protocol is a `Profile`, a provider definition in
  `catalog.rs`, an entry in `data/catalog_extra.json`, a launcher over
  `tests/agents/programs/acp_standin.py`, and a row in `AGENTS` in
  `tests/driven_agents.rs`. **Rules that came with them:** never call
  `authenticate`, never offer to supply a credential (Kiro's
  `--auth-method=client` is exactly that; do not use it), and say which
  variables change who pays (`COPILOT_BILLING_ENVIRONMENT`).
- **Antigravity and Kiro cannot be held to reading.** Neither has a
  read-only mode over the protocol and both write in the workspace without
  asking by default. `Session::holds_to_reading` says so, the bridge warns
  once when such an agent plans, and the reference's read-only table has an
  "Enforced by" column. Copilot CLI is held by a third run started with
  `--deny-tool=shell --deny-tool=write`. If either vendor documents a
  read-only switch, use it and flip `holds_to_reading`.
- **The yolo setting.** `/permissions` is a picker (`ask`, `full`,
  `full always`, `ask always`). The two `always` choices save
  `{"permissions":"full"}` or remove it in `extensions/agent-settings.json`
  in the agent directory (`agents::saved_permissions`, `save_permissions`,
  mode 0600); `prepare_session_with_advisor` applies it when no flag was
  given, with a startup notice. The user asked for this setting, which is
  why the rule below now allows it. It brings no tools.
- **Pictures** (`src/attachments.rs`). GoshCoder had no way to attach one.
  `@path` in what the user typed (quoted, `~`, `file://`) is a picture when
  the file's first bytes say PNG, JPEG, GIF or WebP; 5 MiB each, ten a
  message; a paste that is only pictures' paths becomes mentions
  (`attachments::dropped`, which is what dragging a file onto a terminal
  produces). `pictures_for` in `main.rs` reads **what was typed, before a
  template or skill is expanded**, in all three modes: text GoshCoder did
  not get from the user must never attach a file. A model that takes no
  pictures stops the message. Drivers: `Session::send_with` and
  `takes_images`; each agent's own form is in its driver (`user_content`,
  `user_input`, the Muse `turn/start` parts, the protocol's `image` block
  when `promptCapabilities.image`). The bridge's digest of the conversation
  counts a picture by type, length and both ends, so text-only digests are
  what they were.
- **Away and back.** When another model answered between two of an agent's
  turns, the agent is told what was said (`agents::conversation_between`)
  instead of being left with a gap.
- **Fixes from the full pass:** a protocol agent's `available_commands_update`
  or `usage_update` that arrived before its session was registered was
  dropped (`Hub::early` now keeps the last 32 and replays them); `Settled`
  could be lost when an agent ended the turn the moment it was cancelled
  (`withdraw_requests` says it first); `goshcoder sessions --all` without a
  subcommand; a bare `/resume` opens the picker in the fullscreen
  interface; unknown commands suggest the nearest one.

- **What a session may do without asking** is `agents::Permissions`:
  `ReadOnly`, `Ask`, `Full`. A consultation is always `ReadOnly`. The work
  is `ReadOnly` while Planner is planning (the bridge sees
  `planner_submit_plan` among the request's tools) and otherwise the level
  the user chose, `Ask` unless they said `Full` (`-yolo`,
  `-agent-permissions full`, `/permissions full`, or the setting they saved
  with `/permissions full always`). **`Full` is only ever the user's own
  choice, made at their keyboard or saved in their own agent directory.** Do
  not add a project setting or an environment variable for it, do not read
  it from anywhere a repository can write, and do not let a consultation or
  a planning phase have it. Each driver maps the
  three levels to the agent's own modes (`Session::set_permissions` where a
  session can change, a new session where it cannot); a remembered session
  is resumed only at the level it was left at. **`Full` means the agent's
  own allow-everything mode** (the user was explicit: "not just no prompts
  but it's allow all and full tool access"): Claude Code
  `--permission-mode bypassPermissions` with no tool limits, Muse Code's
  `:unrestricted` profile, Codex `never` + `dangerFullAccess`,
  Antigravity `agy acp --dangerously-skip-permissions`, Copilot CLI
  `copilot --acp --allow-all`, and Kiro's `allow-all` policy preset. A
  launch flag is for a whole run of the agent, so `agents_acp::Runs` keeps
  separate runs and only `Role::Coding` at `Full` is ever served by the
  approving one; a session moves between them by `session/close` and
  `session/resume` (or `session/load`). Do not serve a consultation or a planning session from
  the approving run. A mode the agent refuses fails the turn; never fall
  back to a lesser one or set anything (`IS_SANDBOX` and the like) to get
  round a refusal. What an agent still asks in its mode (Claude Code: ask
  rules, critical-path removals) goes to the user as any ask does; the
  bridge has no blanket "yes". With an agent's model, `Full` brings tools
  (`runtime::starts_on_a_driven_agent`), since an agent without tools is
  only consulted; `-yolo -tools=false` is a usage error.
- **Planning with an agent.** The agent has no Planner tools. In
  `planner_runtime::submit_for_agent`, a planning turn that ends with a
  checklist is filed as `PLAN.md` (`plans/agent-plan.md` when the user has a
  `PLAN.md`), put through `plannotator::Manager::submit_plan` (the review
  the submit tool opens, with the outcome as a `Submission` rather than
  tool-worded text), and the result is queued as the agent's next message.
  Before the review, `Manager::agent_plan_check` runs: the advisor installs
  `AdvisorRuntime::plan_check_callback`, which asks the tracker the question
  the submit tool's gate asks and makes the planning consultation on the
  agent's behalf. The advisor's end-of-turn objection review is skipped
  while an agent plans, so a revised plan is reviewed once, as a plan.
- **Context.** GoshCoder's own compaction is off for an `agent-session`
  model (`compaction::maybe_auto_compact`, and the overflow recovery in
  `turns.rs`): compacting GoshCoder's record would change the digest the
  bridge keeps of the conversation and start a new agent session. `/compact`
  goes to `Bridge::compact`, which calls `Session::compact` (Claude Code,
  Muse Code, Codex, and Copilot CLI by its `/compact` command once listed;
  Antigravity and Kiro have none). Drivers report the agent's
  context size as `Event::Window`; the bridge keeps it per `provider/model`
  for the gauge (`Bridge::window`), in memory only.
- **Model names.** `Catalog::model` passes a name the catalog does not list
  through to an `AuthKind::Agent` provider as its `default` entry under that
  name (`agent_model_named`, guarded by `passable_model_name`). The
  bare-name search in `resolve_model` uses `listed_model`, or every agent
  would match every name.
- **`meta-muse` is gone**: `src/meta_muse.rs`, its provider definition and
  OAuth flow, the model cache, the login rows, the bundled models and the
  NOTICE credit. It signed in to a Muse Code subscription from GoshCoder
  with the launcher's client identity; Meta's subscriptions page says a
  subscription works only through Muse Code, and `muse-code` runs Muse Code.
  A `meta-muse` credential left in `auth.json` is ignored, and `auth logout`
  now removes a stored credential for a provider this version does not
  have. Counts are 51 providers and 1,699 models. **Still open, for the
  owner:** the `meta` provider's own login (ported with the other OAuth
  logins) signs in at auth.meta.com by device code and mints a Model API key
  at `api.meta.ai/muse-code/key`, with the same client id the removed flow
  used. It was left as it is because only the subscription login was asked
  to go; a pasted `META_API_KEY` needs none of it. (Settled in 1.3.0: that
  login was removed.)
- **A fix found on the way:** a Claude Code run that was replaced (a change
  of permissions restarts it) could end the turn of the run that replaced
  it. Each run now has a generation, and a reader thread ignores a run that
  is no longer current.
- **Tests added:** `tests/driven_agents.rs` now also runs full permissions
  (by flag and saved, and that a project cannot save them), a plan turned
  back, revised, approved and carried out, the model and thinking level
  asked for, and a picture named in the prompt, for all six stand-ins.
- **Not done, and nothing here shows otherwise:** no real agent has been
  run. Copilot CLI's protocol server is in public preview, and Kiro's FAQ
  speaks of "ACP compatible IDEs"; both are quoted in the reference with the
  open point stated.

### 1.1.0, 2026-12: coding agents GoshCoder runs

GoshCoder can run the user's own Muse Code, Antigravity, Codex or Claude
Code and show its work: `docs/reference.md`, **Coding agents GoshCoder runs
for you**. What a contributor needs beyond that:

- **The shape.** A model whose `api` is `agent-session` is not sent a
  request. `providers::run_driven_agent` hands the request to
  `agents::Bridge::run`, which starts (or continues) an agent turn and
  returns the reply so far, in order, up to the agent's next tool call. That
  call is recorded as a tool call of an *external family* (a name prefix:
  `muse_`, `agy_`, `codex_`, `claude_`) whose executor does not run anything:
  it waits for the agent's own result (`Bridge::await_call`). So one agent
  turn is several GoshCoder requests, the transcript and the session log look
  like any other, and nothing in the agent loop knows the difference.
  (Changed in 2.1.0: the family is sequential and the agent loop honours
  that, so an agent's calls are recorded in the order it made them; and a
  call can go on running after its turn. See **2.1.0**.) Calls
  are recorded under GoshCoder's own tool names after the prefix where there
  is a counterpart; `agents::localized` strips the prefix for display, the
  session summary and the advisor's evidence. Add a prefix to
  `agents::PREFIXES` with any new driver, or its calls will be shown raw.
- **Roles.** A request with no tools is a consultation (`Role::Consult`): a
  separate agent session, opened read-only by the driver, in which the bridge
  answers every question with a refusal. A request with tools is the work.
- **A driver** implements `Driver`/`Session`/`Control` and turns its agent's
  output into `agents::Event`s. It must end every turn with exactly one
  `Finished`, answer or withdraw (`Settled`) everything it `Asked`, and
  classify failures (`NotInstalled`, `SignedOut`, `Quota`, `NoSession`,
  `Later`). `Later` from `steer` means "send it when the turn is over", which
  the bridge then does; `NoSession` on a resumed session makes the bridge
  start over once with the conversation as a preamble.
- **Never do these in a driver:** read or pass a credential, call a login or
  answer a token request, strip variables from the child's environment
  (Anthropic's terms forbid restricting a sign-in method; say who pays
  instead, through the provider's `env_keys`), grant a permission nobody
  chose, or go beyond the vendor's documented interface. Where the
  documentation is silent the module comment says what is done about it.
- **Who pays** is told from `ProviderDefinition::env_keys` of an
  `AuthKind::Agent` provider: the variables that make the agent bill
  something other than its sign-in. They are never set or read as
  credentials by GoshCoder.
- **Models.** `default` is bundled for each agent; the rest is what the
  agent lists, kept by `agents::note_models` in
  `extensions/agent-models.json` and merged by the catalog's dynamic layer
  (`agent_models`). Do not bundle model ids for an agent that lists its own.
- **Testing.** Each driver has an in-memory agent
  (`agents_rpc::test_support`, or a fake launcher for Claude Code); the
  bridge has `agents::test_support::ScriptedDriver`. The stand-ins in
  `tests/agents/programs` are Python and are the only end-to-end coverage, so
  keep them in step with the drivers. Their directory must not be called
  `bin`: `.gitignore` ignores that name.
- **Not verified:** any real agent, and Windows at run time. The first
  report from a real Claude Code, Codex, Antigravity or Muse Code run should
  be read against the driver's module comment before anything else.
- At 1.1.0 the earlier `meta-muse` login and the `anthropic` subscription
  login were left unchanged, as asked. `meta-muse` has since been removed
  (**After 1.1.0**). The `anthropic` subscription login still uses a
  subscription credential outside the vendor's own agent, which Anthropic's
  terms restrict to that agent; `claude-code` is the route those terms
  describe. Whether it stays is the owner's decision, not yet made. (Made
  in 1.3.0: it was removed.)
- Also in this release: tool processes no longer share the console on
  Windows (`process::detach_console`), frames are drawn as one synchronized
  update, and a paste that arrives as keystrokes is one paste.

### 1.0.0, 2026-12: Muse Ember 1.1

0.9.0 with one model added. Meta released `muse-ember-1.1` on 2026-12-08;
pi's pinned catalog does not carry it yet, so it is in
`data/catalog_extra.json` twice: under `meta` (the API-key route, with
Meta's flat rate and no long-context tier) and under `meta-muse` (the
subscription route, where `meta_muse::FALLBACK_MODEL_IDS` must list the
same ids; a test compares the two). Limits and reasoning levels are 1.0's,
as Meta documents them for every version. A Muse Code login already saw the
model through the live `/v1/models` list; the bundled entry is what a
missing or unusable cache falls back to. When pi's catalog gains
`meta/muse-ember-1.1` the duplicate test fails: delete the `meta` extra then.
Not run against a Meta account, like every provider here. The Model API
price is the standing one; Meta charges nothing for 1.1 until 2026-12-15.
(The `meta-muse` half of this went with that provider: **After 1.1.0**.)

### 0.9.0, 2026-12: the model advisor

A second model reviews the primary model's work: `/advisor`, documented in
`docs/reference.md` (**Model advisor**) and the handbook's Advisor units.
What a contributor needs that the user documentation does not say:

- **Nothing new on the wire.** A consultation is one tool-less request
  through the session's own responder (`advisor::Service`), so every
  provider, login and refresh path is the primary model's. Do not add a
  second request path for the advisor. (Since 2.0.0 there is no refresh
  path, and the only login is OpenRouter's stored key.)
- **The credential is pinned.** Settings store the `AuthMechanism` (and
  account) the user chose; `catalog` resolves with that pin and a
  consultation is refused (`auth-mismatch`) when the provider would resolve
  another way. Never add a fallback between mechanisms: a lapsed
  subscription must be an error, not a charge to an API key. Settings with
  no `auth` (a file written by hand) use the provider's only mechanism and
  are refused (`not-configured`) while it has two.
- **Enforcement is at the tool boundary and deterministic.**
  `advisor_runtime::gate` wraps `write`, `edit`, `bash`,
  `planner_submit_plan` and `ralph_done`; `advisor_policy::Tracker` decides
  from counts, exit statuses, paths and fixed patterns only. (Since 2.1.0
  it is also told whether git ignores a path that reads as build output,
  which the caller asks; see **2.1.0**.) A gate may add a
  reason to wait and must never remove one: it runs before the tool's own
  checks, not instead of them. The module comment in `advisor_policy.rs`
  lists what the patterns cannot see; keep that list honest when changing
  them.
- **Two-step review.** `Brief { evidence, proposal }` are built separately;
  the first request carries `evidence` only and `Entry::FirstStep` is written
  to the session before the second is sent. Anything derived from the primary
  model's proposal (its plan, its reason for asking, earlier advice and the
  answers to it) belongs in `proposal`. The test
  `the_first_step_of_an_independent_review_holds_nothing_of_the_proposal`
  and the harness's wire check guard this.
- **State.** Consultations, first steps, answers, overrides, standoffs,
  compactions and resets are `custom` session entries of type
  `goshcoder.advisor` (`Entry`, tagged by `kind`, camelCase fields).
  `restore()` rebuilds history, totals and an unanswered `revise` from them.
  Unknown kinds are skipped so a newer version's entries do not break an
  older one. Task counters, revision rounds and an open standoff are not
  restored; the user's next message decides.
- **The policy's own reminders** reach the model as user messages beginning
  `Advisor gate:` (`advisor::gate_message`). The interface shows them as an
  `advisor gate` line, and they are not counted as turns, saved by
  `/prompt save` or returned to the editor.
- **Tests.** Mocked responders throughout; `advisor_runtime`'s tests drive
  whole tasks through the real agent loop and session log.
  `scripts/advisor-eval.py --mock` runs the built binary against a scripted
  OpenAI-compatible gateway on localhost (registered with `goshcoder omni
  setup`) and compares requests on the wire with the session log.
- **Not verified:** any real provider. No subscription or API account was
  reachable where this was built. `scripts/advisor-eval.py --primary … --advisor …`
  is the first thing to run with real logins; until someone has,
  do not describe a provider as working as an advisor.
- **Screenshots** (`docs/handbook/screenshots/advisor-*.png`,
  `docs/screenshots/advisor.png`) are the real interface in tmux at 143×43
  against that gateway: `tmux capture-pane -e -N`, the escape sequences
  turned into HTML, rendered with JetBrains Mono in headless Chromium at 2×,
  then reduced to a 128-colour palette. Model names are the gateway's
  (`omni/mock-primary`, `omni/mock-advisor`); nothing in them is a real
  provider.

### 0.8.0, 2026-12

- **GitHub Copilot** (`src/copilot.rs`, `oauth.rs`): pi's device login for
  github.com or an Enterprise domain, Copilot token minting and refresh, the
  account's `/models` list filtering the picker, policy enabling, and pi's
  per-request headers. Refresh keeps the previous model list when `/models`
  fails (pi fails the refresh). Curated default `claude-sonnet-5.5`, then
  pi's `claude-sonnet-5`. (Removed in 2.0.0, with `src/copilot.rs`: a
  Copilot plan is used through `copilot-cli`.)
- **Meta by API key**: `/login` lists each provider's key row directly under
  its sign-in row, so "Meta · API key · META_API_KEY" is easy to find; a wire
  test proves a pasted key and `META_API_KEY` both reach `/v1/responses` as a
  bearer token. Meta Muse Code is unchanged apart from accepting the Muse
  Ember and Muse Wonder families and dropping `max` from Contributor variants.
- **Planner**: approving in the browser failed with "cross-origin request
  refused" because the page's `Referrer-Policy: no-referrer` made the browser
  send `Origin: null`. The page now uses `same-origin`, and
  `Sec-Fetch-Site: same-origin` is accepted beside a matching `Origin`.
- **Scrolling while streaming**: `ui::TranscriptCache` re-renders only
  messages that changed (300-message debug bench: 20 ms per frame against
  278 ms), streaming frames are drawn at about 60 fps (30 since 1.3.0, 20 on
  Windows) and the spinner at 10 fps, and a view scrolled up stays put when
  a streamed reply loses rows.
- **Catalog**: every provider and model checked against vendor sources (see
  the catalog files above), stale curated defaults replaced, and the Grok CLI
  fallback version raised to 1.0.106 (Grok CLI was removed in 1.3.0).
- **xhigh/max**: offered wherever a model's map names them; the check added
  them where vendors document them (GPT-6, Kimi K3 on Bedrock, Grok 4.20
  multi-agent, Muse Ember/Wonder, several hosts) and removed them where
  vendors reject them. OmniRoute models still offer neither (no map), and
  Vercel AI Gateway's non-Claude models cannot carry them on the Anthropic
  Messages shape the gateway entries use.

### 0.7.0 overhaul, 2026-12

Worked through the handbook audit's findings (each now ends with its
resolution in the handbook) and brought every adapted extension and pi itself
up to date with its upstream (see **Upstream versions**). Rules worth keeping
from it:

- Built-in slash commands are dispatched before templates and skills, and
  expanded template text is never dispatched again. A workspace's own
  `SYSTEM.md`, `APPEND_SYSTEM.md`, prompts and skills load only once the
  project is trusted (`/trust`, `goshcoder trust`, `trusted-projects.json`),
  as in pi; `AGENTS.md`/`CLAUDE.md` load either way.
- Planner phases never add tools a session lacks; `-tools=false` also turns
  Ralph off unless `-ralph` is explicit.
- `auth.json` writers take pi's proper-lockfile directory lock
  (`auth.json.lock`) as well as GoshCoder's own OS lock
  (`auth.json.goshcoder-lock`), so the two tools can share one directory.
- Anything printed from a transcript, a model or a tool to a terminal goes
  through `markdown::sanitize_terminal_text` (line mode, `run`, `sessions`,
  the resume picker).
- Destructive session commands resolve every reference first, refuse a
  prefix that only matches another workspace, and confirm (or need `--yes`).
- Ralph loops belong to the live session id, not a process id.
- Lesson from the work itself: several cargo builds at once on a 7.6 GB
  machine crashed it twice (and left a corrupt incremental cache that made
  rustc ICE afterwards: delete `target/debug/incremental` if that happens).
  When several git worktrees share one `CARGO_TARGET_DIR`, their root crates
  get the same artifact hash and a `cargo test` can run another worktree's
  binary; `--config 'profile.dev.package.goshcoder.codegen-units=<N>'` with
  a distinct N per worktree gives each its own.

## Cutting a release

`.github/workflows/release.yml` drafts a release, and you publish it:

1. Bump the version in `Cargo.toml` (and `Cargo.lock`, which `cargo build`
   rewrites) and in the handbook (`docs/handbook/src`, then run its
   `build.py`), and date the changelog entry. `scripts/check-docs.sh` compares
   them. The `Makefile` and both installers read `Cargo.toml`.
2. Merge to `main`, then push a `vX.Y.Z` tag (or run the workflow by hand
   from the Actions tab, naming the tag).
3. The workflow validates the tag, runs `make check`, builds the archives
   with `make dist` on Linux (Linux amd64/arm64 and Windows amd64,
   cross-compiled with cargo-zigbuild) and macOS (both Apple targets,
   natively: reqwest's rustls backend links the Security framework, which
   needs the macOS SDK), writes one `checksums.txt` over all of them, and
   creates a draft release. A tag with a `-` suffix is marked as a
   pre-release, because both installers follow `releases/latest`.
4. The draft is not public. Download its archives (`gh release download
   vX.Y.Z`), compare them with `checksums.txt`, and scan the Windows binary
   with Microsoft Defender. Investigate a detection; do not work around it.
5. Write the release notes and publish: `gh release edit vX.Y.Z
   --draft=false --latest` (for a pre-release, without `--latest`).

Only the drafting job can write to the repository; every other job reads
only, and checkouts do not keep the token (handbook finding F-45).

The tag must match `v1.2.3` or `v1.2.3-rc.1`. The build stamps the version
through `GOSHCODER_VERSION` (`make dist VERSION=<tag>`); a plain `cargo build`
reports the manifest version.

## Conventions to keep

- Every ported file opens with a comment naming its pi source path, and
  documents deviations inline where behaviour differs.
- Comments explain *why*, not *what*.
- Tests assert observable behaviour (the request that reaches the wire, the
  events emitted, the bytes on disk), not internal plumbing, and include
  negative controls. Tests are hermetic: injected environments, temporary
  agent directories, loopback fake servers. CI runs the suite a second time
  with deliberately wrong `AWS_*` values to catch a test that reads the
  developer's real environment.
- When a test fails, check whether the test or the implementation is wrong.
  Several failures in this project's history were bad fixtures or wrong
  expectations about pi's replay rules.
- No new crate without a reason that survives `cargo audit` and the licence
  collection in `make dist`.
