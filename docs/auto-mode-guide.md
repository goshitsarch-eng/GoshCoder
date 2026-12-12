# GoshCoder Intelligent Auto Mode — Practical User Guide

**Applies to:** GoshCoder `2.3.2`  
**Default state:** Disabled (`Manual` mode — zero Jev API calls, no Auto Mode sidebar rows, no active orchestration loop).

This guide walks you step by step from a fresh install to safe initial evaluation, Full Auto operation, mandatory audit-result contracts, deterministic hardening, advisor substitution, provider-specific thinking effort, recovery/troubleshooting (including recovering existing `2.3.1` sessions), Tiered AI Engineering methodology, live-provider acceptance testing, and GoshDOS orchestration readiness. Every command, flag, and JSON key in this guide matches the exact `2.3.2` Rust implementation.

For the exhaustive schema and security reference, see [docs/reference.md](reference.md#intelligent-auto-mode-typesafe-jev). For coding agents, Advisor/Arbitrator basics, and usage/allowance tables, see [docs/guide.md](guide.md).

---

## 1. First-Time Setup

Auto Mode separates four concerns cleanly so no single model holds unchecked authority:

1. **Decision engine (TypeSafe Jev):** Answers structured batched questions (`choice`, `score`, `noul`). Never executes tools, never summarizes prose, and never uses `typesafe/jev-router`.
2. **Deterministic Rust policy layer (`auto_lifecycle.rs`, `auto_runtime.rs`):** Authoritatively validates every Jev recommendation against legal lifecycle transitions, validated structured audit results, configured profiles, catalog capabilities (including provider-specific reasoning levels), pinned credentials/billing, eight independent budgets, unresolved advisory objections, fresh verification checks, and active background workloads.
3. **Independent inexpensive summarizer (`summarizer.rs`):** Generates schema-validated `HandoverV1` narratives using a separate, cheap generative model with **zero tools** (`tools: []`), zero shell/MCP access, secret redaction, and contradiction checks against Rust's machine-recorded `AuthoritativeState`.
4. **Execution roles (Executor, Advisor, Substitute Advisor, Arbitrator, Ralph):** Reuses GoshCoder's existing native providers, all 11 official coding-agent bridges, Advisor, Independent Arbitrator, and Ralph loop engine.

### 1.1 Choose a supported Jev decision provider and configure authentication

Auto Mode supports two official Jev structured decision surfaces:

| Provider | Endpoint | Recommended Model ID | Authentication |
| --- | --- | --- | --- |
| **TypeSafe Direct** (`"typesafe"`) | `POST https://api.typesafe.ai/v1/systemone` | `jev-latest` (or pinned `jev-1.14.0`, `jev-1.14.0-2026-04-06`) | `TYPESAFE_API_KEY` or `goshcoder auth set typesafe` |
| **OpenRouter Decisions** (`"openrouter"`, `openrouterSurface: "decisions"`) | `POST https://openrouter.ai/api/alpha/decisions` | `~typesafe/jev-latest` | `OPENROUTER_API_KEY` or `/login openrouter` |
| **OpenRouter System One Compat** (`"openrouter"`, `openrouterSurface: "system-one"`) | `POST https://openrouter.ai/api/v1/systemone` | `~typesafe/jev-latest` | `OPENROUTER_API_KEY` or `/login openrouter` |

> **Note on `typesafe/jev-router`:** Jev Router is a generative proxy router, not TypeSafe's structured decision API. GoshCoder rejects `typesafe/jev-router` in both configuration validation and request construction.

Set your decision-engine key via environment variable or GoshCoder's owner-only `auth.json` file (plaintext JSON protected with `0600` POSIX permissions on Unix and user-only ACLs on Windows — not encrypted at rest):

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

### 1.7 Validated Windows PowerShell engineering-department setup script

The following PowerShell script reproduces a full multi-tier engineering department (Muse Ember 1.1 sustained/simple, Muse Wonder Full 1.0 architecture/specialist/hardening/audit-advisor, Claude Code Opus advisor/arbitrator, Gemini Neon via OpenRouter, TypeSafe Jev via OpenRouter Decisions, Claude Haiku 5.5 tool-less summarizer with reasoning disabled) using provider-specific validated reasoning levels, independent advisor/arbitrator thinking settings, optional arbitrator-as-substitute-advisor recovery, 100-iteration Ralph loops, periodic two-stage independent audits, feature-freeze hardening, and explicit resource budgets. Every command below is validated directly against `goshcoder 2.3.2` and contains **zero embedded credentials** (authenticate beforehand with `goshcoder auth login openrouter` / `OPENROUTER_API_KEY`, plus your `muse` and `claude` CLI sign-ins):

```powershell
# GoshCoder 2.3.2 — Validated PowerShell Engineering Department Configuration
# Prerequisite: authenticate OpenRouter (`goshcoder auth login openrouter` or `$env:OPENROUTER_API_KEY`)
# and sign in to `muse` and `claude` CLIs separately. Never embed API keys in scripts.
$ErrorActionPreference = "Stop"

# 1. Decision Engine: TypeSafe Jev via OpenRouter Decisions
goshcoder auto set decision.provider openrouter
goshcoder auto set decision.openrouterSurface decisions
goshcoder auto set decision.model "~typesafe/jev-latest"
goshcoder auto set decision.confidenceThreshold 0.70
goshcoder auto set decision.highImpactConfidenceThreshold 0.85
goshcoder auto set decision.maxDecisionsPerTask 500
goshcoder auto set decision.onFailure pause

# 2. Independent Inexpensive Context Summarizer (reasoning disabled)
goshcoder auto set summarizer.enabled true
goshcoder auto set summarizer.provider openrouter
goshcoder auto set summarizer.model "anthropic/claude-haiku-5.5"
goshcoder auto set summarizer.thinking off
goshcoder auto set summarizer.maxCallsPerTask 100
goshcoder auto set summarizer.onFailure authoritative-state-only

# 3. Context Rotation, Periodic Two-Stage Independent Audits & Budgets
goshcoder auto set rotation.maxRotationsPerTask 50
goshcoder auto set audit.enabled true
goshcoder auto set audit.twoStageIndependent true
goshcoder auto set audit.everyNRalphIterations 15
goshcoder auto set audit.everyNMinutes 180
goshcoder auto set audit.suspendFeatureDevelopment true
goshcoder auto set audit.auditProfile audit
goshcoder auto set audit.hardeningProfile hardening
goshcoder auto set audit.returnProfile sustained
goshcoder auto set budgets.totalTask.maxSpendUsd 100
goshcoder auto set budgets.onExhausted pause

# 4. Engineering Profiles (provider-specific thinking + independent advisor/arbitrator thinking)
# Simple tasks: Muse Ember 1.1 at low reasoning
goshcoder auto profiles add simple muse-code/muse-ember-1.1 `
  --role simple --thinking low --min-complexity 1 --max-complexity 2 --context continue

# Sustained development: Muse Ember 1.1 (max) + Claude Opus advisor (high, strict)
# + Gemini Neon arbitrator (xhigh), optional opt-in substitute recovery, 100 Ralph iterations
goshcoder auto profiles add sustained muse-code/muse-ember-1.1 `
  --role sustained --thinking max `
  --advisor claude-code/opus --advisor-thinking high --advisor-policy strict `
  --arbitrator "openrouter/~google/gemini-neon-latest" --arbitrator-thinking xhigh `
  --allow-arbitrator-substitute --advisor-timeout 240 --advisor-retries 2 --advisor-retry-timeout `
  --ralph --ralph-max 100 --ralph-reflect 5 `
  --min-complexity 2 --max-complexity 5 --context compact

# Architecture planning: Muse Wonder Full 1.0 (max)
goshcoder auto profiles add architecture muse-code/muse-wonder-full-1.0 `
  --role architecture --thinking max `
  --advisor claude-code/opus --advisor-thinking high --advisor-policy strict `
  --arbitrator "openrouter/~google/gemini-neon-latest" --arbitrator-thinking xhigh `
  --min-complexity 4 --max-complexity 5 --context fresh_session

# Specialist escalation: Muse Wonder Full 1.0 (max) + Gemini Neon advisor (xhigh)
goshcoder auto profiles add specialist muse-code/muse-wonder-full-1.0 `
  --role specialist --thinking max `
  --advisor "openrouter/~google/gemini-neon-latest" --advisor-thinking xhigh --advisor-policy strict `
  --min-complexity 4 --max-complexity 5 --context fresh_session

# Independent two-stage audit: Gemini Neon (xhigh) + Muse Wonder Full 1.0 advisor (max)
goshcoder auto profiles add audit "openrouter/~google/gemini-neon-latest" `
  --role audit --thinking xhigh `
  --advisor muse-code/muse-wonder-full-1.0 --advisor-thinking max --advisor-policy strict `
  --arbitrator claude-code/opus --arbitrator-thinking high `
  --min-complexity 3 --max-complexity 5 --context fresh_session

# Feature-freeze hardening: Muse Wonder Full 1.0 (max) + Gemini Neon advisor (xhigh)
goshcoder auto profiles add hardening muse-code/muse-wonder-full-1.0 `
  --role hardening --thinking max `
  --advisor "openrouter/~google/gemini-neon-latest" --advisor-thinking xhigh --advisor-policy strict `
  --arbitrator claude-code/opus --arbitrator-thinking high `
  --min-complexity 3 --max-complexity 5 --context fresh_session

# 5. Deterministic Rubric Rules
goshcoder auto rubric add simple-edits simple_modification 1-2 simple
goshcoder auto rubric add sustained-dev routine_implementation 2-5 sustained
goshcoder auto rubric add architecture-design architecture_planning 4-5 architecture
goshcoder auto rubric add deep-debug complex_debugging 4-5 specialist
goshcoder auto rubric add independent-audits independent_audit 3-5 audit
goshcoder auto rubric add feature-freeze-hardening feature_freeze_hardening 3-5 hardening

# 6. Verify configuration & live connectivity before launching Full Auto
goshcoder auto profiles list
goshcoder auto status
goshcoder auto test
# Then launch in your workspace:
# goshcoder -auto=full
```

> **Capability notes:** `muse-code/muse-ember-1.1` and `muse-code/muse-wonder-full-1.0` support `minimal`, `low`, `medium`, `high`, `xhigh`, and `max` (`off` is not supported on Muse models). `openrouter/~google/gemini-neon-latest` supports `low`, `medium`, `high`, and `xhigh` (`max` is not supported and is refused cleanly). `claude-code/opus` supports `low`..`max`. `openrouter/anthropic/claude-haiku-5.5` maps `off` to `"none"`. Omit `--allow-arbitrator-substitute` if you prefer GoshCoder to pause rather than temporarily substituting the arbitrator when the primary advisor is unavailable.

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
- Configured `ralphMaxIterations` is enforced **strictly and exactly**: a loop configured with `maxIterations: 100` executes exactly `100` iterations and closes at `iteration: 100` (`status: "completed"`). Setting `ralphMaxIterations: 0` leaves iterations unbounded (subject to task/session budgets and manual stop).
- **Mission continuity across audits and hardening (`2.3.2`):**
  - If a mission begins with an initial independent audit (`ralphEnabled: false`), GoshCoder records mission-level Ralph authorization and activates the single authorized Ralph loop (for example `maxIterations: 100`) automatically once the initial audit and any mandatory hardening finish cleanly.
  - When a periodic audit or hardening cycle interrupts an active Ralph mission, GoshCoder suspends the loop at its exact iteration (`status: "paused"`), transfers loop ownership across fresh-session rotations, resumes the same loop preserving its exact iteration count (never resetting to `1`, bumping `+1`, or creating competing loops), and automatically dispatches the resumed Ralph iteration prompt upon returning to `Implementation`.
- Between Ralph iterations, GoshCoder yields cleanly so Auto Mode evaluates mid-Ralph checkpoints (`ralph-iteration-complete`) for periodic audits, context rotation, or stall escalation while the agent is idle.

### Independent two-stage audits, mandatory result contract, hardening, and automatic return

> **Why `2.3.2` hardened this pipeline:** In the first live GoshDOS `2.3.1` deployment (`ff8fd97`), Gemini Neon produced a substantive Stage 2 Markdown audit report with Critical `F-01`, High `F-02`/`F-03`, Medium `F-05`–`F-08`, roadmap item `F-04`, and explicit feature-freeze hardening criteria — but `2.3.1` exposed no structured audit-result submission tool to executors, treated an empty findings list as proof of a clean audit, ran `AuditComplete` before audit-phase advisor review, and misreported a `17%` Jev checkpoint fallback as `accepted` while transitioning `audit -> sustained` (`Implementation`) and leaving the header stuck on `Independent Audit Stage 1`.

In `2.3.2`, every independent audit follows a strict deterministic lifecycle:

```text
Independent Audit Stage 1
  -> Independent Audit Stage 2
  -> Validated Structured Audit Result (tool or fenced JSON)
  -> Mandatory Audit-Phase Independent Advisor Review (when enabled)
  -> Hardening (deterministic when blocking findings exist)
  -> Fresh Passing Verification
  -> Sustained Implementation (Ralph resumed / activated cleanly)
```

1. **Stage 1 (`independent-audit-stage-1`):** GoshCoder archives the working session non-destructively, opens a fresh audit session, syncs the live session title/header (`Auto: Independent Audit (Stage 1) (audit)`), and **withholds the prior executor's subjective handover narrative** (passing only original requirements, constraints, git revision, recorded checks, and known open defects).
2. **Stage 2 (`independent-audit-stage-2`):** After Stage 1 completes, GoshCoder updates the live session label to Stage 2, restores the prior handover out-of-band, and instructs the auditor to submit a validated structured audit result via the `submit_audit_result` tool (exposed natively and over the coding-agent MCP relay) or a fenced ```` ```goshcoder-audit-result-v1 ```` JSON block.
3. **Mandatory Audit-Result Contract (`AuditCompletionStatus`):** The runtime explicitly tracks 9 distinct audit states: `in-progress`, `incomplete`, `interrupted`, `result-unavailable`, `result-malformed`, `completed-with-confirmed-findings`, `completed-clean`, `completed-with-suspected-findings`, and `awaiting-review`.
   - **Empty findings never mean clean:** Absence of registered findings is never treated as proof that no defects exist. Returning to sustained development requires an explicit, validated `completed-clean` result with zero confirmed findings, zero unresolved suspected findings, and completed mandatory advisor review.
   - **Prose-only or malformed output:** If an executor writes a narrative audit report without submitting a valid structured result (or emits malformed JSON, omits `completionStatus`, contradicts `completed-clean` with confirmed findings, or duplicates finding IDs), GoshCoder preserves the raw narrative excerpt, issues up to 2 bounded clarification prompts requesting structured submission, and pauses safely in the `audit` profile (`result-unavailable` or `result-malformed`) without calling `AuditComplete` or returning to feature development.
   - **Roadmap vs. defect separation:** Non-defect strategic milestones (such as `F-04`) belong in `roadmapRecommendations` rather than `confirmedFindings` so roadmap notes do not falsely block clean audits while confirmed defects always trigger hardening.
4. **Mandatory Audit-Phase Advisor Review (`2.3.2`):** When the `audit` profile enables an Advisor, GoshCoder requires independent advisor review *inside the audit phase* before exiting audit. A `revise` verdict keeps the session in Stage 2, resets submission ingestion so the auditor must submit an updated structured result, and requires a fresh advisor re-review (`proceed`) before `AuditComplete` can execute. Switching profiles can never weaken or bypass pending advisor obligations.
5. **Deterministic Hardening Gate (`hardening`):** Any unresolved blocking confirmed finding deterministically forces `Hardening` (`DecisionAuthority::DeterministicPolicy`, logged as `deterministic-policy` rather than Jev `accepted`), regardless of Jev's recommendation or confidence score. If the hardening profile is unavailable, over budget, or would violate billing pins (`allowBillingChangeOnFallback: false`), GoshCoder pauses safely and **never** falls back to sustained feature development.
6. **Verified Return (`implementation`):** During `Hardening`, fixes are recorded via `resolve_audit_findings` (or ```` ```goshcoder-hardening-resolution-v1 ````). Exiting `Hardening` requires zero open blocking findings **and** fresh reliable passing verification checks (non-verifying commands like `echo` or unreliable piped/fallback chains do not satisfy verification). Once satisfied, Auto Mode transitions cleanly back to `audit.returnProfile` and resumes or activates the single authorized Ralph mission loop.

