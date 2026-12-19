# GoshCoder Intelligent Auto Mode — Practical User Guide

**Applies to:** GoshCoder `2.3.6`  
**Default state:** Disabled (`Manual` mode — zero Jev API calls, no Auto Mode sidebar rows, no active orchestration loop).

This guide walks you step by step from a fresh install to safe initial evaluation, Full Auto operation, **atomic lifecycle & profile transitions (`2.3.6`)**, profile/phase compatibility enforcement, safe-boundary profile override semantics, native Windows Codex MCP selective authorization + fenced JSON fallback, per-profile advisor timeout/retry/substitution isolation & mandatory review gates, Full Auto session restoration, accurate activity-bar/tool/Ralph sidebar status, deterministic lifecycle progression across native tools and external MCP relays (`2.3.5`), exact audit-specific advisor approval association, exactly-once durable stage dispatch and non-repeating resume recovery (including recovering an existing `2.3.5` GoshDOS Hardening/`audit`-mismatch session), the persistent model-first **Engineering Team** sidebar, compact **Provider Usage** visibility, and 25-state waiting taxonomy, safe in-mission profile reassignment (`/auto profile reapply`) with audit-independence protection and configurable rate-limit recovery, anti-audit-loop scheduling and Ralph restoration, autonomous hardening continuation and deterministic hardening completion, long-running background verification monitoring, complete mandatory advisor feedback and bounded revisions, truthful live-vs-persisted CLI status and separated accounting scopes, recovery/troubleshooting (`2.3.1`–`2.3.5`), Tiered AI Engineering methodology, live-provider workstation acceptance results, and GoshDOS orchestration readiness. Every command, flag, and JSON key in this guide matches the exact `2.3.6` Rust implementation.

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
4. **Mandatory Audit-Phase Advisor Review & Complete Actionable Feedback (`2.3.2` / `2.3.3`):** When the `audit` profile enables an Advisor, GoshCoder requires independent advisor review *inside the audit phase* before exiting audit. Independent audit review verifies that findings are supported, severity/blocking labels are justified, scope is covered, and the corrective/verification plan is sound (it does **not** require defects to be fixed during audit). In `2.3.3`, mandatory reviews deliver the **complete actionable advisor feedback** (verdict, stable consultation ID, linked revision, risks/blind spots, concrete recommendations, verification requirements, and prior unresolved objections — never truncated at 240 bytes) directly to the executor without needing a second paid `consult_advisor` call, while preserving full text in the transcript and compact previews in TUI cards. Repeated mandatory revisions respect `maxRevisionRounds`, classifying substantive progress vs repeated unaddressed objections vs genuine deadlocks and pausing explicitly if bounds are exhausted.
5. **Deterministic Hardening Gate & Autonomous Continuation Independent of Ralph (`2.3.2` / `2.3.3`):** Any unresolved blocking confirmed finding deterministically forces `Hardening` (`DecisionAuthority::DeterministicPolicy`, logged as `deterministic-policy` rather than Jev `accepted`), regardless of Jev's recommendation or confidence score. While Ralph is intentionally suspended during audit and hardening, `2.3.3` separates profile retention (`retained-low-confidence`, e.g. `57%/70%`) from mission completion: bounded phase continuation (`maxHardeningContinuationTurns`, default `32`, pausing explicitly after `3` consecutive no-progress turns) automatically continues unfinished hardening work or waits efficiently on active background verification jobs instead of silently returning to `Ready`.
6. **Deterministic Verified Hardening Completion (`2.3.3`):** During `Hardening`, fixes are recorded via `resolve_audit_findings` (or ```` ```goshcoder-hardening-resolution-v1 ````). When **every** mandatory acceptance criterion is satisfied — zero open blocking confirmed findings, structured resolution recorded, fresh reliable passing verification checks, zero active or unconfirmed background verification jobs, required independent advisor `proceed` verdict when configured, and a valid/authorized/in-budget `audit.returnProfile` — deterministic Rust policy completes `Hardening -> Implementation` (`DecisionAuthority::DeterministicPolicy`) automatically, even if Jev returns low confidence (e.g. `52%` against `85%`), malformed output, timeout, or HTTP `503`. Discretionary Jev thresholds (`0.70` / `0.85`) are **not** lowered globally; if any mandatory requirement remains unsatisfied, GoshCoder retains `Hardening` or pauses with the exact missing requirement.

### Model-first Engineering Team sidebar, Provider Usage & live waiting observability (`2.3.3` / `2.3.4`)

All Auto Mode classification, checkpoint, summarization, advisor, provider usage refresh, and audit operations run off the TUI event loop so keypresses, scrolling, sidebar inspection, terminal resizes, and `Esc` cancellation stay responsive during long waits.

In **`2.3.4`**, the right-hand sidebar (`≥ 96` columns) preserves every configured Engineering Team role and its role ordering, elevates the **actual resolved AI model** above its coding-agent delivery subtitle (`Astra 6.3` over `Codex CLI · ChatGPT subscription`, `Opus 5.5` over `Claude Code · Subscription`, `Wonder Full 1.0` over `Muse Code · Subscription`), and uses only spare vertical space beneath Lifecycle & Background verification to render a compact **`PROVIDER USAGE`** section:

```text
GOSHCODER — ENGINEERING TEAM
Full Auto                   42% · F2 det
────────────────────────────────────────
Executor                           XHIGH
Astra 6.3
Codex CLI · ChatGPT subscription
● Reasoning · 14s

Advisor                            XHIGH
Opus 5.5
Claude Code · Subscription
Standby

Arbitrator                           MAX
Wonder Full 1.0
Muse Code · Subscription
Standby

Decision engine
Jev 1.14
OpenRouter · Metered API
Idle

Summarizer                           OFF
Haiku 5.5
OpenRouter · Metered API
Idle

Mission manager
Ralph
● Iter 14 / 100 · Active

Lifecycle                 Implementation
Findings 0 · Blocking 0 · Jobs running 0
────────────────────────────────────────
PROVIDER USAGE

Muse Code                   Subscription
Weekly                     78% remaining
████████████░░░░          Reset in 4d 12h

Claude Code                 Subscription
5-hour                     64% remaining
██████████░░░░░░          Reset in 3h 15m
Weekly                     42% remaining
███████░░░░░░░░░          Reset in 5d 9h

OpenRouter                   Metered API
Neon                             $8.4200
Haiku                            $0.0390
Jev                              $0.0006

Task budget               $91.54 / $100
███████████████░
────────────────────────────────────────
~/src/GoshDOS                     v2.3.5
```

![GoshCoder 2.3.5 compact sidebar showing model-first Engineering Team cards and Provider Usage](handbook/screenshots/provider-usage-sidebar.png)

![GoshCoder 2.3.5 expanded sidebar (F2) showing full Provider Usage details](handbook/screenshots/provider-usage-expanded.png)

**Provider Usage & model identity guarantees (`2.3.4`):**
- **Model-first coding-agent identity:** Discovers actual active models from supported official non-secret agent configuration (`$CODEX_HOME/config.toml`, `~/.claude/settings.json`, `ANTHROPIC_MODEL`) and official live runtime metadata (`thread/start`, `turn/start`, `account/read`, Claude `system/init` / `result.modelUsage`, Muse `session/new` / `session/modelChanged`, ACP `session/new` / `current_model_update`). Resolves aliases (`codex-cli/default`, `claude-code/opus`), distinguishes verified runtime vs. configured vs. unverified identity, shows effective reasoning effort including provider clamping, never hardcodes versions, never reads credentials, and never makes extra billable inference calls.
- **Deduplicated subscription allowances:** Models sharing one verified `(provider, auth_scope)` subscription account (for example Ember and Wonder Full on one Muse subscription, or Opus acting as Executor and Advisor on one Claude subscription) appear once instead of duplicating allowance bars, while distinct authenticated accounts and provider-exposed model-specific quota buckets remain strictly separated.
- **Per-model metered API spend & task budget separation:** Aggregates known OpenRouter (and other metered API) expenditure per model (`Neon`, `Haiku`, `Jev`) across Executor, Advisor, Arbitrator, Summarizer, and Decision Engine without double-counting across role changes, context rotations, or restarts. Strictly separates your configured **task budget** (`$100`), **known task spend**, **current session spend**, **unknown/unpriced costs** (explicitly flagged rather than presented as a complete financial total), and optional official **provider key balance** (OpenRouter `GET /api/v1/key`, refreshed off-thread on a 5-minute TTL and never confused with GoshCoder's configured task limit).
- **Honest freshness & availability:** Distinguishes `current`, `cached`, `stale` (with age), `Allowance unavailable`, temporary `rate-limited` (HTTP `429` with live countdown — never treated as proof that subscription allowance is exhausted), exhausted subscription allowance, and exhausted configured task budget. Missing quota values are never shown as `0%`.
- **Zero Engineering Team displacement:** Engineering Team visibility always takes priority. At `120×40`, `PROVIDER USAGE` collapses cleanly to a compact summary (`[F2 more]`); at `100×30`, it yields cleanly so every Engineering Team role stays visible and full usage remains one keystroke away via `F2`; at `80×24`, `F4` opens the narrow-terminal overlay with all roles plus a concise usage summary line.

**Sidebar controls (unchanged from `2.3.3`):**
- `F2` / `Alt+E` / `/sidebar expanded` — toggle between the **Compact** roster and **Expanded** details (pinning an 8-line roster above scrollable per-role details and the collapsible **Provider Usage** section with freshness, grouped models/roles, session vs. task spend, and official OpenRouter key balance).
- `F3` / `Alt+S` / `/sidebar focus` — focus the sidebar (`↑`/`↓`/`PgUp`/`PgDn` or mouse wheel to scroll, `Enter`/`Space` to fold/unfold sections including Provider Usage, `Esc` to return to the composer).
- `F4` / `Alt+T` / `/sidebar overlay` — open or close the full-width **Engineering Team** view (always accessible down to `80×24`).

**25-state waiting taxonomy:** Status bars and role cards distinguish active execution from waiting across 25 explicit states (`Idle`, `Ready`, `Starting provider`, `Connecting`, `Waiting for model`, `Receiving model output`, `Executing tool`, `Waiting for tool`, `Waiting for background process`, `Consulting advisor`, `Waiting for advisor`, `Reviewing revised submission`, `Consulting arbitrator`, `Waiting for arbitration`, `Waiting for Jev`, `Summarizing context`, `Rotating context`, `Persisting session`, `Retrying provider`, `Rate limited`, `Waiting for user approval`, `Paused`, `Cancelling`, `Failed`, `Completed`). GoshCoder never claims `"Responding"` before non-empty model text arrives, never displays inactive standby components as busy, and updates elapsed timers independently of token output.

### Atomic lifecycle/profile transitions, profile overrides, native Codex MCP & runtime integration (`2.3.6`)

In **`2.3.6`**, every lifecycle transition requiring a different engineering profile is validated, prepared, committed, and dispatched as one coherent transaction:

- **Atomic lifecycle & profile commit:** Before dispatching work in a new lifecycle phase (`Architecture`, `Sustained`, `Specialist`, `Audit`, `Hardening`, or return to development), GoshCoder resolves the target profile, validates executor/advisor/arbitrator targets, auth pins, reasoning capabilities, and target permission boundaries, prepares context handover, preserves findings/budgets/mission state, suspends or restores Ralph as appropriate, closes live external coding sessions across permission or profile boundaries so stale read-only sessions are never reused, commits target phase + effective profile + `activeContextProfile` together, and only then dispatches work on the committed team. Any mandatory validation failure preserves the prior valid state (or rolls back pre-commit write-ahead `inFlightTx` cleanly) with the exact failure message and **zero** silent fallback to another provider or billing source.
- **Profile/phase compatibility validation (custom-profile friendly):** GoshCoder validates profile compatibility against the active lifecycle phase by inspecting the profile's engineering role, capabilities, and policy (not hardcoded profile names). It detects and reconciles incompatible pairings (such as `Hardening` executing under an `audit` profile, an independent audit executing under an implementation profile, stale advisor/arbitrator bindings, permission mismatches, or prior-profile context ownership) before dispatching additional turns, while respecting intentionally configured compatible custom profiles.
- **Explicit profile override lifecycle (`/auto override`):** Profile overrides now distinguish `pending`, `validated`, `applied`, and `rejected` states explicitly. If you run `/auto override <profile>` during an active executor turn, GoshCoder never interrupts a running tool or model turn unsafely; it marks the override pending, applies it at the next safe execution boundary, refuses to dispatch another incompatible turn past that boundary, rejects incompatible overrides cleanly, and restores policy selection on `/auto override clear`. Mandatory lifecycle transitions (such as Hardening exit back to sustained development) cannot be corrupted by stale overrides.
- **Native Windows Codex CLI MCP authorization & fenced fallback:** Verified directly against native Windows `codex.exe 0.177.4` under `sandboxPolicy: readOnly` + `approvalPolicy: never`. GoshCoder attaches read-only MCP tool annotations (`readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false`) to its orchestration relay tools and writes selective per-tool `mcp_servers.goshcoder.tools.<name>.approval_mode = "approve"` strictly on the trusted `goshcoder` relay server (excluding `resolve_audit_findings` during read-only audits) without weakening Codex's `readOnly` repository sandbox or authorizing shell/filesystem writes. Whenever MCP authorization is unavailable or declined on a provider, the structured fenced JSON fallback (`goshcoder-audit-result-v1`) plus automatic host-managed mandatory advisor review remains preserved and active.
- **Per-profile advisor timeout isolation, mandatory review gates & authorized substitution:** Per-profile `advisorTimeoutSeconds`, `advisorRetries`, `advisorRetryOnTimeout`, and `allowArbitratorAsSubstituteAdvisor` rebase cleanly onto `advisor.json` on every profile switch (never leaking across profiles and surviving `/advisor` reconfigurations). Ordinary discretionary consultations follow the configured unavailable policy without fabricating approvals; mandatory audit and hardening approval gates **never** interpret a timeout as `proceed` and never lift a feature freeze. A 60-second unavailable-advisor cooldown suppresses redundant identical consultation loops while preserving valid matching approvals for reuse. Explicitly authorized substitute advisors operate strictly under the advisor role, preserve review independence (rejecting self-review and self-arbitration), respect billing/auth/budget pins, record the substitution reason, and restore the primary advisor automatically.
- **Full Auto session restoration & accurate live UI state:** Resuming an active Full Auto mission via `goshcoder -continue` / `-resume` restores Full Auto even when the global `auto.json` default is `Assisted Auto` (while strictly honoring explicit `-auto=manual` and deliberate user mode switches without ever silently elevating autonomy). Consumed, rejected, or superseded pending transitions immediately clear `WaitingForUserApproval` from the bottom activity bar; external coding-agent tool calls correlate cleanly across parallel >56-char colliding-prefix IDs and context compaction (displaying `completed`, `failed`, `cancelled`, or `unknown (no completion event)` instead of sticking at `running…`); the compact Engineering Team sidebar displays Ralph's authoritative status (`Active · Iter N/M`, `Suspended · iter N/M`, `Not created`, `Disabled`, `Damaged`) matching external CLI `goshcoder auto status`; and deterministic/override decisions render `policy` / `override` instead of `0%` or synthetic `100%`.

### Deterministic lifecycle progression, external MCP relay reconciliation & advisor review association (`2.3.5`)

In **`2.3.5`**, every completed engineering lifecycle stage advances automatically, deterministically, and at most once — whether structured results originate from native model tools, external coding-agent MCP relays (Codex CLI, Claude Code, Muse Code, ACP), fenced JSON blocks, or manual `/auto audit submit`:

- **Authoritative Rust lifecycle invariants:** Discretionary Jev decisions (`task-continuation`, low confidence, timeout, malformed JSON, HTTP `429`/`503`) can **never** pin a completed Stage 1 audit in Stage 1, block a validated Stage 2 blocking audit from entering Hardening, or veto a fully verified Hardening exit back to sustained development.
- **Explicit 11-state `StageLifecycleState`:** Distinguishes `incomplete`, `result-submitted`, `result-validated`, `advisor-review-pending`, `advisor-revision-required`, `advisor-review-approved`, `stage-completed`, `transition-pending`, `transition-committed`, `next-stage-dispatched`, and `paused-or-blocked` across both TUI (`F2` Expanded Lifecycle details) and CLI (`goshcoder auto status`, `/auto status`, `/auto audit status`).
- **Unified lifecycle reconciliation (`reconcile_lifecycle`):** Post-turn completion, external MCP relay completion, manual `/auto audit submit`, `/auto resume`, `goshcoder auto resume`, `goshcoder -continue` / `-resume` startup recovery, `/auto approve`, `/auto profile reapply --resume`, and background verification job completion all invoke the exact same authoritative reconciliation engine.
- **Audit-specific advisor approval association (`AdvisorAuditApproval`):** Mandatory audit approvals are explicitly bound to `(auditId, stage, resultRevision, contentHash, advisorIdentity, consultationId, reviewPurpose, verdict, timestampMs, outstandingObjections)`. A general engineering `proceed` verdict (for example from a planning check) never silently satisfies a mandatory audit-specific review; conversely, a valid audit-specific approval is reused without redundant consultations, and any new/revised audit submission immediately invalidates earlier approvals.
- **Stage 1 -> Stage 2 preservation & exactly-once durable dispatch (`PendingStageDispatch`):** Completing Stage 1 preserves Stage 1 findings and advisor approval in `auditStage1Result`, passes the real `auditId` (never `"audit-current"`) and prior open findings into Stage 2 reconciliation, deduplicates reconciled open findings by `findingId`, never increments unique audit cycles (`auditsInTask`), and persists a durable `PendingStageDispatch` so crashes between transition commit and prompt dispatch deliver the next-stage prompt exactly once without repeating completed work.
- **Audit independence & honest read-only enforcement:** Stage 1 prompts withhold prior auditor conclusions (`known_unresolved_defects`) while retaining project requirements, constraints, tests, and diffs. External coding agents with official read-only mechanisms run read-only during Independent Audit while keeping GoshCoder's relay tools attached (`codex-cli` `sandboxPolicy=readOnly`, `claude-code` `--tools Read,Glob,Grep` with explicit `--allowedTools mcp__goshcoder__*`, `muse-code` `:read-only` + `denyUnmatched`); providers without official read-only enforcement report the limitation accurately and preserve the user's explicit permissions policy.
- **Ralph mission restoration (`RalphLifecycleStatus`):** Explicitly distinguishes `Active`, `Suspended/Paused` (with preserved iteration), `NotYetCreated`, `DisabledByConfig`, and `Damaged`. Returning from audit or hardening to a `ralphEnabled` sustained profile resumes any existing loop at its exact preserved iteration or activates a fresh loop at iteration `1` when none previously existed (never inventing historical counts or creating competing loops).

### Safe in-mission profile reassignment, anti-audit-loop scheduling & configurable rate-limit recovery (`2.3.4`)

- **Configured vs. effective runtime drift & safe profile reapplication:** When global engineering profiles in `~/.goshcoder/agent/auto.json` are edited while a mission or audit is paused (for example switching from OpenRouter Gemini Neon to `codex-cli/default` XHigh), GoshCoder detects the drift in both the live TUI and external `goshcoder auto status`. Run `/auto profile reapply [--resume]` (aliases: `/auto reload-profile`, `/auto resume --reapply-profile`) or CLI `goshcoder auto profile reapply [--resume]` to validate the updated provider, model, reasoning capability, binary, and authentication before switching:
  - Preserves mission state, accumulated metered budgets, prior findings, consultation history, Git state, and Ralph iteration counts.
  - When replacing an interrupted auditor during an active audit, archives incomplete audit evidence non-destructively and opens a fresh isolated Stage 1 session without double-counting unique audit cycles (`auditsInTask` stays intact while `auditRestartsInTask` records the restart).
  - Refuses to switch if validation fails — **never** silently falling back to the previous provider or metered API billing.
  - Resuming an active mission via `-continue` or `-resume` automatically restores the session's persisted Auto Mode (`lastEffectiveMode`, e.g. `Full Auto`) unless `-auto=manual` is explicitly passed, and structured audit submission (`submit_audit_result` / fenced `goshcoder-audit-result-v1`) is accepted cleanly in both Stage 1 (when single-stage or resumed cleanly) and Stage 2.
- **Preventing excessive auditing and audit loops:**
  - Retains your configurable periodic audit thresholds (such as `15` Ralph iterations and `180` minutes), and resets periodic timers (`lastAuditCompletedAtMs`), Ralph iteration checkpoints (`lastAuditCompletedRalphIteration`), development turn counters (`developmentTurnsSinceLastAudit`), and baseline Git commit (`lastAuditGitCommit`) on **both** clean audit completion **and** hardening completion.
  - Counts unique audit cycles (`auditsInTask`) separately from retries/attempts (`auditAttemptsInTask`) and interrupted auditor restarts (`auditRestartsInTask`).
  - Deduplicates milestone and release-readiness triggers by commit/key and ignores routine docs-only commits, advisor approvals, and unchanged codebases.
  - Enforces a configurable minimum development cooldown between routine audits (`audit.minDevelopmentTurnsBetweenAudits`, default `3`; `audit.minDevelopmentMinutesBetweenAudits`, default `15`), with exceptions for genuinely critical findings or explicit user requests (`/auto audit`).
  - Hardening completion never triggers another independent audit and always resumes any suspended or paused Ralph loop at its exact iteration.
  - Displays the next scheduled audit, its trigger conditions, and the previous audit reason (`NextAuditSchedule`) in `/auto status`, `goshcoder auto status`, and `/auto audit status`.
- **Configurable bounded rate-limit recovery (`rateLimitRecovery`):** Configure `rateLimitRecovery.enabled`, `maxRetries` (default `6`), `initialBackoffSeconds` (default `5`), `maxBackoffSeconds` (default `300`), `respectRetryAfter` (default `true`), `maxTotalWaitSeconds` (default `900`), `autoContinueAfterWait` (default `true`), and `neverFallbackToMetered` (default `true`). Temporary `HTTP 429` / RPM / TPM / overload responses show live countdowns, cancel immediately on `Esc`, continue on the exact same provider once cleared, and pause explicitly without falling back to metered APIs if exhausted. Non-rate-limit 5xx errors stay on the fast bounded default transient budget (3 retries, 2 s doubling).

### Long-running background verification jobs (`2.3.3`)

GoshCoder maintains authoritative persisted `BackgroundJobRecord` entries in `auto/state-*.json` for long-running engineering workloads (QEMU guest suites, OS builds, sanitizers, stress tests):
- **4-hour default ceiling:** Muse Code and native background tracking support up to `14,400 s` (4 hours, configurable via `backgroundMaxWaitSeconds`), up from 30 minutes in `2.3.2`.
- **Monitored completion wakeup:** Native `bash` detached process groups (Unix `kill(-pgid, 0)`) and Windows Win32 process handles (`OpenProcess`/`GetExitCodeProcess`) watch child liveness safely without killing unrelated user processes. When a monitored job completes after an executor turn ends, GoshCoder wakes the active hardening/audit phase with a structured background verification update rather than assuming pass or failure.
- **Restart reconciliation:** On restart, dead PIDs are marked `Lost` / `Unconfirmed` without duplicating existing job records.
- **External CLI limitation disclosure:** External providers that do not expose child PIDs or out-of-turn exit frames (for example Claude Code `run_in_background`) are explicitly recorded and displayed as `UnmonitoredExternal` with the provider limitation documented; GoshCoder never assumes an unmonitored job succeeded merely because the model turn ended or an advisor returned `proceed` on code review.

### Confidence semantics, live external CLI status & accounting scopes (`2.3.3` / `2.3.4`)

- **Honest confidence & authority:** History, sidebar, and `/auto explain` distinguish `accepted` (`jev-validated`), `deterministic-policy`, `paused-low-confidence` / `fallback-low-confidence` (`deterministic-fallback`), and `user-override`. Missing Jev confidence is displayed as `unavailable` — never fabricated as `0%`, and deterministic actions are never presented as accepted Jev recommendations.
- **Truthful external CLI status:** Running `goshcoder auto status` from another shell reads the atomic live runtime snapshot (`~/.goshcoder/agent/auto/live-<workspace-hash>.json`) and verifies PID liveness, resolves coding-agent model identities (`Astra 6.3` / `gpt-6.3-astra`), checks configured-vs-persisted-session profile drift even when no live TUI is attached, and never mutates or pauses persisted Auto Mode state during read-only CLI inspection.
- **Separated accounting & clear decision counters:** Executor multi-tool turns sum every intermediate tool-calling round and cache token (`Agent::assistant_usage_since`) rather than only the final assistant reply. Accounting clearly separates `session`, `executor`, `advisor`, `arbitrator`, `jev`, `summarizer`, `per-model metered spend`, `total known metered task`, `configured task budget`, `official provider key balance`, and `subscription / unreported` usage. Decision counters display explicit scopes (`decisions task X/Y · sess A/B`), and provider rate limits distinguish live `Retry-After` / reset countdowns from stale cached snapshots.

### Advisor availability recovery and authorized substitute advisor

By default, if the primary Advisor fails or times out, GoshCoder pauses (preserving strict separation between technical arbitration and availability recovery). When you explicitly opt in, `2.3.2`+ supports bounded recovery:

- **Bounded timeout retries (opt-in):** `advisor.retryOnTimeout: true` (CLI: `--advisor-retry-timeout`, default `false`) allows bounded retries up to `advisorRetries` on `FailureKind::Timeout`.
- **Explicit fallback advisors:** Configure `--advisor-fallback <provider/model> --advisor-fallback-thinking <lvl>` (or `fallbackAdvisors` in `advisor.json`).
- **Authorized arbitrator-as-substitute-advisor (opt-in, default `false`):** Set `--allow-arbitrator-substitute` on a profile (or `allowArbitratorAsSubstituteAdvisor: true` in `advisor.json`) to allow the configured Arbitrator (for example Gemini Neon) to complete a required review temporarily when the primary Advisor (for example Claude Opus) is unavailable or times out — including recovering Step 2 of a two-step consultation while preserving Step 1's independent assessment.
- **Strict independence safeguards:** Substitution is temporary (the next consultation automatically returns to the primary Advisor), preserves all unresolved objections and auth/billing/budget/read-only boundaries, and **strictly prohibits self-arbitration**: if a substitute advisor issues disputed `revise` verdicts that reach standoff, `NonArbitrableReason::SubstituteAdvisorConflict` prevents that same model from arbitrating its own disputed verdict.

### Provider-specific thinking effort and live interface labels

- **Validated provider capabilities:** Executor, Advisor, Fallback Advisor, Arbitrator, and Summarizer thinking levels are configured independently in both the `/auto` TUI profile editor and CLI (`--thinking`, `--advisor-thinking`, `--advisor-fallback-thinking`, `--arbitrator-thinking`). GoshCoder validates levels against each model's actual catalog `thinkingLevelMap` (supporting Muse `max` on `muse-ember-1.1` and `muse-wonder-full-1.0`, `xhigh` on `codex-cli/default` and `openrouter/~google/gemini-neon-latest`, `high`..`max` on `claude-code/opus`, and `off -> none` on `openrouter/anthropic/claude-haiku-5.5`), rejects unsupported values and unknown CLI flags cleanly, and explicitly reports requested vs. effective thinking effort if clamped.
- **Synchronized live labels:** Session headers, Engineering Team sidebar, `/status`, `/auto status`, Auto Mode panel, and transition notices stay synchronized across every transition (`Stage 1`, `Stage 2`, `Hardening`, `Implementation`, `Specialist`, `Paused`, `Resume`, rotations, and compaction) while leaving archived historical session names untouched.

### Pausing, resuming, and manual overrides

Human control always takes precedence:

```text
/auto pause taking a look at diff       # freeze automatic transitions (preserves pre-pause phase)
/auto resume                            # restore pre-pause phase (or recover verified 2.3.2 hardening)
/auto profile reapply [--resume]        # safely apply updated profile assignments without losing state
/auto reload-profile [--resume]         # alias for /auto profile reapply
/auto resume --reapply-profile          # validate/reapply updated profile and resume in one step
/auto override specialist               # pin profile "specialist" over Jev
/auto override phase:hardening          # pin lifecycle phase explicitly
/auto override clear                    # return selection to policy + Jev
/auto audit status                      # inspect active audit state, findings, and next scheduled audit
/auto audit recover                     # return an unvalidated 2.3.1 audit transition to Stage 2
/auto audit submit <file.json>          # register a validated structured audit result
/sidebar expanded | compact | focus | overlay  # inspect the Engineering Team & Provider Usage sidebar
/auto off                               # immediate return to Manual Mode
```

Press `Esc` (fullscreen) or `Ctrl+C` (line mode / CLI) to cancel an active classification, rate-limit backoff wait, summarization, consultation, arbitration, or model turn immediately while preserving transcripts and persisted state.

---

## 4. Recovery and Troubleshooting

### 4.0 Recovering an existing GoshDOS `2.3.5` session stuck in Hardening under the `audit` profile (`2.3.6`)

If your existing GoshDOS `2.3.5` mission transitioned from Independent Audit Stage 2 into `Hardening` while retaining the `audit` engineering profile (for example `phase: hardening`, `activeProfile: audit`, Stage 2 `audit-1-5` completed with `10` confirmed / `5` blocking findings and Stage 2 approval `#6`, existing corrective commits already applied, outstanding mandatory hardening review after Opus advisor timeouts, pending `/auto override hardening`, stale approval banner, Ralph suspended at iteration `10/50`, and `$9.53491` known metered spend):

- **Do NOT delete your session, `.ralph/`, or `~/.goshcoder/agent/auto/state-*.json`.**
- **Do NOT reset the mission, manually edit JSON files, or recreate your engineering profiles.**
- **Do NOT repeat Stage 1, Stage 2, or already-verified corrective implementation.**

Run these exact PowerShell commands from your GoshDOS repository directory:

```powershell
# 1. Upgrade GoshCoder to the final 2.3.6 build from GitHub main (source build;
#    preserves ~/.goshcoder/agent/, all 6 engineering profiles, auth pins,
#    budgets, .ralph/, and GoshDOS session state).
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1))) -FromSource
goshcoder --version

# 2. Inspect your preserved GoshDOS state (read-only; never mutates state):
#    Confirms Hardening/audit mismatch detection, preserved Stage 1 & Stage 2
#    findings/approval #6, corrective commits, $9.53491 metered spend,
#    Ralph paused at iter 10/50, and honest decision authority labels
#    (#18/#19 conf=policy, #20 conf=override).
cd C:\Users\Gosh\goshdos
goshcoder auto status
goshcoder auto audit status

# 3. Reconcile the mismatched profile atomically before opening the TUI:
#    - Atomically applies the configured `hardening` team (Opus 5.5 High
#      executor + Astra 6.3 XHigh advisor + Wonder Full Max arbitrator)
#      with workspace-write permissions and a structured fresh-session handover
#    - Clears any poisoned pre-implementation review marker (e.g. consult #7
#      recorded at 0 changes) without discarding valid Stage 2 approval #6
#    - Preserves all 5 unique audit cycles, Stage 1/2 evidence, corrective Git
#      commits, $9.53491 spend, and Ralph suspended at iteration 10/50
#    - Does NOT restart Stage 1, Stage 2, or repeat completed implementation
goshcoder auto resume

# 4. Clear the temporary `hardening` profile override once `hardening` is active
#    so normal policy governs the deterministic return to `sustained` once
#    hardening verification and mandatory review pass:
goshcoder auto override clear

# 5. Reopen GoshDOS interactively — 2.3.6 automatically restores Full Auto
#    (even if your global default is Assisted Auto), displays `Ralph — Suspended
#    (iter 10/50)` accurately in the sidebar, completes only the remaining
#    verification/mandatory hardening review (using Astra 6.3 XHigh as advisor),
#    and returns deterministically to `sustained` resuming `goshdos-next` at
#    iteration 10/50:
goshcoder -continue
```

> **In-chat alternative:** If you run `goshcoder -continue` directly after upgrading to `2.3.6`, startup reconciliation detects and applies the `hardening` profile atomically at the safe boundary; you can then run `/auto override clear` inside chat so the temporary hardening override does not hold after hardening completes. If all blocking findings, verification evidence, and mandatory hardening review are already satisfied, `2.3.6` transitions directly into `sustained` and resumes `goshdos-next` at iteration `10/50` without repeating hardening.

### 4.1 Recovering an existing GoshDOS `2.3.4` session after completed Stage 1 (`2.3.5`)

If your existing GoshDOS `2.3.4` session completed Independent Audit Stage 1 on Astra (`codex-cli/default` -> `gpt-6.3-astra`) via MCP relay (for example `audit-1-5`, Stage `1`, `completed-with-confirmed-findings`, `7` confirmed + `1` suspected, `9` total open / `4` blocking, `requiresHardening=true`, `advisor_reviewed=false`, `$9.53484` known task spend, `5` unique audit cycles, `1` archived Neon attempt, last decision `#17: independent-audit-stage-1 -> independent-audit-stage-1 (94%)`) and stayed idle in Stage 1 or repeated Stage 1 on `/auto resume`:

- **Do NOT delete your session, `.ralph/`, or `~/.goshcoder/agent/auto/state-*.json`.**
- **Do NOT reset the mission, manually edit JSON files, or rerun your engineering profile setup script.**

Run these exact PowerShell commands from your GoshDOS repository directory:

```powershell
# 1. Upgrade GoshCoder to the latest 2.3.5 build from GitHub main (source build;
#    preserves ~/.goshcoder/agent/, profiles, auth pins, budgets, and GoshDOS state).
#    Note: `-FromSource` builds current `main` (2.3.5-dev+<sha>); without `-FromSource`,
#    install.ps1 installs the latest published GitHub release archive.
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1))) -FromSource
goshcoder --version

# 2. Inspect your preserved GoshDOS state (read-only; never mutates state):
#    Confirms `audit-1-5` Stage 1 findings, $9.53484 task spend, Astra/Opus/Wonder
#    assignments, auth pins, and surfaces the Stage 1 recovery notice.
cd C:\path\to\GoshDOS
goshcoder auto status
goshcoder auto audit status

# 3. Reopen GoshDOS interactively — in 2.3.5, `goshcoder -continue` automatically
#    reconciles the completed unpaused Stage 1 audit on startup without repeating Stage 1:
#    - Preserves `audit-1-5`, all 7 confirmed + 1 suspected findings, 9 open / 4 blocking,
#      archived Neon attempt, 5 unique cycles, and $9.53484 metered spend
#    - Automatically initiates the missing audit-specific Opus Stage 1 review
#      (never fabricates approval and never accepts an unrelated general `proceed`)
#    - Deterministically transitions into Stage 2 reconciliation (overriding Jev 94% retention)
#    - Continues autonomously through Stage 2 -> Hardening -> Sustained + Ralph restoration
goshcoder -continue
```

> **Alternative step 3 (explicit resume from CLI or inside chat):** If your session was paused (or you prefer advancing Stage 1 -> Stage 2 from the shell before opening the TUI), run `goshcoder auto resume` followed by `goshcoder -continue` — or type `/auto resume` inside the TUI. Both paths execute the exact same reconciliation engine and never re-dispatch completed Stage 1 work.

### 4.2 Safely replacing Gemini Neon with Astra (`codex-cli/default`) in an existing GoshDOS session (`2.3.4`)

If you already updated your global engineering profiles from OpenRouter Gemini Neon to `codex-cli/default` (`XHigh`, authenticated via ChatGPT and configured for `gpt-6.3-astra`), while your existing GoshDOS session is still paused in an interrupted audit on Gemini Neon, **do not delete your GoshDOS session, `.ralph/`, or `~/.goshcoder/agent/auto/state-*.json`**. Run these exact PowerShell commands from your GoshDOS repository directory after upgrading to `2.3.4`:

```powershell
# 1. Upgrade GoshCoder to 2.3.4 directly from GitHub main (preserves ~/.goshcoder/agent/ and GoshDOS state)
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1))) -FromSource
goshcoder --version

# 2. Confirm Codex CLI is configured for Astra with XHigh reasoning and ChatGPT sign-in
#    (checks your existing ~/.codex/config.toml and global profiles without modifying them)
goshcoder providers
goshcoder auto profiles list

# 3. Inspect your existing GoshDOS mission state (read-only; never mutates or pauses state):
#    - Resolves `codex-cli/default` -> `Astra 6.3 (gpt-6.3-astra)`
#    - Surfaces the configured-vs-persisted Neon drift notice and next scheduled audit
cd C:\path\to\GoshDOS
goshcoder auto status

# 4. Safely reapply the updated profile to the existing paused mission:
#    - Validates Codex CLI binary, auth, model (`gpt-6.3-astra`), and XHigh capability FIRST
#      (refuses to switch on any validation error; NEVER silently falls back to Neon/OpenRouter)
#    - Non-destructively archives the incomplete Gemini Neon audit session & evidence
#    - Opens a fresh isolated Independent Audit Stage 1 session on Astra 6.3
#    - Preserves all metered spend ($8.42+), budgets, findings, consultations, Git state,
#      Ralph iteration count, and unique audit cycle count (no double-counting)
goshcoder auto profile reapply --resume

# 5. Reopen GoshDOS interactively — `-continue` now restores Full Auto automatically
#    (so structured audit registration, advisor review, and Ralph resume stay active):
goshcoder -continue
```

> **In-chat alternative:** If you open `goshcoder -continue` before running step 4, GoshCoder detects the active-audit profile drift at startup, keeps the mission safely paused (without mixing Neon and Astra or falling back to OpenRouter), and prompts you to run `/auto profile reapply --resume` inside the TUI.

### 4.3 Recovering an existing GoshDOS `2.3.2` hardening session

If you have an active `2.3.2` workspace session that either:
1. **Paused after completing verified hardening** due to Jev low confidence (e.g., `Lifecycle: Paused`, `activeProfile: hardening`, `0` open blocking findings, `2` non-blocking open findings, `advisor_reviewed=true`, structured hardening resolution submitted, `last decision #8: paused -> hardening`, `52% / 85%`, `paused-low-confidence`), **or**
2. **Stopped at `Ready` with unfinished hardening or background verification** after a `57% / 70%` retained checkpoint,

**do not delete your session or `~/.goshcoder/agent/auto/state-*.json`**. Upgrading preserves `audit-recovered-1-1`, all 9 findings, consultation history, budgets, commits, and suspended Ralph iteration counts:

```powershell
# 1. Inspect persisted state and recovery eligibility (safe, read-only)
goshcoder auto status
goshcoder auto audit status

# 2A. If all blocking findings are resolved & verified (`Recovery available:` shown):
#     Deterministically completes Hardening -> sustained (`Implementation`) and
#     resumes your suspended Ralph mission at its exact prior iteration WITHOUT
#     repeating completed hardening work!
goshcoder auto resume

# 2B. Or reopen interactively and resume inside the TUI:
goshcoder -continue -auto=full
#     Inside chat, run `/auto resume` (or continue verification if blocking findings remain open).
```

> **Guarantee:** GoshCoder never invents passing test results, never marks unresolved blocking findings closed without evidence, never duplicates existing background jobs, and never restarts the mission unless you explicitly ask it to.

### 4.4 Recovering an existing GoshDOS `2.3.1` session

If you are upgrading directly from `2.3.1` where an independent audit transitioned to `Implementation` (`sustained`) without a validated structured audit result, `2.3.4` retains the full non-destructive recovery path:

```powershell
goshcoder auto status
goshcoder auto audit status
goshcoder auto audit recover
goshcoder auto audit submit .\goshdos-audit-result.json
# or interactively: goshcoder -continue -auto=full  ->  /auto resume
```

### 4.5 Troubleshooting matrix

| Symptom | What GoshCoder Does Automatically | What You Should Do |
| --- | --- | --- |
| **Hardening stayed on the `audit` profile in `2.3.5` (or `/auto override hardening` stayed pending)** | `2.3.6` commits lifecycle phase + effective profile + permissions + fresh external session atomically, validates profile/phase compatibility, reconciles mismatched `2.3.5` sessions safely without repeating audits or completed commits, and clears stale pre-implementation review markers. | Upgrade to `2.3.6` via `install.ps1 -FromSource`, run `goshcoder auto resume`, clear the temporary override with `goshcoder auto override clear`, and reopen with `goshcoder -continue`. |
| **Native Windows Codex rejected MCP orchestration tools (`approval policy is never`)** | `2.3.6` sets read-only MCP tool annotations and selective per-tool `mcp_servers.goshcoder.tools.<name>.approval_mode = "approve"` on the trusted GoshCoder relay while keeping `sandboxPolicy: readOnly`. If a provider still blocks MCP tools, fenced JSON fallback (`goshcoder-audit-result-v1`) + host-managed advisor review proceeds automatically. | Verified live on Windows `codex.exe 0.177.4`. No broad shell/filesystem approvals are required; keep `readOnly` audit mode intact. |
| **Advisor timed out (`180s`) during mandatory hardening/audit review** | `2.3.6` isolates per-profile `advisorTimeoutSeconds`/`advisorRetries`/`allowArbitratorAsSubstituteAdvisor`, never treats timeouts as `proceed` or lifts a feature freeze, suppresses identical repeat loops for 60 s, and invokes an explicitly authorized substitute advisor only while barring self-review and self-arbitration. | Check `goshcoder auto profiles list` for per-profile timeout and substitution settings; opt in to `--allow-arbitrator-substitute` or raise `advisorTimeoutSeconds` on the specific profile if desired. |
| **Resuming an active Full Auto mission entered Assisted Auto** | `2.3.6` restores the mission's persisted `lastEffectiveMode` (`Full Auto`) on `-continue` / `-resume` even when global `auto.json` defaults to `Assisted Auto`, while respecting explicit `-auto=manual`. | Run `goshcoder -continue` to resume in Full Auto, or pass `-auto=manual` intentionally when you want manual inspection. |
| **Bottom activity bar stuck on `Awaiting transition approval` or tools stuck on `running…`** | `2.3.6` clears `WaitingForUserApproval` whenever a pending transition is approved, rejected, superseded, or cleared, and correlates parallel/long-ID external tool calls and compaction into terminal `completed`/`failed`/`cancelled`/`unknown` states. | Upgrade to `2.3.6`; no manual reset required. |
| **Compact sidebar showed `Ralph — Inactive` while CLI reported `paused (iter 10/50)`** | `2.3.6` drives the compact Ralph sidebar card directly from authoritative `RalphLifecycleStatus`, displaying `Suspended · iter 10/50` while paused and resuming that exact mission iteration on return to `sustained`. | Verify with `goshcoder auto status` or compact sidebar; do not delete `.ralph/`. |
| **Completed Stage 1 (`audit-1-5`) stayed idle in `2.3.4` or `/auto resume` repeated Stage 1** | `2.3.5` reconciles persisted audit state before dispatching work, preserves Stage 1 findings/approvals, initiates missing audit-specific Opus review (rejecting unrelated general `proceed` verdicts), overrides inappropriate Jev Stage-1 retention deterministically, and advances exactly once to Stage 2. | Upgrade to `2.3.5` via `install.ps1 -FromSource` and run `goshcoder -continue` (or `goshcoder auto resume` / `/auto resume`). Never delete state or reset the mission. |
| **Latest advisor verdict shows `proceed` while audit shows `advisor_reviewed=false`** | `2.3.5` binds mandatory audit reviews to `(auditId, stage, resultRevision, contentHash, reviewPurpose)` so unrelated engineering `proceed` verdicts cannot bypass audit review, and Full Auto automatically initiates the required audit-specific review. | Inspect `/auto audit status` or Expanded sidebar (`F2`) for `Stage state` and `Unmet prerequisite`; in Full Auto, GoshCoder resolves the missing review automatically. |
| **Updated global profiles (e.g. Neon -> `codex-cli/default`) disagree with paused session** | `2.3.4`+ detects configured-vs-runtime profile drift in both `goshcoder auto status` and TUI startup, preserves already-completed Stage 1 results (`2.3.5`), pauses incomplete active audits to preserve audit independence, and never silently falls back to the previous provider or metered API. | Run `goshcoder auto profile reapply --resume` (or `/auto profile reapply --resume` in chat) to validate Codex/Astra, archive incomplete Neon evidence (if incomplete) or keep completed Stage 1, and continue cleanly preserving all budgets, findings, and Ralph progress. |
| **Coding agent displays `Unverified model` or configured identity only** | When a coding agent does not expose a model in its non-secret config or live protocol metadata, GoshCoder never hardcodes or guesses the model version. | Confirm the agent's config (`~/.codex/config.toml` or `~/.claude/settings.json`); once the first turn starts, verified runtime metadata updates the card automatically. |
| **Provider Usage shows `Allowance unavailable` or `(stale)`** | Official mechanisms vary by provider (Claude Code is passive; ACP requires `agentCapabilities.quota`; snapshots >5 min old are labeled stale with age). Missing quota is never shown as `0%`. | Normal for providers without official quota polling; check the vendor CLI directly if needed. OpenRouter key balance refreshes automatically off-thread every 5 minutes. |
| **Provider Usage shows `Task budget` vs. `Provider key` with different numbers** | GoshCoder strictly separates your configured `$100` task limit from known metered spend, session spend, unknown/unpriced calls, and official OpenRouter `GET /api/v1/key` credit limits. | Treat `Task budget` as GoshCoder's local spending guardrail and `Provider key` (in `F2` Expanded view) as OpenRouter's key metadata. |
| **Temporary provider HTTP `429` / rate limit during a long run** | `2.3.4` applies `rateLimitRecovery` bounded exponential backoff (honoring `Retry-After` headers with visible countdowns), cancels cleanly on `Esc`, continues on the same provider once cleared, and never silently falls back to metered billing. | Wait for countdown or tune `rateLimitRecovery.*` via `/auto set`; press `Esc` to cancel immediately. |
| **Audits triggering too frequently in an older session** | `2.3.4` resets periodic timers, Ralph iteration checkpoints, dev turn counters, and baseline Git commit on both audit and hardening completion, deduplicates milestone/release triggers, ignores docs-only commits, enforces minimum dev cooldowns, and displays `NextAuditSchedule` in `/auto status`. | Inspect `Next scheduled audit` in `goshcoder auto status`; adjust `audit.everyNRalphIterations`, `audit.everyNMinutes`, or `audit.minDevelopment*` if desired without disabling audits. |
| **Hardening paused in `2.3.2` with `paused-low-confidence` despite 0 blocking findings** | Detects that all mandatory hardening criteria are already satisfied and displays `Recovery available` in `goshcoder auto status`. | Run `goshcoder auto resume` (or `/auto resume` in chat) to complete the deterministic return to `sustained` and resume Ralph without repeating hardening. |
| **Hardening paused: `3 consecutive continuation turns with no observable progress`** | Prevents runaway autonomous loops when an executor stops making file, test, finding, or background-job progress while blocking findings remain open. | Inspect remaining requirements in `/auto status`, provide guidance or fix the blocker, and run `/auto resume` (which resets the continuation counter cleanly). |
| **Background job marked `UnmonitoredExternal` or `Lost`** | External CLIs that do not expose child PIDs/exit events (e.g., Claude Code `run_in_background`) are explicitly flagged `UnmonitoredExternal`; dead PIDs after restart are marked `Lost` / `Unconfirmed` rather than assumed passed. | Inspect the job's log output and run a confirming verification check so fresh evidence is recorded before resolving findings. |
| **Audit paused: `result-unavailable` or `result-malformed`** | Preserves the auditor's original narrative excerpt, runs up to 2 bounded clarification attempts, refuses to declare the audit clean, and pauses in the `audit` profile. | Inspect `goshcoder auto audit status`, submit a valid JSON via `/auto audit submit <file.json>`, or `/auto resume` to let the auditor call `submit_audit_result`. |
| **Mandatory review limit exhausted (`maxRevisionRounds`)** | Enforces configured revision bounds across mandatory audit and hardening reviews; invokes the independent arbitrator only on genuine technical deadlocks when authorized and pauses explicitly otherwise. | Inspect `/advisor history` (full feedback is preserved) and either resolve the open objection or guide the executor before resuming. |
| **External `goshcoder auto status` shows `PERSISTED workspace state`** | No active live `goshcoder` process PID is currently attached to the workspace; displays both the persisted workspace state and global configured default truthfully without mutating state. | Start `goshcoder -continue` (restores active Auto Mode automatically) or `goshcoder -continue -auto=full`; once running, external `goshcoder auto status` reports `Status source: LIVE session`. |
| **Audit paused: `paused-low-confidence`** | Rejects discretionary low-confidence transitions (`< confidenceThreshold` or `< highImpactConfidenceThreshold`) and logs Jev confidence honestly (`unavailable` if missing, never `0%`). | Inspect `/auto explain`, review the current phase, and run `/auto resume` or `/auto override <profile>` once confirmed. |
| **Hardening unavailable / over budget / billing mismatch** | Pauses safely with blocking findings intact; **never** falls back to sustained feature development. | Fix the hardening profile (`goshcoder auto profiles list`), adjust the explicit budget cap, or authorize fallback billing intentionally before resuming. |
| **Primary Advisor timed out or unavailable** | By default pauses safely; if `--advisor-retry-timeout` is enabled retries boundedly; if `--advisor-fallback` or `--allow-arbitrator-substitute` is explicitly authorized, completes the consultation temporarily (preserving Step 1 of two-step reviews) and returns to primary next turn. | Check advisor provider/CLI health (`goshcoder providers`) or enable opt-in fallback/substitution explicitly in profile settings. |
| **Jev HTTP 401 / 403** | Fails immediately without retrying; applies `decision.onFailure` (`retain-current`, `conservative-fallback`, or `pause`). | Check `TYPESAFE_API_KEY` or `OPENROUTER_API_KEY` (`goshcoder auth list` / `goshcoder providers`), then run `goshcoder auto test`. |
| **Jev HTTP 429 / 500 / 503 / 529 or timeout** | Retries boundedly up to `decision.maxRetries` (honoring `Retry-After`), never follows HTTP redirects, then applies `decision.onFailure` (while deterministic validated hardening completion still proceeds independently). | If persistent, switch to `/auto pause` or `/auto off`; work continues uninterrupted in Manual Mode. |
| **Summarizer timeout, 5xx, malformed JSON, or contradiction** | Rejects extra/invalid JSON keys and contradictory claims. Applies `summarizer.onFailure`: `authoritative-state-only` continues safely using Rust's verbatim `AuthoritativeState`; `pause` pauses for you; `abort-transition` cancels the rotation. | Verify summarizer model and credentials with `goshcoder auto test`; set `summarizer.onFailure` to `"authoritative-state-only"` for unattended runs. |
| **Budget exhausted (any of the 8 ledgers)** | Enforces exact call/token/USD ceilings (including explicit `0` caps). Applies `budgets.onExhausted` (`pause` or `apply-authorized-fallback`). Budgets never reset across session rotations or restarts. | Inspect `/auto status`, `PROVIDER USAGE`, or the Expanded sidebar (`F2`) to see which ledger hit its limit; raise the cap intentionally or start a new task with `/auto reset state`. |
| **Process crash or `SIGTERM` mid-transition** | Write-ahead journal (`inFlightTx`) rolls back pre-archive interruptions or completes post-archive adoption on `-continue`, preserving confirmed findings and reconciling background jobs safely. | Simply restart with `goshcoder -continue`. Inspect `/auto history` to verify the `crash-recovery` entry. |
| **Untrusted project `.goshcoder/auto.json`** | Ignored completely until trusted; cannot enable Full Auto or weaken global limits. | Inspect `.goshcoder/auto.json` first, then run `/trust` (or `goshcoder trust`) if you approve it. |

---

## 5. Tiered AI Engineering Methodology

GoshCoder Auto Mode implements the practical mechanics of **Tiered AI Engineering** without locking you into any specific vendor or model family:

1. **Right-size orchestration to task complexity:** Simple questions and isolated edits (`L1–L2`) run directly on a fast, inexpensive model with no Ralph loop, no advisor turns, and `Continue` context. Orchestration scales up only when task complexity, risk, or duration warrants it.
2. **Affordable sustained implementation:** Long multi-hour coding runs execute on a cost-effective or subscription-backed sustained executor paired with Ralph iterative progress tracking.
3. **Independent technical oversight with complete feedback:** An independent Advisor reviews architecture, risky commands, repeated failures, independent audits, and finished work using fresh verified evidence, delivering complete actionable objections within bounded revision cycles.
4. **Dormant arbitration (separate from substitution):** The Independent Arbitrator stays strictly dormant during ordinary coding and productive revisions, intervening read-only only when a genuine technical deadlock exhausts `maxRevisionRounds`, and is barred from arbitrating any verdict it produced while acting as an opt-in temporary substitute advisor.
5. **Bounded specialist escalation:** Only genuine repeated stalls (distinct from slow builds, long tests, or provider outages) trigger bounded escalation to a stronger specialist profile, returning automatically once resolved.
6. **Isolated premium-model audits, autonomous hardening, anti-loop scheduling & deterministic completion:** At genuine milestone or periodic intervals (with post-hardening timer/Ralph resets, milestone deduplication, and minimum development cooldowns), a fresh-session auditor evaluates the codebase without inheriting prior executor narrative (Stage 1), reconciles claims against evidence and submits a validated structured result (Stage 2), passes mandatory audit-phase advisor review, deterministically enters feature-freeze hardening (`Hardening`) whenever blocking defects exist, continues autonomously across multi-turn fixes and background verification while Ralph stays suspended, and returns deterministically to sustained development and Ralph resumption once every mandatory verification criterion is satisfied.
7. **Cheap independent context summarization:** Context hygiene uses an inexpensive, tool-less summarizer producing structured `HandoverV1` handovers anchored by Rust's verbatim `AuthoritativeState` — preserving continuity while preventing unbounded context bloat.
8. **Full team & resource observability with human governance:** Every configured engineering role displays its actual active AI model in the Engineering Team sidebar, while `PROVIDER USAGE` surfaces subscription allowances, reset countdowns, per-model metered spend, and configured task budgets separately — with safe in-mission profile reassignment (`/auto profile reapply`), pinned credentials/billing, and instant non-blocking overrides (`/auto pause`, `/auto override`, `/auto off`, `Esc`).

---

## 6. Reproducible Live Evaluation & Workstation Verification (`2.3.6`)

> **Verification honesty — distinguishing live, mixed, and simulated verification:** In **`2.3.6`**, GoshCoder was verified directly on the target Windows workstation using the real installed subscription-backed coding CLIs in a disposable Git repository with isolated `GOSHCODER_AGENT_DIR` and stripped API keys (`$0.00` metered API spend):
> - **Fully live workstation providers:** Native Windows **Codex CLI `0.177.4`** (`codex.exe`, Astra 6.3 XHigh, ChatGPT subscription), **Claude Code `2.1.302`** (`claude.exe`, Opus 5.5 High/XHigh, Claude subscription), and **Muse Code `1.4.28`** (`muse.cmd`, Ember 1.1 Max + Wonder Full 1.0 Max, Muse subscription) executed a complete 24-step autonomous engineering lifecycle (`Sustained [Ember]` -> `Audit Stage 1 [Codex Astra readOnly via live mcp-relay + Claude Opus XHigh review]` -> `Audit Stage 2 [Codex Astra via live mcp-relay + Claude Opus review + Muse Wonder Full arbitration]` -> atomic `Hardening [Claude Opus High workspace-write fixing RingBuffer.drain() + live resolve_audit_findings + Codex Astra XHigh review]` -> atomic `Sustained [Muse Ember 1.1 Max resuming Ralph iter 2/20 -> 3/20 and implementing RingBuffer.peek() with 15/15 passing unit tests, 0 duplicate audits, 0 manual overrides, 0 orphaned processes]`), plus standalone live Codex `0.177.4` read-only negative control, Codex `0.177.4` `thread/compact/start` context compaction, and standalone Muse Wonder Full 1.0 Max verification.
> - **Mixed live/fixture verification:** The live workstation E2E used a loopback `127.0.0.1` HTTP fixture for TypeSafe Jev checkpoints and Haiku handover summaries (preventing unnecessary metered API spend), and a deterministic HTTP `503` primary advisor stub paired with **real live Claude Code `2.1.302` (`Opus High`) + real live Muse Code `1.4.28` (`Wonder Full 1.0 Max`)** to prove authorized substitute-advisor failover (`dt=113.2s`, `$0.00` metered spend, self-arbitration bar enforced).
> - **Fully simulated verification:** Automated unit/integration suites (`1,318` passing tests across standard and hermetic runs, `3` unchanged ignored, including the 43-scenario compiled-binary `tests/runtime_integration_v236.rs` suite verified to fail `8/10` on the unmodified `2.3.5` binary and pass `10/10` on `2.3.6`), the 16-target compiled-binary stress campaign (`102.71 s`, `verdict=PASS`, `1,308` reconciliations, `105` complete cycles, `210` atomic profile transitions, `52` authorized substitutions, `52` unauthorized rejections, `104` parallel tool correlations, `0` anomalies, `0` orphans), and the uninterrupted **121.2-minute (`7,271.88 s`) final `2.3.6` release-binary soak** (`verdict=PASS`, `718` samples, `30.23 MB` median / `31.02 MB` max RSS, `0.2%` median / `0.6%` max CPU, `234` complete cycles, `468` atomic transitions, `117` advisor recoveries, `78` HTTP `429` recoveries, `0.0` USD drift across `$1.209000`, `0` anomalies, `0` orphans) use deterministic loopback HTTP fixtures and stand-in agent bridges. Live TypeSafe Jev / OpenRouter Decisions classification accuracy and live OpenRouter credit balance polling remain user-verified via Section 6.2.

### 6.1 Live-Provider Acceptance Checklist (`2.3.6`)

1. **Provider Usage & subscription allowance accuracy:** Open `goshcoder` with your live Muse Code, Claude Code, Codex, and OpenRouter setup. Confirm `PROVIDER USAGE` appears beneath Lifecycle in tall terminals (`160×50`, `200×60`), deduplicates Muse models (`Ember` + `Wonder Full`) and Claude `Opus` roles, displays live locally ticking reset countdowns, and reports `Allowance unavailable` honestly where an agent does not expose quota.
2. **Model-first Engineering Team cards:** Verify that `codex-cli/default` resolves to your actual Codex model (`Astra 6.3` / `gpt-6.3-astra`) above `Codex CLI · ChatGPT subscription` with `XHIGH`, `Opus 5.5` renders above `Claude Code · Subscription`, and `Wonder Full 1.0` renders above `Muse Code · Subscription` — with zero displaced roles at `100×30`, `120×40`, and `80×24` (`F4`).
3. **Metered API aggregation & OpenRouter key balance separation:** In `F2` Expanded view, confirm OpenRouter per-model spend (`Neon`, `Haiku`, `Jev`) matches task totals without double-counting, configured `$100` task budget stays visually distinct from OpenRouter `GET /api/v1/key` remaining credit, and unknown costs (if any) are flagged honestly.
4. **Safe GoshDOS Neon-to-Astra reassignment (if applicable):** Run Section 4.1 (`goshcoder auto status` -> `goshcoder auto profile reapply --resume` -> `goshcoder -continue`) and confirm Codex Astra takes over a fresh isolated Stage 1 session with zero OpenRouter Neon calls, `$8.42+` spend/findings/Ralph iterations preserved, and Full Auto restored automatically.
5. **Anti-audit-loop scheduling & Ralph resumption:** After clean audit or hardening completion, inspect `goshcoder auto status` to verify `Next scheduled audit` reset its timer and Ralph iteration checkpoint, confirm Ralph resumed active at its preserved iteration, and confirm docs-only or routine early commits do not immediately re-trigger an audit.
6. **Configurable rate-limit recovery:** If a provider returns HTTP `429`, verify live countdown display, `Esc` responsiveness, automatic continuation on the same provider after backoff, and zero silent fallback to metered APIs.
7. **Decision-engine & summarizer connectivity:** Run `goshcoder auto test` against live OpenRouter Decisions (`typesafe/jev-1.14-*`) or TypeSafe Direct and Haiku `5.5` (`thinking: off`). Confirm `OK` with real latency and zero auth errors.
8. **Non-blocking responsiveness while waiting:** Send a prompt in Full Auto and press `F2` / `F3` / arrow keys while Jev, the executor, or the advisor is thinking/waiting. Confirm the UI responds immediately, elapsed timers tick smoothly, and `Esc` cancels cleanly without pausing Auto Mode.
9. **External live CLI status:** While a Full Auto TUI session is open, run `goshcoder auto status` in a separate PowerShell/terminal window and confirm it reports `Status source: LIVE session` with resolved model identities, active profile, and team (never mutating persisted state).
10. **Autonomous hardening continuation & deterministic completion:** Confirm partial hardening turns continue autonomously while Ralph is suspended, and resolving all blocking findings with fresh passing tests + required advisor `proceed` returns deterministically to `sustained` even if Jev is uncertain or temporarily unavailable.
11. **Background verification monitoring:** Launch a multi-minute detached test (e.g., QEMU suite) via native `bash` or Muse Code; verify it appears in the Background section, continues after completion, and note that Claude Code `run_in_background` jobs display explicitly as `UnmonitoredExternal`.
12. **Complete mandatory advisor feedback & bounded revisions:** Trigger a mandatory audit or hardening `revise` verdict and confirm the executor receives the complete objection list (no 240-byte truncation) and stops cleanly if `maxRevisionRounds` is exhausted.

### 6.2 Reproducible Live Jev Classification Quality Evaluation

The deterministic rubric corpus in `src/auto_lifecycle.rs` (`engineering_task_rubric_corpus_105_scenarios_across_20_categories`) validates Rust's policy/rubric engine deterministically, **not** live Jev model accuracy. To evaluate live Jev model classification quality against your own rubric:

```sh
while IFS= read -r prompt; do
  echo "=== $prompt ==="
  goshcoder auto test "$prompt"
done < your-corpus.txt | tee live-jev-eval.log
```

Compare live category, complexity, risk, confidence, and profile recommendations against your expected rubric table and tune `rubric.*` and `decision.confidenceThreshold` before leaving Full Auto unattended.

---

## 7. GoshDOS Orchestration Readiness Assessment

> **Scope clarification:** This assessment evaluates **GoshCoder `2.3.6` Auto Mode's suitability for orchestrating GoshDOS development** on Linux/macOS/Windows developer workstations. Porting GoshCoder itself to run natively inside GoshDOS is a separate future effort and is out of scope here.

| GoshDOS Workload Requirement | `2.3.6` Status | Verified Evidence & Remaining Considerations |
| --- | --- | --- |
| **Atomic lifecycle & profile transitions (Audit ↔ Hardening ↔ Sustained)** | **Verified LIVE + simulated** | Verified end-to-end on real native Windows Codex `0.177.4`, Claude Code `2.1.302`, and Muse Code `1.4.28` (`$0.00` metered spend, loopback Jev/Summarizer): Stage 2 -> Hardening atomically activated `hardening` (`Opus High` workspace-write + `Astra XHigh` advisor), and Hardening -> Sustained atomically activated `sustained` (`Ember 1.1 Max` + `Opus High` advisor + Ralph resumed at exact iter `2/20` -> `3/20`). Also verified across `105` stress cycles and `tests/runtime_integration_v236.rs` (43 scenarios). |
| **Native Windows Codex `0.177.4` read-only audit & selective MCP relay** | **Verified LIVE** | Verified directly on native Windows `codex.exe 0.177.4`: read-only sandbox blocks workspace writes while MCP read-only annotations + selective per-tool `mcp_servers.goshcoder.tools.<name>.approval_mode = "approve"` allow `submit_audit_result` and `consult_advisor` cleanly under `approvalPolicy: never` (fenced JSON fallback + host-managed review preserved as safety net); `thread/compact/start` compaction and clean child termination verified live. |
| **Non-destructive GoshDOS `2.3.5` Hardening/`audit` migration** | **Verified on exact sanitized fixture** | Exact sanitized copy of live GoshDOS `2.3.5` state (`audit-1-5`, 10 confirmed / 5 blocking, approval `#6`, poisoned consult `#7`, pending `hardening` override, Ralph `10/50`, `$9.53491` spend) failed on unmodified `2.3.5` and migrated cleanly on `2.3.6` (`auto resume`): atomically applied `hardening` team, cleared poisoned consult `#7`, preserved Stage 1/2 evidence/approval `#6`/commits/`$9.53491`/Ralph `10/50`, and restored mandatory post-fix review without repeating audits or implementation. |
| **Per-profile advisor timeout recovery & authorized substitution** | **Verified LIVE (mixed) + simulated** | Per-profile timeout/retry/substitution settings rebase cleanly without cross-profile bleed; mandatory gates never treat timeouts as `proceed`; 60 s unavailable cooldown suppresses duplicate loops; live mixed-mode probe verified real Claude Code `2.1.302` -> `503` primary stub -> real Muse Code `1.4.28` `Wonder Full 1.0 Max` authorized substitute (`113.2 s`, `$0.00` spend, self-arbitration barred). |
| **Full Auto restoration, accurate activity/tool/Ralph sidebar & honest confidence** | **Verified LIVE + simulated** | Resuming Full Auto restores Full Auto despite Assisted global default while respecting `-auto=manual`; consumed/rejected approvals immediately clear `WaitingForUserApproval`; >56-char parallel tool IDs correlate cleanly; Ralph sidebar displays `Suspended · iter 10/50` accurately; deterministic/override history entries render `policy` / `override` instead of `0%` or `100%`. |
| **Provider Usage, model-first cards, rate-limit recovery & background monitoring** | **Preserved & verified** | All `2.3.3`–`2.3.5` capabilities preserved intact across `1,318` passing ordinary & hermetic tests (`3` unchanged ignored), `102.71 s` stress campaign (`0` anomalies, `0` orphans), and uninterrupted **121.2-minute (`7,271.88 s`) compiled `2.3.6` release-binary soak** (`verdict=PASS`, `30.23 MB` median / `31.02 MB` max RSS, `0.2%` median / `0.6%` max CPU, `234` complete cycles, `468` atomic transitions, `0.0` USD drift, `0` anomalies, `0` leaked/orphaned children). |

### Remaining boundaries & provider limitations

1. **Live TypeSafe Jev / OpenRouter metered evaluation:** The `2.3.6` live workstation acceptance used real subscription-backed Codex `0.177.4`, Claude Code `2.1.302`, and Muse Code `1.4.28` (`$0.00` metered spend) paired with a loopback Jev/Summarizer server to avoid unnecessary API expenditure; live Jev classification accuracy against your rubric remains user-evaluated via Section 6.2.
2. **Claude Code `run_in_background` process visibility:** Claude Code's `stream-json` protocol does not expose OS PIDs or out-of-turn background exit events. GoshCoder explicitly labels these jobs `UnmonitoredExternal` and requires fresh verification output before completing hardening.
3. **Provider-specific MCP approval behavior:** Selective per-tool `mcp_servers.goshcoder.tools.<name>.approval_mode = "approve"` was verified live on native Windows `codex.exe 0.177.4`. Older Codex versions or third-party providers that do not honor per-tool MCP approval overrides automatically fall back to GoshCoder's structured fenced JSON submission (`goshcoder-audit-result-v1`) and host-managed mandatory advisor review.
4. **Recommended upgrade & recovery sequence for GoshDOS:** Follow Section 4.0 (`install.ps1 -FromSource` -> `goshcoder auto status` -> `goshcoder auto resume` -> `goshcoder auto override clear` -> `goshcoder -continue`) without deleting your existing GoshDOS session, `.ralph/`, or state JSON.

---

## 8. GoshCoder `2.4.0` — Configuration Wizard, Git Automation, Provider Failover & Mission Scope

> **Jev recommends discretionary engineering decisions. Rust enforces mandatory lifecycle and safety rules.**

GoshCoder `2.4.0` preserves the entire Tiered AI Engineering (TAIE) architecture and every `2.3.1`–`2.3.6` lifecycle guarantee (atomic profile transitions, read-only two-stage independent audits, mandatory feature-freeze hardening, bound advisor approvals, Ralph continuity, and billing isolation) while adding five production-grade governance capabilities:

### 8.1 Guided Setup Wizard, Capability Presets & Safe Migration from `2.3.x`

Launch `goshcoder setup` (or `--advanced`, `--project`, `--edit`, or `/setup` / `/settings` in chat) to configure teams interactively across 10 stages backed directly by `auto.json` (`version: 2`):

- **Capability-driven presets:** Single-agent development, Economical engineering, Tiered AI Engineering (TAIE), Balanced engineering, Maximum assurance, and Custom. Presets resolve against actually installed coding CLIs and configured API providers on your host — never hardcoding one vendor.
- **Migration from `2.3.x`:** Existing `v1` `auto.json` files load and upgrade non-destructively to `v2`, preserving every custom profile, rubric rule, budget, and unknown forward-compatible field. Every save, import, or rollback creates an atomic timestamped backup under `~/.goshcoder/agent/backups/` (or `<repo>/.goshcoder/backups/` for trusted project scope).
- **Zero-disruption deferred activation:** If you edit or import configuration while a turn or lifecycle transition is active, GoshCoder stages `pendingConfigActivation` and activates cleanly at the next safe checkpoint (or lets you cancel via `/config abort`) without resetting active Ralph loops, audit findings, bound advisor approvals, budgets, usage history, background verification jobs, or pending Git state.
- **Secret-free portable bundles:** `goshcoder config export` strips all credentials, tokens, and session secrets. `goshcoder config import` validates schema + catalog eligibility, previews a full diff (`--dry-run`), and **never** silently grants metered billing authorization, Git publication destinations, project trust, or mission scope authority.

### 8.2 Deterministic Automated Git Integration with the TAIE Lifecycle

Configure Git automation in Wizard Stage 6 or via `goshcoder git authorize`:

```sh
goshcoder git authorize --remote origin --branch dev/feature --allow-hardening-ff
goshcoder git status
goshcoder git checkpoint "feat: complete verified milestone"
goshcoder git publish --dry-run
goshcoder git publish
```

- **During Independent Audit:** Read-only audit restrictions stay strictly enforced; unverified source changes are never published.
- **During Hardening:** Corrective fixes are checkpointed locally on the active branch, require fresh passing verification and bound independent advisor approval before publication, fast-forward into the authorized destination branch only when `--allow-hardening-ff` was explicitly granted, and return to sustained development without redundant approval prompts.
- **During Sustained Development:** Verified milestones and Ralph iterations checkpoint and publish according to policy while preserving pre-existing dirty human files via content-fingerprinted provenance (`f:<sha256>` + Git blob hashes). Ambiguous file ownership pauses safely instead of staging user edits.
- **Failure & divergence resilience:** Secret scanning blocks leaked credentials before commit or push. Remote divergence never force-pushes or rewrites history — publication pauses with all local commits preserved. Interrupted pushes persist state so restart reconciliation avoids duplicate commits or false success reports.

### 8.3 Intelligent Subscription & Provider Failover

**Failover respects provider limits rather than bypassing them.** GoshCoder never scrapes undocumented quota endpoints, reuses stolen credentials, or silently crosses from a subscription CLI to a paid API key.

1. **Accurate availability classification:** Distinguishes confirmed subscription exhaustion, temporary HTTP `429` rate limiting (handled via bounded `Retry-After` backoff without switching teams), outages, expired/revoked authentication, unsupported models, provider model limits, network failures, and metered budget caps.
2. **Role & team failover across all 5 roles:** Supports temporary replacement for **Executor**, **Advisor**, **Arbitrator**, **Summarizer**, and **Decision Engine (Jev)** across all six profiles while keeping your configured profile immutable on disk.
3. **Jev recommendation + Rust validation:** Under `intelligent-recommendation` or `recommendation-with-approval`, Jev receives only bounded structured metadata (phase, active profile, failed role, failure class, eligible authorized candidates, required capabilities, budgets, independence constraints — never secrets or repository source dumps). Rust validates every recommendation against self-review bans, provider-family diversity, minimum audit capability, billing policy (`subscription-only` by default), and budgets before committing.
4. **No false arbitration & bound approvals:** An unavailable advisor triggers advisor replacement (or safe pause) — never arbitration, because a provider outage is not a genuine engineering disagreement. Existing advisor approvals remain bound to their exact `(auditId, stage, revision, contentHash, reviewerIdentity)` and are never transferred to a replacement model.
5. **Anti-flapping restoration:** Restores the original configured team at the next safe checkpoint (or after milestone / manually) once reset times and hold intervals (`antiFlappingMinHoldSeconds`) pass, without interrupting active tool calls or consultations.

### 8.4 Mission Scope & Roadmap Authorization (Resolving Multi-Phase Stalls)

In `2.3.6` production runs on GoshDOS (iteration `16/50`), completing one roadmap phase and beginning the next could trigger a scope ambiguity escalation because no authoritative workspace-level roadmap authorization existed outside conversational history. In `2.4.0`:

1. **Authorize once per roadmap:** Run `goshcoder scope authorize --roadmap ROADMAP.md --policy approved-roadmap-progression` (or `/scope authorize ROADMAP.md`). GoshCoder parses phases/objectives and pins exact SHA-256 and structural digests of each roadmap document into workspace state.
2. **Automatic progression across approved phases:** Moving from Phase 1 to Phase 2, fixing verification defects, completing required tests/docs, and continuing Ralph after hardening proceed automatically without re-asking the user or wasting Jev calls when deterministic conditions match.
3. **Genuine scope expansion remains gated:** Unrelated features, explicit exclusions, external services, budget increases, cross-repository edits, or material additions appended to `ROADMAP.md` (roadmap drift) pause with a structured `Mission Scope Decision Required` prompt offering `approve-action`, `approve-phase`, `approve-roadmap`, `reject`, and `pause` bound to `--request-id` / `--fingerprint`.
4. **Survives every lifecycle event:** Scope authorization and persisted user decisions survive Ralph iterations, context compaction, fresh sessions, profile transitions, independent audits, hardening cycles, provider failover, advisor replacement, and application restarts — and advisors receive the authorized scope record directly during consultations.

### 8.5 Recovery Procedures & Troubleshooting (`2.4.0`)

- **Pending configuration change won't activate or blocks edits:** Run `goshcoder config validate` and `/config abort` (or `/auto resume` after resolving any durability recovery fence) to unwind safely without losing mission state.
- **Mistaken configuration save or import:** Run `goshcoder config backups` and `goshcoder config rollback <backup-path> --yes` to atomically restore the previous verified configuration.
- **Git checkpoint paused for ambiguous ownership:** Run `goshcoder git status` to inspect modified files, commit or stash concurrent human edits separately, then re-run `/git checkpoint`.
- **Git publish paused for remote divergence:** Fetch and reconcile remote commits manually (`git fetch && git status`), then re-run `goshcoder git publish`. GoshCoder will never force-push over collaborator commits.
- **Temporary failover team active after provider reset:** Run `goshcoder failover status` to inspect active reason and reset window, and `goshcoder failover restore` (or `/failover restore`) to restore your configured team at a safe boundary.
- **Pending Mission Scope clarification or roadmap drift:** Run `goshcoder scope status` to inspect the pinned roadmap digest, drift summary, and `requestId`; decide with `goshcoder scope decide <approve-action|approve-phase|approve-roadmap|reject|pause> --request-id <id>`, or re-authorize an intentionally updated roadmap with `goshcoder scope authorize --roadmap ROADMAP.md`.

### 8.6 Reproducible Native Windows Live Verification (`2.4.0`)

GoshCoder `2.4.0` was verified directly on **native Windows 11 x86_64** (PowerShell 5.1 / ConPTY / NTFS) in isolated workspaces with spaces and Unicode paths (`Test Space Café 2.4\ringbuf-project`) and isolated `GOSHCODER_AGENT_DIR` (zero impact on production GoshDOS):

- **Genuine live providers tested:** Installed native Windows **Claude Code `2.1.302`** (`claude-code/sonnet` Phase 1 `114.80 s` + automatic roadmap progression to Phase 2 `133.00 s`, `7/7` unit tests passing), **Codex CLI `0.177.4`** (`codex-cli/default` independent advisor + standalone read-only audit `11.74 s`, `VERDICT: APPROVED`), **Muse Code `1.5.0`** (`muse-code/muse-ember-1.1` `113.81 s`), **OpenRouter Jev** (`~typesafe/jev-latest` connectivity + dry-run + live scope classification `4.70 s` + live `100%` genuine scope expansion detection `0.97 s`), and **OpenRouter metered replacement** (`openrouter/anthropic/claude-sonnet-5.5` `7.03 s`). *(Candid host limitation: `openrouter/google/gemini-4-neon` returned HTTP 404 on this workstation's OpenRouter account due to its `is_exclusive` BYOK routing policy.)*
- **Genuine ConPTY interactive wizard:** Verified across all 5 required terminal sizes (`80×24`, `100×30`, `120×40`, `160×50`, `200×60`), all 10 stages, searchable model picker, backward navigation, help modal, `--edit`, `--project`, and in-session `/setup`.
- **Genuine local Git & bare-remote publication:** Verified unauthorized publish rejection, secret-scan rejection, ambiguous-ownership pause, dirty human worktree preservation (`human_notes.txt`), unverified publish blocking, verified fast-forward push (`acd9028a9a36`), idempotent duplicate publish skip, and remote divergence safe pause preserving local `HEAD`.
- **Metered API expenditure:** Total live OpenRouter metered spend across the `2.4.0` development & acceptance session stayed well under `$0.05 USD` (ceiling: `$15.00 USD`).
