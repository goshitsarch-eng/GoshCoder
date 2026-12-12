# GoshCoder Intelligent Auto Mode — Practical User Guide

**Applies to:** GoshCoder `2.3.1`  
**Default state:** Disabled (`Manual` mode — zero Jev API calls, zero Auto Mode sidebar clutter, zero overhead).

This guide walks you step by step from a fresh install to safe initial evaluation, Full Auto operation, recovery/troubleshooting, Tiered AI Engineering methodology, live-provider acceptance testing, and GoshDOS orchestration readiness. Every command, flag, and JSON key in this guide matches the exact `2.3.1` Rust implementation.

For the exhaustive schema and security reference, see [docs/reference.md](reference.md#intelligent-auto-mode-typesafe-jev). For coding agents, Advisor/Arbitrator basics, and usage/allowance tables, see [docs/guide.md](guide.md).

---

## 1. First-Time Setup

Auto Mode separates four concerns cleanly so no single model holds unchecked authority:

1. **Decision engine (TypeSafe Jev):** Answers structured batched questions (`choice`, `score`, `noul`). Never executes tools, never summarizes prose, and never uses `typesafe/jev-router`.
2. **Deterministic Rust policy layer (`auto_lifecycle.rs`, `auto_runtime.rs`):** Authoritatively validates every Jev recommendation against legal lifecycle transitions, configured profiles, catalog capabilities, pinned credentials/billing, eight independent budgets, unresolved advisory objections, fresh verification checks, and active background workloads.
3. **Independent inexpensive summarizer (`summarizer.rs`):** Generates schema-validated `HandoverV1` narratives using a separate, cheap generative model with **zero tools** (`tools: []`), zero shell/MCP access, secret redaction, and contradiction checks against Rust's machine-recorded `AuthoritativeState`.
4. **Execution roles (Executor, Advisor, Arbitrator, Ralph):** Reuses GoshCoder's existing native providers, all 11 official coding-agent bridges, Advisor, Independent Arbitrator, and Ralph loop engine.

### 1.1 Choose a supported Jev decision provider and configure authentication

Auto Mode supports two official Jev structured decision surfaces:

| Provider | Endpoint | Recommended Model ID | Authentication |
| --- | --- | --- | --- |
| **TypeSafe Direct** (`"typesafe"`) | `POST https://api.typesafe.ai/v1/systemone` | `jev-latest` (or pinned `jev-1.14.0`, `jev-1.14.0-2026-04-06`) | `TYPESAFE_API_KEY` or `goshcoder auth set typesafe` |
| **OpenRouter Decisions** (`"openrouter"`, `openrouterSurface: "decisions"`) | `POST https://openrouter.ai/api/alpha/decisions` | `~typesafe/jev-latest` | `OPENROUTER_API_KEY` or `/login openrouter` |
| **OpenRouter System One Compat** (`"openrouter"`, `openrouterSurface: "system-one"`) | `POST https://openrouter.ai/api/v1/systemone` | `~typesafe/jev-latest` | `OPENROUTER_API_KEY` or `/login openrouter` |

> **Note on `typesafe/jev-router`:** Jev Router is a generative proxy router, not TypeSafe's structured decision API. GoshCoder rejects `typesafe/jev-router` in both configuration validation and request construction.

Set your decision-engine key via environment variable or GoshCoder's encrypted-permission `auth.json` (`0600` on Unix):

```sh
# Option A: TypeSafe Direct
goshcoder auth set typesafe
# or: export TYPESAFE_API_KEY="ts-..."

# Option B: OpenRouter Decisions
goshcoder auth login openrouter
# or: export OPENROUTER_API_KEY="sk-or-v1-..."
```

Optional long-context beta (TypeSafe Direct only): if you intentionally want to send `TypeSafe-Danger-Zone-Long-Context: true` for >128k–512k token decision inputs, set `decision.longContext` to `true` (off by default).

### 1.2 Select an independent inexpensive context summarizer

Choose a fast, inexpensive generative model on any configured API/gateway provider (for example `openai/gpt-4.1-mini`, `anthropic/claude-haiku-4-5`, `google/gemini-2.5-flash`, or a local/OmniRoute fast model):

- Must **not** be a Jev model (`typesafe` / `jev-*`).
- External coding-agent bridges are disabled for summarization by default (`summarizer.allowAgentBridge: false`) because native API models guarantee zero tool/shell/MCP capability.
- Set `"onFailure": "authoritative-state-only"` if you want rotations to degrade safely to Rust's verbatim `AuthoritativeState` when the summarizer is unreachable, or `"pause"` (default) if you prefer human review before rotating without a narrative.

### 1.3 Create engineering profiles

Engineering profiles bind a role (`simple`, `sustained`, `architecture`, `specialist`, `audit`, `hardening`, `custom`) to an executor model or coding-agent bridge, optional Advisor & Arbitrator models, Ralph settings, context strategy (`continue`, `compact`, `fresh_session`), verification rules, and optional fallback profiles.

You can manage profiles interactively in the `/auto` 4-tab TUI panel (`Profiles` tab) or from CLI / slash commands:

```sh
# Lightweight profile for quick questions and small edits (no advisor, no Ralph)
goshcoder auto profiles add simple openai/gpt-4.1-mini --role simple --context continue

# Affordable sustained development profile with Ralph + Advisor + Arbitrator
goshcoder auto profiles add sustained muse-code/default --role sustained \
  --advisor claude-code/opus --arbitrator codex-cli/default --ralph --context compact

# Independent fresh-session audit profile
goshcoder auto profiles add audit anthropic/claude-opus-4-6 --role audit \
  --thinking high --advisor openai/o3 --context fresh_session

# Feature-freeze hardening profile
goshcoder auto profiles add hardening anthropic/claude-opus-4-6 --role hardening \
  --thinking high --advisor openai/o3 --context fresh_session

# Verify configured profiles (active profile is marked [ACTIVE] in chat)
goshcoder auto profiles list
```

> **Vendor neutrality:** Auto Mode does not require any specific AI vendor or subscription. Any model or coding-agent bridge visible in `goshcoder providers` / `goshcoder models` can be assigned to any compatible role.

### 1.4 Define a classification rubric

GoshCoder ships with 15 built-in `TaskCategory` definitions, L1–L5 complexity levels, and 4 risk tiers (`low`, `moderate`, `high`, `critical`). Add explicit mapping rules to lock deterministic routing for your workflows:

```sh
goshcoder auto rubric add small-edits simple_modification 1-2 simple
goshcoder auto rubric add core-dev routine_implementation 2-4 sustained
goshcoder auto rubric add audits independent_audit 3-5 audit
goshcoder auto rubric add hardening feature_freeze_hardening 3-5 hardening
goshcoder auto rubric list
```

### 1.5 Configure independent budgets

Auto Mode enforces **eight independent budget ledgers** (`executor`, `advisor`, `arbitrator`, `decisionEngine`, `summarizer`, `specialist`, `audits`, `totalTask`) plus per-profile budgets (`profiles.<name>.budget`), each supporting `maxCalls`, `maxTokens`, and `maxSpendUsd`.

- **Zero means zero:** Setting `maxDecisionsPerTask: 0` or `maxCalls: 0` strictly blocks all calls for that role (verified in regression tests).
- **Subscription honesty:** Metered USD caps apply only to metered API-key usage; subscription/coding-agent sessions track call and token counters without fabricating `$0.0000` spend or silently crossing into metered API keys on fallback unless `allowBillingChangeOnFallback: true`.

### 1.6 Complete worked `auto.json` configuration

Save to `~/.goshcoder/agent/auto.json` (global) or `<workspace>/.goshcoder/auto.json` (project override — **ignored until you run `/trust`**). Every key below has been verified against `AutoSettings` in `src/auto_config.rs`:

```json
{
  "version": 1,
  "mode": "assisted",
  "nonInteractive": false,
  "defaultProfile": "sustained",
  "decision": {
    "provider": "typesafe",
    "model": "jev-latest",
    "timeoutSeconds": 15,
    "maxRetries": 2,
    "confidenceThreshold": 0.65,
    "highImpactConfidenceThreshold": 0.80,
    "noulYesThreshold": 0.70,
    "noulNoThreshold": 0.30,
    "maxDecisionsPerTask": 24,
    "maxDecisionsPerSession": 120,
    "maxDecisionSpendUsd": 0.50,
    "minIntervalSeconds": 5,
    "onFailure": "retain-current",
    "cacheEnabled": true,
    "allowShadowExternal": false
  },
  "summarizer": {
    "enabled": true,
    "provider": "openai",
    "model": "gpt-4.1-mini",
    "auth": "environment",
    "thinking": "off",
    "targetSummaryTokens": 1500,
    "timeoutSeconds": 90,
    "maxRetries": 2,
    "maxCallsPerTask": 12,
    "maxCallsPerSession": 60,
    "onFailure": "authoritative-state-only"
  },
  "rotation": {
    "enabled": true,
    "compactAtPercent": 70,
    "freshSessionAtPercent": 85,
    "hysteresisPercent": 10,
    "cooldownTurns": 3,
    "cooldownSeconds": 120,
    "maxRotationsPerTask": 8,
    "rotateOnPhaseChange": true,
    "rotateOnProfileChange": false
  },
  "audit": {
    "enabled": true,
    "auditProfile": "audit",
    "hardeningProfile": "hardening",
    "returnProfile": "sustained",
    "everyNRalphIterations": 10,
    "everyNMinutes": 0,
    "minVerifiedChangedFiles": 6,
    "onMajorMilestone": true,
    "onReleaseReadiness": true,
    "twoStageIndependent": true,
    "suspendFeatureDevelopment": true,
    "maxAuditsPerTask": 5,
    "maxHardeningCycles": 3
  },
  "escalation": {
    "enabled": true,
    "specialistProfile": "specialist",
    "consecutiveFailuresThreshold": 3,
    "unproductiveTurnsThreshold": 4,
    "maxEscalationsPerTask": 3,
    "cooldownTurns": 3,
    "returnAfterResolved": true
  },
  "budgets": {
    "decisionEngine": { "maxCalls": 24, "maxSpendUsd": 0.50 },
    "summarizer": { "maxCalls": 12, "maxSpendUsd": 1.00 },
    "audits": { "maxCalls": 10 },
    "totalTask": { "maxCalls": 200 },
    "onExhausted": "pause"
  },
  "profiles": {
    "simple": {
      "name": "simple",
      "description": "Fast low-overhead model for questions and minor edits",
      "role": "simple",
      "categories": ["general_question", "simple_modification", "documentation"],
      "minComplexity": 1,
      "maxComplexity": 2,
      "executor": { "provider": "openai", "model": "gpt-4.1-mini", "auth": "environment" },
      "advisorEnabled": false,
      "ralphEnabled": false,
      "contextPolicy": "continue",
      "verificationRequired": false
    },
    "sustained": {
      "name": "sustained",
      "description": "Affordable sustained implementation with Ralph and strict oversight",
      "role": "sustained",
      "categories": ["routine_implementation", "new_application", "project_continuation", "bug_investigation", "refactoring", "testing_verification"],
      "minComplexity": 2,
      "maxComplexity": 5,
      "executor": { "provider": "muse-code", "model": "default", "auth": "agent-login" },
      "advisorEnabled": true,
      "advisor": { "provider": "claude-code", "model": "opus", "auth": "agent-login" },
      "advisorPolicy": "strict",
      "arbitratorEnabled": true,
      "arbitrator": { "provider": "codex-cli", "model": "default", "auth": "agent-login" },
      "ralphEnabled": true,
      "ralphMaxIterations": 50,
      "ralphReflectEvery": 5,
      "contextPolicy": "compact",
      "verificationRequired": true,
      "fallbackProfiles": ["simple"],
      "allowBillingChangeOnFallback": false
    },
    "specialist": {
      "name": "specialist",
      "description": "High-reasoning escalation for deep debugging or architecture",
      "role": "specialist",
      "categories": ["complex_debugging", "architecture_planning", "performance_optimization"],
      "minComplexity": 4,
      "maxComplexity": 5,
      "executor": { "provider": "anthropic", "model": "claude-opus-4-6", "thinking": "high", "auth": "environment" },
      "advisorEnabled": true,
      "advisor": { "provider": "openai", "model": "o3", "auth": "environment" },
      "advisorPolicy": "balanced",
      "ralphEnabled": false,
      "contextPolicy": "fresh_session",
      "verificationRequired": true
    },
    "audit": {
      "name": "audit",
      "description": "Fresh-context independent engineering audit",
      "role": "audit",
      "categories": ["independent_audit"],
      "minComplexity": 3,
      "maxComplexity": 5,
      "executor": { "provider": "anthropic", "model": "claude-opus-4-6", "thinking": "high", "auth": "environment" },
      "advisorEnabled": true,
      "advisor": { "provider": "openai", "model": "o3", "auth": "environment" },
      "advisorPolicy": "strict",
      "ralphEnabled": false,
      "contextPolicy": "fresh_session",
      "verificationRequired": true
    },
    "hardening": {
      "name": "hardening",
      "description": "Feature-freeze defect remediation and regression locking",
      "role": "hardening",
      "categories": ["feature_freeze_hardening", "release_preparation"],
      "minComplexity": 3,
      "maxComplexity": 5,
      "executor": { "provider": "anthropic", "model": "claude-opus-4-6", "thinking": "high", "auth": "environment" },
      "advisorEnabled": true,
      "advisor": { "provider": "openai", "model": "o3", "auth": "environment" },
      "advisorPolicy": "strict",
      "ralphEnabled": false,
      "contextPolicy": "fresh_session",
      "verificationRequired": true
    }
  }
}
```

Share a team configuration safely without credentials:

```sh
goshcoder auto profiles export team-auto-bundle.json
goshcoder auto profiles import team-auto-bundle.json
```

`import` rejects any file containing embedded API keys, tokens, or auth fields.

---

## 2. Safe Initial Evaluation

Do not jump straight into Full Auto on an unfamiliar rubric. Follow this four-step progression:

### Step 1: Verify connectivity in Manual Mode

Keep `"mode": "manual"` (default) and verify Jev + summarizer authentication without affecting any session:

```sh
goshcoder auto status
goshcoder auto test
```

### Step 2: Dry-run classification (zero edits, zero state changes)

Test how Jev classifies representative prompts against your rubric before executing a single model turn:

```sh
goshcoder auto test "What does src/decision.rs do?"
goshcoder auto test "Fix typo in README line 12"
goshcoder auto test "Build a crash-safe WAL segment compactor with recovery tests"
goshcoder auto test "Perform an independent security and reliability audit"
```

Verify that:
- Simple questions select `simple` with `ralph=false` and `context=continue`.
- Substantial work selects `sustained` (or `architecture`) with `ralph=true`.
- Audits select `audit` with `context=fresh_session`.

### Step 3: Shadow-evaluate your real historical sessions

Replay recent prompts from your existing sessions without modifying files or mutating lifecycle state:

```sh
# If using a remote Jev endpoint, opt in explicitly first:
goshcoder auto set decision.allowShadowExternal true
goshcoder auto shadow 10
```

Review whether Jev's category, complexity, profile selection, and context recommendations match your own engineering judgment. Tune `decision.confidenceThreshold`, `decision.highImpactConfidenceThreshold`, or rubric rules as needed.

### Step 4: Run Assisted Auto first

Enable Assisted Auto inside chat with `/auto on` or `/auto assisted` (or launch with `goshcoder -auto=assisted`):

- Whenever Jev recommends a consequential profile switch, phase transition, or fresh-session rotation, GoshCoder stages the transition and shows you the exact target profile, phase, context strategy, confidence, and rationale.
- Inspect details with `/auto explain` and `/auto history`.
- Run `/auto approve` to execute the transition transactionally, or `/auto reject` to stay on your current profile.

---

## 3. Full Auto Operation

Once Assisted Auto matches your expectations, enable Full Auto with `/auto full` (or `goshcoder -auto=full` / `goshcoder run -auto=full`).

### Starting a new application vs. continuing an existing project

- **New application:** A prompt like `"Build a Rust TCP proxy with health checks and integration tests"` classifies as `new_application` (L3–L5), enters `Planning` or `Implementation`, switches transactionally to your configured profile, and starts a single `auto-task-<N>` Ralph loop carrying the original objective and acceptance criteria.
- **Continuing an existing project (`-continue` / `/resume`):** When an active task exists in `~/.goshcoder/agent/auto/state-<hash>.json`, Jev evaluates `is_continuation`. Ordinary follow-ups preserve your active profile, Ralph loop iteration count (never duplicating loops), and budget ledgers.

### Automatic Ralph activation and exact iteration limits

- Simple questions and minor edits never activate Ralph.
- Substantial engineering tasks activate Ralph automatically when the selected profile has `ralphEnabled: true`.
- In `2.3.1`, configured `ralphMaxIterations` is enforced **strictly and exactly**: a loop configured with `maxIterations: 50` executes exactly `50` iterations and closes at `iteration: 50` (`status: "completed"`). Setting `ralphMaxIterations: 0` leaves iterations unbounded (subject to task/session budgets and manual stop).
- Between Ralph iterations, GoshCoder yields cleanly so Auto Mode evaluates mid-Ralph checkpoints (`ralph-iteration-complete`) for periodic audits, context rotation, or stall escalation while the agent is idle.

### Independent two-stage audits, hardening, and automatic return

When a periodic audit fires (after `everyNRalphIterations`, `everyNMinutes`, `minVerifiedChangedFiles`, milestone/release checkpoint, or manual `/auto audit`):

1. **Stage 1 (`independent-audit-stage-1`):** GoshCoder archives the working session non-destructively (never deleting `.jsonl` logs), opens a fresh audit session, and **withholds the prior executor's subjective handover narrative** (passing only original requirements, constraints, git revision, recorded checks, and known open defects).
2. **Stage 2 (`independent-audit-stage-2`):** After Stage 1 records its independent assessment, GoshCoder automatically runs a Stage 2 comparison turn with the prior handover restored out-of-band so the auditor reconciles prior claims against independent evidence.
3. **Feature-freeze hardening (`hardening`):** If Stage 2 confirms actionable defects, Auto Mode enters `Hardening` using `audit.hardeningProfile`, suspending feature development until fixes are implemented **and fresh passing verification checks are recorded** (non-verification shell commands like `echo` do not satisfy the verification gate).
4. **Automatic return (`implementation`):** Once hardening passes fresh verification with zero open blocking findings or unresolved advisory objections, Auto Mode transactionally switches back to `audit.returnProfile` (e.g., `sustained`), transfers Ralph ownership without resetting iterations or budgets, and resumes ordinary development.

### Pausing, resuming, and manual overrides

Human control always takes precedence:

```text
/auto pause taking a look at diff    # freeze automatic transitions (preserves pre-pause phase)
/auto resume                         # restore exact pre-pause phase and continue
/auto override specialist            # pin profile "specialist" over Jev
/auto override phase:hardening       # pin lifecycle phase explicitly
/auto override clear                 # return selection to policy + Jev
/auto off                            # immediate return to Manual Mode
```

Press `Esc` (fullscreen) or `Ctrl+C` (line mode / CLI) to cancel an active classification, summarization, consultation, arbitration, or model turn immediately.

---

## 4. Recovery and Troubleshooting

| Symptom | What GoshCoder Does Automatically | What You Should Do |
| --- | --- | --- |
| **Jev HTTP 401 / 403** | Fails immediately without retrying; applies `decision.onFailure` (`retain-current`, `conservative-fallback`, or `pause`). | Check `TYPESAFE_API_KEY` or `OPENROUTER_API_KEY` (`goshcoder auth list` / `goshcoder providers`), then run `goshcoder auto test`. |
| **Jev HTTP 429 / 500 / 503 / 529 or timeout** | Retries boundedly up to `decision.maxRetries` (honoring `Retry-After`), never follows HTTP redirects, then applies `decision.onFailure`. | If persistent, switch to `/auto pause` or `/auto off`; work continues uninterrupted in Manual Mode. |
| **Summarizer timeout, 5xx, malformed JSON, or contradiction** | Rejects extra/invalid JSON keys and contradictory claims (e.g., fabricated passing tests, conflicting git SHAs, missing objectives). Applies `summarizer.onFailure`: `authoritative-state-only` continues safely using Rust's verbatim `AuthoritativeState`; `pause` pauses for you; `abort-transition` cancels the rotation. | Verify summarizer model and credentials with `goshcoder auto test`; set `summarizer.onFailure` to `"authoritative-state-only"` for unattended runs. |
| **Provider / coding agent unavailable** | Validates target before switching; tries configured `fallbackProfiles` transitively (cycle-safe, blocking silent billing changes unless `allowBillingChangeOnFallback: true`); pauses if none pass. | Run `goshcoder providers` to inspect auth/CLI status, or `/auto override <profile>` to pick an available profile. |
| **Budget exhausted (any of the 8 ledgers)** | Enforces exact call/token/USD ceilings (including explicit `0` caps). Applies `budgets.onExhausted` (`pause` or `apply-authorized-fallback`). Budgets never reset across session rotations or restarts. | Inspect `/auto status` to see which budget hit its limit; raise the cap intentionally with `/auto set budgets.<role>.maxCalls <n>` or start a new task with `/auto reset state`. |
| **Process crash or `SIGTERM` mid-transition** | Write-ahead journal (`inFlightTx`) records exact stage (`prepared`..`destination-initialized`). Pre-archive interruptions roll back cleanly to source profile/phase; post-archive interruptions complete destination adoption cleanly on next startup (`-continue` or `goshcoder auto status`). | Simply restart with `goshcoder -continue`. Inspect `/auto history` to verify the `crash-recovery` entry. |
| **Failed context rotation** | Exclusive `transition_lock` + transactional rollback restores prior session, model, advisor configuration, and Ralph ownership cleanly with zero duplicate loops. | Check `/auto explain` for the failed stage; use `/compact` manually if needed. |
| **Unresolved mandatory Advisor objection** | Blocks switching to any advisor-disabled profile and blocks exiting `Hardening` / `Completed` while objections, standoffs, or final reviews remain open. | Resolve the objection with your executor/advisor (or let the Arbitrator resolve a genuine standoff), then resume. |
| **Recovering an archived session** | Prior `.jsonl` sessions are **never deleted** during fresh-session rotation — they remain intact under `~/.goshcoder/agent/sessions/` and indexed in `state-*.json`. | Run `goshcoder sessions list` or `/resume` inside chat to inspect or reopen any archived session. |
| **Untrusted project `.goshcoder/auto.json`** | Ignored completely until trusted; cannot enable Full Auto or weaken global limits. | Inspect `.goshcoder/auto.json` first, then run `/trust` (or `goshcoder trust`) if you approve it. |

---

## 5. Tiered AI Engineering Methodology

GoshCoder Auto Mode implements the practical mechanics of **Tiered AI Engineering** without locking you into any specific vendor or model family:

1. **Right-size orchestration to task complexity:** Simple questions and isolated edits (`L1–L2`) run directly on a fast, inexpensive model with zero Ralph loop, zero advisor overhead, and `Continue` context. Orchestration scales up only when task complexity, risk, or duration warrants it.
2. **Affordable sustained implementation:** Long multi-hour coding runs execute on a cost-effective or subscription-backed sustained executor paired with Ralph iterative progress tracking.
3. **Independent technical oversight:** An independent Advisor reviews architecture, risky commands, repeated failures, and finished work using fresh verified evidence rather than trusting executor claims.
4. **Dormant arbitration:** The Independent Arbitrator stays strictly dormant during ordinary coding and productive revisions, intervening read-only only when a genuine technical deadlock exhausts `maxRevisionRounds`.
5. **Bounded specialist escalation:** Only genuine repeated stalls (distinct from slow builds, long tests, or provider outages) trigger bounded escalation to a stronger specialist profile, returning automatically once resolved.
6. **Isolated premium-model audits & feature-freeze hardening:** At milestone or periodic intervals, a fresh-session auditor evaluates the codebase first without inheriting prior executor narrative (Stage 1), then compares claims against findings (Stage 2). Confirmed defects trigger feature-freeze hardening (`Hardening`), which requires fresh passing verification before automatically returning to affordable sustained development.
7. **Cheap independent context summarization:** Context hygiene uses an inexpensive, tool-less summarizer producing structured `HandoverV1` handovers anchored by Rust's verbatim `AuthoritativeState` — preserving continuity while preventing unbounded context bloat.
8. **Human governance & cost per verified engineering outcome:** Every role has explicit budgets, pinned credentials/billing, and instant manual overrides (`/auto pause`, `/auto override`, `/auto off`, `Esc`). The optimization target is **cost per verified engineering outcome**, not raw token volume.

---

## 6. Reproducible Live Evaluation & Acceptance Checklist

Automated verification in the `2.3.1` build environment used loopback protocol servers and deterministic stand-in bridges (no live third-party credentials or external vendor CLIs were installed in the build VM). Before deploying Full Auto against paid or production accounts, run these two procedures on a machine with your own authorized credentials.

### 6.1 Live-Provider 13-Item Acceptance Checklist

Run against a disposable test repository with your configured `auto.json`:

1. **Decision-engine connectivity:** Run `goshcoder auto test` against live TypeSafe Direct (`TYPESAFE_API_KEY`) or OpenRouter Decisions (`OPENROUTER_API_KEY`). Confirm `OK` with real latency and zero auth errors.
2. **Structured classification:** Run `goshcoder auto test "What is 2+2?"` (expect `general_question`, L1, `simple`, `ralph=false`) and `goshcoder auto test "Design and implement a crash-safe SQLite WAL engine"` (expect `new_application`, L4–L5, `ralph=true`).
3. **Profile selection:** Verify `/auto profiles list` shows valid catalog targets and `/auto explain` confirms capability & auth-pin validation passed.
4. **Assisted Mode approval:** Switch to `/auto assisted`, submit a substantial prompt, verify GoshCoder stages the transition without mutating the session, then run `/auto approve`.
5. **Ralph activation & exact limit:** Set `ralphMaxIterations: 3` on your sustained profile, run a multi-step task in `/auto full`, and verify `.ralph/auto-task-*.state.json` stops cleanly at `iteration: 3`, `status: "completed"`.
6. **Advisor activation:** Enable an independent Advisor on your profile, edit code, and verify `consult_advisor` runs against your live Advisor model with fresh test evidence.
7. **Cheap summarization:** Trigger a context rotation (`fresh_session` or `compact`), inspect `/auto history`, and verify the configured inexpensive summarizer model produced `HandoverV1` without invoking any tools.
8. **Fresh-session transition:** Confirm the prior `.jsonl` session appears intact in `goshcoder sessions list` and the new session continues with original requirements, git SHA, and Ralph loop ownership preserved.
9. **Two-stage independent audit:** Trigger `/auto audit`, confirm Stage 1 runs in a fresh session without prior subjective conclusions, followed automatically by Stage 2 comparison.
10. **Hardening:** Confirm an audit finding enters `Hardening` under feature freeze and refuses to exit until a real verification check (e.g., `cargo test` / `make test`) passes.
11. **Return to sustained development:** Confirm clean post-hardening verification transitions automatically back to `audit.returnProfile` without resetting Ralph progress or budgets.
12. **Budget enforcement:** Set `decision.maxDecisionsPerTask: 1`, send two prompts, and verify the second prompt makes zero live Jev API calls and respects `budgets.onExhausted`.
13. **Cancellation and recovery:** Press `Esc` / `Ctrl+C` during an active Jev or summarizer request, confirm immediate abort with zero orphan processes (`ps`), then reopen with `goshcoder -continue` and confirm clean state recovery.

### 6.2 Reproducible Live Jev Classification Quality Evaluation

The deterministic rubric corpus in `src/auto_lifecycle.rs` (`engineering_task_rubric_corpus_105_scenarios_across_20_categories`) validates Rust's policy/rubric engine deterministically, **not** live Jev model accuracy. To evaluate live Jev model classification quality against your own rubric:

1. Prepare a newline-delimited prompt file covering your real project categories (questions, small edits, routine features, new subsystems, debugging, audits, hardening, ambiguous prompts, conflicting constraints).
2. Run each prompt through non-executing dry-run mode:
   ```sh
   while IFS= read -r prompt; do
     echo "=== $prompt ==="
     goshcoder auto test "$prompt"
   done < your-corpus.txt | tee live-jev-eval.log
   ```
3. Compare live category, complexity, risk, confidence, and profile recommendations against your pre-defined expected rubric table, then adjust `rubric.categoryDescriptions`, `rubric.complexityLevels`, `rubric.rules`, and `decision.confidenceThreshold` until Assisted Auto matches your engineering judgment.

---

## 7. GoshDOS Orchestration Readiness Assessment

> **Scope clarification:** This assessment evaluates **GoshCoder `2.3.1` Auto Mode's suitability for orchestrating GoshDOS development** on Linux/macOS/Windows developer workstations. Porting GoshCoder itself to run natively inside GoshDOS is a completely separate future effort and is out of scope here.

| GoshDOS Workload Requirement | `2.3.1` Status | Verified Evidence & Remaining Considerations |
| --- | --- | --- |
| **Multi-hour autonomous development sessions** | **Verified (simulated)** | Compiled release binary completed `1,018` Ralph iterations in stress testing and an uninterrupted **122.02-minute (`7,321.26 s`) continuous soak** (`4,060` exact Ralph iterations, `231` two-stage audits, `231` hardening cycles, `10` controlled restarts, `27.17 MB` median / `28.12 MB` max RSS, `8–12` FDs, `4–7` threads, `0` unexplained errors, `0` corruptions, `0` orphans). Live multi-hour sessions on real vendor CLIs still require live user validation. |
| **Long-running guest OS tests (QEMU/Bochs/host harnesses)** | **Hardened** | `auto_lifecycle.rs` and `advisor_runtime.rs` detect active background checks (`pending_check_descriptions`) and defer profile/context switches and false-stall escalations while tests run; Muse Code tracks background command completions up to 30 min. *Limitation:* non-Muse external agents do not expose structured background-exit notifications, and tests running >30 min hit the background-command timeout. |
| **Large repository contexts** | **Verified** | Context rotation is driven strictly by active context occupancy with hysteresis, cooldowns, and `HandoverV1` summarization; 142 consecutive rotations showed flat memory (`28.89 MB` RSS) with archives kept on disk. `read_git_snapshot` uses a single lock-free `git --no-optional-locks status --porcelain=v2 --branch` call. |
| **Multiple engineering milestones** | **Verified** | Follow-up continuity (`is_continuation`), non-duplicating Ralph loop reuse, and milestone checkpoints preserve requirements and progress across transitions. |
| **Independent Advisor & Arbitrator review** | **Verified** | Auto Mode cannot silently disable an active Advisor while objections, standoffs, or final reviews are pending; Jev cannot override Advisor objections or Arbitrator verdicts. Verified across 78 advisor consultations and 26 arbitrations in compiled-binary stress testing. |
| **Periodic premium-model audits** | **Verified** | True two-stage isolation (Stage 1 withholds prior narrative -> Stage 2 restores prior narrative out-of-band) verified end-to-end across 26 compiled-binary audit cycles with 0 Stage-1 leaks. |
| **Context rotation & cheap summarization** | **Verified** | Tool-less summarizer (`tools: []`), full input/output redaction, strict 12-key schema + contradiction detection, and `authoritative-state-only` fallback verified across 64+ real rotations and 27 injected summarizer failures. |
| **Automatic feature-freeze hardening** | **Hardened** | Confirmed audit findings enter `Hardening`, require real fresh passing verification checks (non-check commands like `echo` are rejected), and return automatically to `audit.returnProfile`. |
| **Incremental verified Git commits** | **Ready** | Lock-free `--no-optional-locks` git inspection prevents `.git/index.lock` races with executor commits; git HEAD SHA is anchored in `AuthoritativeState` and checked against summarizer narrative for contradictions. |
| **Session crash/restart recovery** | **Verified** | 13-stage write-ahead journal (`inFlightTx`) and `-continue` recovery verified across all 6 pre- and post-archive interruption stages (27 compiled-binary restart recoveries, 0 state corruptions). |
| **Controlled usage budgets** | **Verified** | All 8 role budgets + per-profile budgets + explicit zero (`0`) budgets enforced strictly across restarts/rotations; subscription usage stays cleanly separated from metered USD spend. |

### Confirmed blockers before unattended GoshDOS Full Auto runs

1. **No live third-party provider verification in CI/VM:** Live TypeSafe Jev / OpenRouter Decisions classification accuracy, real Muse Code / Claude Code / Codex CLI login stability over multi-hour runs, and real vendor rate-limit behavior have **not** been executed in this VM and must be validated using Section 6.1 first.
2. **Long guest-OS test timeouts >30 minutes:** Background command tracking for Muse Code times out after 30 minutes (`src/agents.rs`), and non-Muse coding agents do not emit structured background-completion frames. Keep individual guest-OS test suites under 25 minutes or run them synchronously inside a bounded script.
3. **Recommended rollout for GoshDOS:** Start with **Manual Mode** + `/auto test` & `/auto shadow` on recent GoshDOS sessions -> run **Assisted Auto** for 1–2 milestones to calibrate confidence thresholds -> graduate to **Full Auto** with conservative `budgets.totalTask`, `decision.maxDecisionsPerTask`, and `summarizer.onFailure: "authoritative-state-only"`.