### Confidence semantics and deterministic fallback reporting

GoshCoder enforces configured thresholds with strict boundary semantics (`<` rejected, `>=` accepted) on both `decision.confidenceThreshold` (routine decisions, e.g. `0.70`) and `decision.highImpactConfidenceThreshold` (high-impact transitions such as `AuditComplete -> Implementation`, `HardeningComplete`, or `L4–L5` / high-risk switches, e.g. `0.85`):

- **Explicit decision authority:** History and `/auto explain` distinguish:
  - `accepted` (`JevValidated`) — Jev's recommendation met the applicable threshold and passed every deterministic policy check.
  - `deterministic-policy` (`DeterministicPolicy`) — mandatory deterministic policy acted independently of Jev confidence (e.g., entering mandatory `Hardening` on confirmed blocking findings even when Jev returned `17%` `productive_work`).
  - `paused-low-confidence` / `fallback-low-confidence` (`DeterministicFallback`) — Jev's discretionary recommendation fell below threshold, was rejected, and paused or retained the current safe phase. Low confidence is **never** displayed as `accepted` and can never bypass hardening, advisory review, verification, permissions, or budgets.

### Advisor availability recovery and authorized substitute advisor

By default, if the primary Advisor fails or times out, GoshCoder pauses (preserving strict separation between technical arbitration and availability recovery). When you explicitly opt in, `2.3.2` supports bounded recovery:

- **Bounded timeout retries (opt-in):** `advisor.retryOnTimeout: true` (CLI: `--advisor-retry-timeout`, default `false`) allows bounded retries up to `advisorRetries` on `FailureKind::Timeout`.
- **Explicit fallback advisors:** Configure `--advisor-fallback <provider/model> --advisor-fallback-thinking <lvl>` (or `fallbackAdvisors` in `advisor.json`).
- **Authorized arbitrator-as-substitute-advisor (opt-in, default `false`):** Set `--allow-arbitrator-substitute` on a profile (or `allowArbitratorAsSubstituteAdvisor: true` in `advisor.json`) to allow the configured Arbitrator (for example Gemini Neon) to complete a required review temporarily when the primary Advisor (for example Claude Opus) is unavailable or times out — including recovering Step 2 of a two-step consultation while preserving Step 1's independent assessment.
- **Strict independence safeguards:** Substitution is temporary (the next consultation automatically returns to the primary Advisor), preserves all unresolved objections and auth/billing/budget/read-only boundaries, and **strictly prohibits self-arbitration**: if a substitute advisor issues disputed `revise` verdicts that reach standoff, `NonArbitrableReason::SubstituteAdvisorConflict` prevents that same model from arbitrating its own disputed verdict.

### Provider-specific thinking effort and live interface labels

- **Validated provider capabilities:** Executor, Advisor, Fallback Advisor, Arbitrator, and Summarizer thinking levels are configured independently in both the `/auto` TUI profile editor and CLI (`--thinking`, `--advisor-thinking`, `--advisor-fallback-thinking`, `--arbitrator-thinking`). GoshCoder validates levels against each model's actual catalog `thinkingLevelMap` (supporting Muse `max` on `muse-ember-1.1` and `muse-wonder-full-1.0`, `xhigh` on `openrouter/~google/gemini-neon-latest`, `high`..`max` on `claude-code/opus`, and `off -> none` on `openrouter/anthropic/claude-haiku-5.5`), rejects unsupported values and unknown CLI flags cleanly, and explicitly reports requested vs. effective thinking effort if clamped.
- **Synchronized live labels:** Session headers, sidebar status, `/status`, Auto Mode panel, and transition notices stay synchronized across every transition (`Stage 1`, `Stage 2`, `Hardening`, `Implementation`, `Specialist`, `Paused`, `Resume`, rotations, and compaction) while leaving archived historical session names untouched.

### Pausing, resuming, and manual overrides

Human control always takes precedence:

```text
/auto pause taking a look at diff    # freeze automatic transitions (preserves pre-pause phase)
/auto resume                         # restore exact pre-pause phase and continue
/auto override specialist            # pin profile "specialist" over Jev
/auto override phase:hardening       # pin lifecycle phase explicitly
/auto override clear                 # return selection to policy + Jev
/auto audit status                   # inspect active audit state, findings, and recovery notices
/auto audit recover                  # return an unvalidated 2.3.1 audit transition to Stage 2
/auto audit submit <file.json>       # register a validated structured audit result
/auto off                            # immediate return to Manual Mode
```

Press `Esc` (fullscreen) or `Ctrl+C` (line mode / CLI) to cancel an active classification, summarization, consultation, arbitration, or model turn immediately.

---

## 4. Recovery and Troubleshooting

### 4.1 Recovering an existing GoshDOS `2.3.1` session after upgrading to `2.3.2`

If you have an active `2.3.1` workspace session where an independent audit transitioned to `Implementation` (`sustained`) without a validated structured audit result, **do not delete your session or `~/.goshcoder/agent/auto/state-*.json`**. Upgrading to `2.3.2` preserves your session transcripts, budgets, mission objective, and pending advisor objections, automatically detects the inconsistent `2.3.1` audit transition, and never invents findings during migration.

Run these exact steps in your GoshDOS workspace (for example `C:\Users\Gosh\goshdos`):

```powershell
# 1. Inspect the detected 2.3.1 discrepancy (original budgets & transcripts remain untouched)
goshcoder auto status
goshcoder auto audit status

# 2. Return the session safely to Independent Audit Stage 2 (paused, zero findings invented)
goshcoder auto audit recover

# 3. Option A — Submit a validated structured audit JSON reconstructed from your preserved Stage 2 transcript
#    (uses the exact AuditResultSubmission schema: stage, sourceRevision, scopeReviewed,
#     completionStatus, confirmedFindings, roadmapRecommendations, verificationRequirements):
goshcoder auto audit submit .\goshdos-audit-result.json

#    Option B — Or resume interactively in Stage 2 so the audit model submits `submit_audit_result` directly:
goshcoder -continue -auto=full
#    Inside chat, inspect `/auto audit status` and run `/auto resume`.
```

Once the validated findings (`F-01`, `F-02`, `F-03`, etc.) are submitted, GoshCoder enters feature-freeze `Hardening` on your `hardening` profile while keeping your existing task counters, budgets, and mission objective intact.

### 4.2 Troubleshooting matrix

| Symptom | What GoshCoder Does Automatically | What You Should Do |
| --- | --- | --- |
| **Audit paused: `result-unavailable` or `result-malformed`** | Preserves the auditor's original narrative excerpt, runs up to 2 bounded clarification attempts, refuses to declare the audit clean, and pauses in the `audit` profile. | Inspect `goshcoder auto audit status`, submit a valid JSON via `/auto audit submit <file.json>`, or `/auto resume` to let the auditor call `submit_audit_result`. |
| **Audit paused: `paused-low-confidence`** | Rejects discretionary low-confidence transitions (`< confidenceThreshold` or `< highImpactConfidenceThreshold`) and logs the rejected Jev confidence honestly instead of `accepted`. | Inspect `/auto explain`, review the current phase, and run `/auto resume` or `/auto override <profile>` once confirmed. |
| **Hardening unavailable / over budget / billing mismatch** | Pauses safely with blocking findings intact; **never** falls back to sustained feature development. | Fix the hardening profile (`goshcoder auto profiles list`), adjust the explicit budget cap, or authorize fallback billing intentionally before resuming. |
| **Primary Advisor timed out or unavailable** | By default pauses safely; if `--advisor-retry-timeout` is enabled retries boundedly; if `--advisor-fallback` or `--allow-arbitrator-substitute` is explicitly authorized, completes the consultation temporarily (preserving Step 1 of two-step reviews) and returns to primary next turn. | Check advisor provider/CLI health (`goshcoder providers`) or enable opt-in fallback/substitution explicitly in profile settings. |
| **Jev HTTP 401 / 403** | Fails immediately without retrying; applies `decision.onFailure` (`retain-current`, `conservative-fallback`, or `pause`). | Check `TYPESAFE_API_KEY` or `OPENROUTER_API_KEY` (`goshcoder auth list` / `goshcoder providers`), then run `goshcoder auto test`. |
| **Jev HTTP 429 / 500 / 503 / 529 or timeout** | Retries boundedly up to `decision.maxRetries` (honoring `Retry-After`), never follows HTTP redirects, then applies `decision.onFailure`. | If persistent, switch to `/auto pause` or `/auto off`; work continues uninterrupted in Manual Mode. |
| **Summarizer timeout, 5xx, malformed JSON, or contradiction** | Rejects extra/invalid JSON keys and contradictory claims (e.g., fabricated passing tests, conflicting git SHAs, missing objectives). Applies `summarizer.onFailure`: `authoritative-state-only` continues safely using Rust's verbatim `AuthoritativeState`; `pause` pauses for you; `abort-transition` cancels the rotation. | Verify summarizer model and credentials with `goshcoder auto test`; set `summarizer.onFailure` to `"authoritative-state-only"` for unattended runs. |
| **Provider / coding agent unavailable** | Validates target before switching; tries configured `fallbackProfiles` transitively (cycle-safe, blocking silent billing changes unless `allowBillingChangeOnFallback: true`); pauses if none pass. | Run `goshcoder providers` to inspect auth/CLI status, or `/auto override <profile>` to pick an available profile. |
| **Budget exhausted (any of the 8 ledgers)** | Enforces exact call/token/USD ceilings (including explicit `0` caps). Applies `budgets.onExhausted` (`pause` or `apply-authorized-fallback`). Budgets never reset across session rotations or restarts. | Inspect `/auto status` to see which budget hit its limit; raise the cap intentionally with `/auto set budgets.<role>.maxCalls <n>` or start a new task with `/auto reset state`. |
| **Process crash or `SIGTERM` mid-transition** | Write-ahead journal (`inFlightTx`) records exact stage (`prepared`..`destination-initialized`). Pre-archive interruptions roll back cleanly to source profile/phase; post-archive interruptions complete destination adoption cleanly on next startup (`-continue` or `goshcoder auto status`), preserving confirmed audit findings. | Simply restart with `goshcoder -continue`. Inspect `/auto history` to verify the `crash-recovery` entry. |
| **Failed context rotation** | Exclusive `transition_lock` + transactional rollback restores prior session, model, advisor configuration, and Ralph ownership cleanly with zero duplicate loops. | Check `/auto explain` for the failed stage; use `/compact` manually if needed. |
| **Unresolved mandatory Advisor objection** | Blocks switching to any advisor-disabled profile and blocks exiting `IndependentAuditStage2` / `Hardening` / `Completed` while objections, standoffs, or final reviews remain open. | Resolve the objection with your executor/advisor (or let an independent Arbitrator resolve a genuine standoff), then resume. |
| **Recovering an archived session** | Prior `.jsonl` sessions are **never deleted** during fresh-session rotation — they remain intact under `~/.goshcoder/agent/sessions/` and indexed in `state-*.json`. | Run `goshcoder sessions list` or `/resume` inside chat to inspect or reopen any archived session. |
| **Untrusted project `.goshcoder/auto.json`** | Ignored completely until trusted; cannot enable Full Auto or weaken global limits. | Inspect `.goshcoder/auto.json` first, then run `/trust` (or `goshcoder trust`) if you approve it. |

---

## 5. Tiered AI Engineering Methodology

GoshCoder Auto Mode implements the practical mechanics of **Tiered AI Engineering** without locking you into any specific vendor or model family:

1. **Right-size orchestration to task complexity:** Simple questions and isolated edits (`L1–L2`) run directly on a fast, inexpensive model with no Ralph loop, no advisor turns, and `Continue` context. Orchestration scales up only when task complexity, risk, or duration warrants it.
2. **Affordable sustained implementation:** Long multi-hour coding runs execute on a cost-effective or subscription-backed sustained executor paired with Ralph iterative progress tracking.
3. **Independent technical oversight:** An independent Advisor reviews architecture, risky commands, repeated failures, independent audits, and finished work using fresh verified evidence rather than trusting executor claims.
4. **Dormant arbitration (separate from substitution):** The Independent Arbitrator stays strictly dormant during ordinary coding and productive revisions, intervening read-only only when a genuine technical deadlock exhausts `maxRevisionRounds`, and is barred from arbitrating any verdict it produced while acting as an opt-in temporary substitute advisor.
5. **Bounded specialist escalation:** Only genuine repeated stalls (distinct from slow builds, long tests, or provider outages) trigger bounded escalation to a stronger specialist profile, returning automatically once resolved.
6. **Isolated premium-model audits & deterministic feature-freeze hardening:** At milestone or periodic intervals, a fresh-session auditor evaluates the codebase first without inheriting prior executor narrative (Stage 1), reconciles prior claims against evidence and submits a validated structured result (Stage 2), completes mandatory audit-phase advisor review, and deterministically enters feature-freeze hardening (`Hardening`) whenever blocking defects exist — requiring fresh passing verification before returning to affordable sustained development.
7. **Cheap independent context summarization:** Context hygiene uses an inexpensive, tool-less summarizer producing structured `HandoverV1` handovers anchored by Rust's verbatim `AuthoritativeState` — preserving continuity while preventing unbounded context bloat.
8. **Human governance & cost per verified engineering outcome:** Every role has explicit budgets, pinned credentials/billing, provider-specific reasoning validation, and instant manual overrides (`/auto pause`, `/auto override`, `/auto off`, `Esc`). The optimization target is **cost per verified engineering outcome**, not raw token volume.

---

## 6. Reproducible Live Evaluation & Acceptance Checklist

> **Verification boundary:** Automated verification in the `2.3.2` build environment used loopback protocol servers and realistic generative-model response fixtures (including the exact GoshDOS `ff8fd97` prose-only and structured failure fixtures). No live third-party API keys or external vendor CLIs (`muse`, `claude`, `codex`) were installed in the build VM; simulated provider responses prove GoshCoder's protocol, policy, and runtime invariants, **not** live vendor model compliance or Jev classification accuracy. Run the checklist below on a workstation with your own authorized credentials before unattended Full Auto deployment.

### 6.1 Live-Provider 15-Item Acceptance Checklist

Run against a controlled test repository (or your recovered GoshDOS workspace) with your configured `auto.json`:

1. **Decision-engine & summarizer connectivity:** Run `goshcoder auto test` against live TypeSafe Direct or OpenRouter Decisions (`~typesafe/jev-latest`) and your summarizer (`anthropic/claude-haiku-5.5`). Confirm `OK` with real latency and zero auth errors.
2. **Provider-specific reasoning verification:** Run `goshcoder auto profiles list` and confirm Muse profiles show `(max)` / `(low)`, Gemini Neon shows `(xhigh)`, and Claude Opus shows `(high)`. Confirm an invalid level (e.g. `muse-spark-1.2 --thinking max`) is rejected cleanly.
3. **Structured classification:** Run `goshcoder auto test "What is 2+2?"` (expect `general_question`, L1, `simple`, `ralph=false`) and `goshcoder auto test "Perform an independent engineering audit of the kernel drivers"` (expect `independent_audit`, L4–L5, `audit`).
4. **Assisted Mode approval:** Switch to `/auto assisted`, submit a substantial prompt, verify GoshCoder stages the transition without mutating the session, then run `/auto approve`.
5. **Audit-to-hardening live gate (key `2.3.2` check):** In a controlled repo containing a deliberate bug (or in your recovered GoshDOS session), run `/auto audit` in Full Auto. Verify:
   - Stage 1 runs in a fresh session with header `Auto: Independent Audit (Stage 1) (audit)`.
   - Stage 2 updates the header to `Stage 2` and submits `submit_audit_result` (or fenced `goshcoder-audit-result-v1` JSON); if the model outputs prose only, confirm GoshCoder runs bounded clarification and refuses to declare the audit clean.
   - Mandatory audit-phase advisor review runs *before* exiting the `audit` profile.
   - Confirmed blocking findings deterministically enter `Hardening` (`hardening` profile) even if Jev confidence is low, and `/auto history` logs `deterministic-policy`.
6. **Hardening verification gate:** While in `Hardening`, confirm GoshCoder refuses to return to `sustained` until confirmed blocking findings are resolved (`resolve_audit_findings`) **and** a real fresh test command passes.
7. **Return to sustained development & Ralph continuity:** Confirm clean post-hardening verification transitions automatically back to `sustained` (`Implementation`), activates or resumes the single authorized Ralph loop without resetting iterations, and updates the live header to `Implementation`.
8. **Ralph exact iteration limit:** Set `ralphMaxIterations: 3` on a test profile, run a multi-step task in `/auto full`, and verify `.ralph/auto-task-*.state.json` closes at exact `iteration: 3`, `status: "completed"`.
9. **Advisor availability & opt-in substitution:** Verify default profiles pause if the primary advisor is unreachable, and verify a profile configured with `--allow-arbitrator-substitute` recovers temporarily via the arbitrator and returns to the primary advisor on the following turn.
10. **Cheap summarization:** Trigger a context rotation (`fresh_session` or `compact`), inspect `/auto history`, and verify the inexpensive summarizer produced `HandoverV1` with zero tool calls.
11. **Fresh-session archival:** Confirm prior `.jsonl` sessions appear intact in `goshcoder sessions list` and historical labels remain distinguishable from the active session header.
12. **Budget enforcement:** Set `decision.maxDecisionsPerTask: 1`, send two prompts, and verify the second prompt makes zero live Jev API calls and respects `budgets.onExhausted`.
13. **2.3.1 recovery check (if upgrading an active session):** Run `goshcoder auto status`, `goshcoder auto audit recover`, and `goshcoder auto audit submit <file.json>` and confirm budgets and transcripts are preserved with zero invented findings.
14. **Cancellation & restart recovery:** Press `Esc` / `Ctrl+C` during an active audit turn or Jev request, confirm immediate abort with zero orphan processes and no false clean audit, then reopen with `goshcoder -continue`.
15. **Live Jev rubric calibration:** Run Section 6.2 against 10–20 representative project prompts before leaving Full Auto unattended.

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

> **Scope clarification:** This assessment evaluates **GoshCoder `2.3.2` Auto Mode's suitability for orchestrating GoshDOS development** on Linux/macOS/Windows developer workstations. Porting GoshCoder itself to run natively inside GoshDOS is a completely separate future effort and is out of scope here.

| GoshDOS Workload Requirement | `2.3.2` Status | Verified Evidence & Remaining Considerations |
| --- | --- | --- |
| **Mandatory audit result contract & blocking hardening gate** | **Hardened & verified** | Exact GoshDOS `ff8fd97` live failure reproduced on `2.3.1` and eliminated in `2.3.2`. `submit_audit_result` / `goshcoder-audit-result-v1` validated across all 9 `AuditCompletionStatus` states, 40-item compiled-binary matrix (`tests/auto_mode_audit_matrix.rs`), and 182 compiled-binary stress audit cycles (`55` blocking -> 100% deterministic `Hardening` despite 17% Jev confidence, `82` explicit clean, `30` prose-only/malformed -> 0 declared clean). |
| **Mandatory audit-phase advisor ordering & opt-in substitution** | **Hardened & verified** | Audit-phase advisor review runs before exiting `audit`, enforces `revise -> proceed` re-ingestion/re-review, and blocks weakening/bypassing pending reviews. Opt-in `allowArbitratorAsSubstituteAdvisor` recovers Step-1 and Step-2 primary failures while prohibiting substitute self-arbitration (`SubstituteAdvisorConflict`). Verified across 145 consultations, 30 availability failures, and 30 substitute recoveries in stress testing. |
| **Multi-hour autonomous development sessions & Ralph continuity** | **Verified (simulated)** | Compiled release binary completed `1,040` exact Ralph iterations across mid-Ralph periodic audits in stress testing (`51.86 s`, `0` errors) and an uninterrupted **123.01-minute (`7,380.69 s`) continuous soak** (`3,978` cycles, `9,940` exact Ralph iterations, `6,715` profile transitions, `3,979` context transitions, `2,487` audits [`1,492` blocking -> `1,492` verified hardening, `249` clean, `498` malformed/prose-only rejected], `1,740` low-confidence checkpoints, `2,736` advisor consultations, `248` availability failures, `249` substitute recoveries, `497` restart recoveries, `497` live cancellations, `26.53 MB` median / `27.74 MB` max RSS, `14` median / `22` max FDs, `6` median / `10` max threads, `0` errors, `0` anomalies). Live multi-hour sessions on real vendor CLIs still require live user validation. |
| **Provider-specific reasoning effort & synchronized live UI labels** | **Hardened & verified** | Independent executor/advisor/fallback/arbitrator thinking validated against model `thinkingLevelMap` (Muse `max`, Neon `xhigh`, Opus `high`, Haiku `off`); live header/sidebar/status labels stay synchronized across all phases. |
| **Long-running guest OS tests (QEMU/Bochs/host harnesses)** | **Hardened** | Active background checks (`pending_check_descriptions`) defer profile/context switches and false-stall escalations while tests run; Muse Code tracks background command completions up to 30 min. *Limitation:* non-Muse external agents do not expose structured background-exit notifications, and tests running >30 min hit the background-command timeout. |
| **Large repository contexts & cheap summarization** | **Verified** | Active context occupancy drives rotation with hysteresis and cooldowns; tool-less summarizer (`tools: []`), redaction, 12-key schema + contradiction detection, and `authoritative-state-only` fallback verified across 237 stress context transitions. |
| **Session crash/restart recovery & `2.3.1` migration** | **Verified** | 13-stage write-ahead journal (`inFlightTx`), live `SIGTERM`/`SIGINT` cancellation safety, and non-destructive `2.3.1` session recovery (`auto audit recover` / `submit`) verified across 30 restart recoveries and 30 live cancellations with 0 corruptions and 0 lost findings. |
| **Controlled usage budgets** | **Verified** | All 8 role budgets + per-profile budgets + explicit zero (`0`) budgets enforced strictly across restarts/rotations; subscription usage stays separated from metered USD spend. |

### Remaining boundaries before unattended GoshDOS Full Auto runs

1. **No live third-party provider verification in CI/VM:** Live TypeSafe Jev / OpenRouter Decisions accuracy, real Muse Code (`muse`) / Claude Code (`claude`) CLI login stability over multi-hour runs, and real vendor rate-limit behavior have **not** been executed in this VM and must be validated via Section 6.1 first.
2. **Long guest-OS test timeouts >30 minutes:** Background command tracking for Muse Code times out after 30 minutes (`src/agents.rs`), and non-Muse coding agents do not emit structured background-completion frames. Keep individual guest-OS test suites under 25 minutes or run them synchronously inside a bounded script.
3. **Recommended rollout for GoshDOS:** Upgrade to `2.3.2` -> run Section 4.1 (`goshcoder auto audit status` / `recover` / `submit`) to preserve your existing session -> verify Section 1.7 profile thinking settings with `goshcoder auto profiles list` and `goshcoder auto test` -> validate the audit-to-hardening transition (Section 6.1 item 5) before leaving Full Auto unattended.
