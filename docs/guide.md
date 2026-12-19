# GoshCoder Guide

This guide covers the details kept out of the short [README](../README.md):
how GoshCoder runs external coding agents, how the Advisor and Independent
Arbitrator work together for unattended Ralph loops, and what usage and
allowance metrics each agent reports.

For every flag, key, policy threshold, and security detail, see the
[Reference](reference.md) or the [Illustrated Handbook](handbook/index.html).

---

## Using the coding agents you already have

Subscriptions stay inside each vendor's own CLI. GoshCoder drives eleven
coding agents and shows their work, diffs, questions, and permission prompts in
one terminal interface — without ever seeing or storing their login tokens:

Claude Code (`claude-code`), Codex (`codex-cli`), Muse Code (`muse-code`),
GitHub Copilot CLI (`copilot-cli`), Grok Build (`grok-build`), Kimi Code CLI
(`kimi-cli`), Mistral Vibe (`mistral-vibe`), OpenCode (`opencode-cli`), Devin
(`devin-cli`), Kiro (`kiro-cli`), and Antigravity (`antigravity`).

```sh
goshcoder providers                # see which agents are installed and who pays
goshcoder -m claude-code/default   # or codex-cli/default, muse-code/default, ...
```

### Good to know about driven agents

- **Tools & permissions live in the agent.** GoshCoder's own `-tools` switches
  do not reach inside an external agent's loop.
- **Full permissions (`/permissions` or `-yolo`).** Opens a picker (`ask`,
  `full`, `full always`, `ask always`). Full permissions runs the agent in its
  own allow-everything mode; only you can turn it on, never a repo or env var.
  Use it in a container or disposable checkout.
- **Planner, `/compact`, models, and MCP.** Planner runs the agent read-only;
  `/compact` asks the agent to compact its own context; `/model` and thinking
  effort pass through; your `mcp.json` servers are handed to all eleven agents
  (never during planning or read-only consultations).
- **Images.** Mention `@path/to/shot.png` or drag an image into the terminal.
- **Billing visibility.** If an environment variable like `ANTHROPIC_API_KEY`
  or `META_API_KEY` would cause an agent to bill an API key instead of its
  subscription, GoshCoder warns you without modifying your environment.
- **Vendor terms.** Each provider sets its own terms for running its CLI from
  another tool — see [The vendors' terms](reference.md#the-vendors-terms).

### Upgrading from GoshCoder 1.x

Earlier versions signed in to some subscriptions directly. Those logins were
removed in 1.3.0 and 2.0.0 in favour of driving the vendor's own CLI:

| Previous setup | Now |
| --- | --- |
| `openai-codex/...` (ChatGPT plan) | Install Codex, sign in with `codex`, run `goshcoder -m codex-cli/default` |
| `github-copilot/...` (Copilot plan) | Install Copilot CLI, run `copilot login`, run `goshcoder -m copilot-cli/default` |
| `xai` sign-in (Grok plan) | Install Grok Build, run `grok login`, run `goshcoder -m grok-build/default` (or use `XAI_API_KEY`) |
| `kimi-coding` sign-in (Kimi Code plan) | Install Kimi Code CLI, run `kimi login`, run `goshcoder -m kimi-cli/default` (or use `KIMI_API_KEY`) |

Old logins left in `auth.json` are never deleted automatically and never
silently replaced by an API key. Run `goshcoder auth logout <provider>` when
you are ready to clear them.

---

## Advisor and Independent Arbitrator

GoshCoder can coordinate up to three distinct model roles — on the same
provider or across different APIs, gateways, and coding agents:

| Role | What it does | Runs during normal work? |
| --- | --- | --- |
| **Primary executor** | Writes code, runs commands and tests, delivers changes | Yes |
| **Advisor** | Reviews plans, risky operations, repeated failures, and finished work | At policy checkpoints |
| **Independent arbitrator** | Resolves genuine unresolved technical deadlocks between executor and advisor | **No — strictly dormant** |

```text
/advisor                       open settings panel for advisor and arbitrator
/advisor on
/advisor arbitrator on         enable optional deadlock arbitration
/advisor arbitrator test       test arbitrator connection and check billing
```

![Advisor settings scrolled to the Independent Arbitrator section](handbook/screenshots/arbitrator-settings.png)

### When arbitration runs (and when it does not)

Productive work does not trigger arbitration. If the executor accepts advice,
edits files, reruns tests, or waits on background checks, GoshCoder lets work
continue. Arbitration runs **only** when a genuine deadlock hits
`maxRevisionRounds` and would otherwise pause the session for you.

When triggered, the read-only arbitrator receives a bounded, secret-redacted
evidence package (your requirements, workspace scope, both models' positions,
diffs, confirmed vs failed/pending tests, evidence freshness, and safety rules)
and returns a structured verdict (`uphold_advisor`, `uphold_executor`,
`require_corrective_work`, `recommend_alternative`,
`require_additional_evidence`, or `escalate_to_user`).

![Independent Arbitrator verdict detail with independent assessment, reasoning, corrective actions, and required verification](handbook/screenshots/arbitration-lifecycle.png)

### Safety boundaries and fallback

- **Fail-closed by design.** Malformed or contradictory verdicts never count as
  approval — they pause for you.
- **No authority expansion.** An arbitrator cannot waive high-risk approvals,
  advisor `escalate` verdicts, workspace confinement, `/trust`, credentials, or
  failed/stale/unverified tests.
- **Read-only enforcement.** External agents that cannot enforce read-only
  execution from outside (`antigravity`, `kiro-cli`, `opencode-cli`) are
  refused as arbitrators.
- **Arbitration is not advisor fallback.** Arbitration resolves technical
  disagreement; `onUnavailable: fallback` handles an unavailable advisor.
  GoshCoder never silently substitutes one for the other or switches billing
  sources.
- **Pinned credentials & cross-provider notice.** Every credential is pinned;
  if it expires or changes, the request fails loudly instead of silently
  billing another key.

### Unattended overnight Ralph setup

For long autonomous runs (such as multi-hour Ralph loops under Strict policy),
put a configuration like this in `~/.goshcoder/agent/advisor.json` (or in a
`/trust`-ed project's `.goshcoder/advisor.json`):

```json
{
  "enabled": true,
  "provider": "claude-code",
  "model": "opus",
  "auth": "agent-login",
  "thinking": "high",
  "policy": "strict",
  "independentReview": "significant",
  "maxPerTask": 80,
  "maxPerSession": 200,
  "maxRevisionRounds": 3,
  "onUnavailable": "pause",
  "arbitrator": {
    "enabled": true,
    "provider": "codex-cli",
    "model": "default",
    "auth": "agent-login",
    "maxPerTask": 5,
    "maxPerSession": 10,
    "maxAttemptsPerDispute": 1,
    "timeoutSeconds": 180,
    "onUnavailable": "pause"
  }
}
```

Loop state, consultation and arbitration budgets, unresolved disputes, and held
`<promise>COMPLETE</promise>` claims survive compaction and process restarts
(`-continue` / `/resume`). Pressing `Esc` or `Ctrl+C` cancels active
consultations and arbitrations immediately with no stray follow-up turns.

---

## Usage, allowance, Provider Usage, and model identity reporting

The `GOSHCODER — ENGINEERING TEAM` sidebar keeps **who is doing the work** (the
Engineering Team role cards above Lifecycle) visually separate from **how much
of your available resources are being consumed** (the compact **`PROVIDER
USAGE`** section appended in available vertical space beneath Lifecycle in
`2.3.4`).

- **Model-first Engineering Team cards (`2.3.4`):** The coding agent is the
  delivery mechanism; the AI model is the engineer. GoshCoder resolves actual
  coding-agent model identities from supported official non-secret agent
  configuration and verified live runtime metadata — for example resolving
  `codex-cli/default` via Codex config/runtime to `gpt-6.3-astra` and rendering
  **`Astra 6.3`** above `Codex CLI · ChatGPT subscription` (alongside effective
  reasoning effort such as `XHIGH`). It never hardcodes model versions, never
  guesses unverified aliases, never reads credential files, and never makes
  extra billable inference calls to resolve a model name.
- **Deduplicated subscription allowances (`PROVIDER USAGE`):** Models sharing
  the same verified subscription account (such as Ember and Wonder Full on one
  Muse subscription, or Opus acting as both Executor and Advisor on one Claude
  subscription) are grouped into a single subscription entry with short-term
  and weekly bars, remaining percentages, live locally calculated reset
  countdowns, and current rate-limit status. Distinct authenticated accounts
  and provider-reported model-specific quota pools stay strictly separated.
- **Metered API expenditure & task budget separation:** OpenRouter and other
  metered API providers aggregate known expenditure per model across Executor,
  Advisor, Arbitrator, Summarizer, and Decision Engine operations without
  double-counting across role switches, context rotations, or session
  recoveries. GoshCoder strictly separates your configured **task budget**
  (for example `$100` remaining limit), **known task expenditure**, **current
  session expenditure**, **unknown/unpriced costs** (never presented as a
  complete total), and any optional official **provider account/key balance**
  (such as OpenRouter `GET /api/v1/key`, refreshed off-thread on a 5-minute TTL
  and never confused with your GoshCoder task limit).
- **Honest freshness & zero displacement:** Freshness is explicitly labeled
  (`current`, `cached`, `stale` with age, `Allowance unavailable`, temporary
  `rate-limited` vs. exhausted subscription allowance, and exhausted task
  budget). Missing quota values are never shown as `0%`, and temporary HTTP
  `429` responses are never treated as exhausted subscription allowances. When
  terminal height is tight (`100×30` or `80×24`), `PROVIDER USAGE` collapses to
  a concise summary or yields to the Expanded (`F2`) / Narrow Overlay (`F4`)
  views so **no Engineering Team role is ever displaced**.

![GoshCoder 2.3.6 compact sidebar showing model-first Engineering Team cards (Astra 6.3, Opus 5.5, Wonder Full 1.0) and Provider Usage beneath Lifecycle](handbook/screenshots/provider-usage-sidebar.png)

![GoshCoder 2.3.6 expanded sidebar (F2) showing full Provider Usage breakdown, freshness status, deduplicated subscription accounts, session vs task spend, and OpenRouter key balance](handbook/screenshots/provider-usage-expanded.png)

| Source | Subscription allowance / rate limits / balance | Context occupancy & compaction | Model identity discovery (`2.3.4`) |
| --- | --- | --- | --- |
| **Muse Code** (`muse-code`) | Official `usage/read` & `usage/changed` (`window` & `weekly`, reset times, tier) | Live `session/contextUsage` separate from cumulative `session/tokenUsage`; tracks auto vs manual `/compact` | Verified from `session/new` / `session/resume` / `session/modelChanged` runtime metadata & catalog config |
| **Codex** (`codex-cli`) | Official `account/rateLimits/read` & `account/rateLimits/updated` (`5h` & `7d`, resets, plan, model-specific buckets) | Active per-turn input (`last`) separate from cumulative (`total`); invalidated on `contextCompaction` | Configured from `$CODEX_HOME/config.toml` (`model`, `model_reasoning_effort`), verified from app-server `thread/start` / `turn/start` & `account/read` |
| **Claude Code** (`claude-code`) | Official `rate_limit_event` passively during turns (never spawns `-p` polls) | Live turn context separate from `result.modelUsage`; invalidated on `compact_boundary` | Configured from `~/.claude/settings.json` / `ANTHROPIC_MODEL`, verified from stream-json `system/init` & `result.modelUsage` (resolving aliases like `opus`) |
| **ACP agents** (`copilot-cli`, `kimi-cli`, `mistral-vibe`, `grok-build`, `devin-cli`, `antigravity`, `kiro-cli`, `opencode-cli`) | Shown only when the agent advertises `agentCapabilities.quota`; otherwise `Allowance unavailable` with zero polling | Live `usage_update` separate from `PromptResponse.usage` (where reported); invalidated on `/compact` | Verified from ACP `session/new` / `models.currentModelId` & `current_model_update` where advertised; otherwise explicitly unverified |
| **OpenRouter & native HTTP APIs** (`openrouter`, `anthropic`, `openai`, `xai`, `mistral`, gateways) | Official response headers (`anthropic-ratelimit-*`, `x-ratelimit-*`, `retry-after`) + optional off-thread OpenRouter `GET /api/v1/key` (5-min TTL, strictly separate from task budget), isolated per `(provider, auth_scope)` | Turn usage vs catalog context window; per-model dollar spend shown only for metered API billing | Exact catalog/API model ID & provider billing class |

---

## Intelligent Auto Mode (TypeSafe Jev)

**Auto Mode** is GoshCoder's optional adaptive engineering orchestration system (introduced in `2.3.0`, independently audited in `2.3.1`, hardened in `2.3.2`, upgraded for non-blocking live observability and autonomous hardening in `2.3.3`, enhanced in `2.3.4` with compact **Provider Usage** visibility, **model-first** coding-agent identity resolution, **safe in-mission profile reassignment**, **anti-audit-loop scheduling**, and **configurable rate-limit recovery**, hardened in `2.3.5` with **deterministic lifecycle progression**, unified external MCP relay reconciliation, audit-specific advisor approval association, exactly-once durable stage dispatch, and non-repeating resume recovery, and completed in **`2.3.6`** with **atomic lifecycle/profile transitions**, profile/phase compatibility enforcement, safe-boundary profile override semantics, selective native Windows Codex MCP relay authorization, per-profile advisor timeout/substitution isolation, Full Auto restoration, and accurate activity/tool/Ralph sidebar reporting). It is **disabled (`Manual`) by default** so existing workflows, subscriptions, and commands remain unchanged unless you opt in.

For the full step-by-step setup walkthrough, validated Windows PowerShell engineering-department configuration script, atomic lifecycle/profile transitions & native Windows Codex MCP integration (`2.3.6`), deterministic lifecycle invariants & external MCP relay reconciliation (`2.3.5`), persistent Engineering Team + Provider Usage sidebar controls (`F2`/`F3`/`F4`/`/sidebar`), safe profile reassignment commands, anti-audit-loop scheduling, configurable rate-limit backoff, Tiered AI Engineering methodology, troubleshooting matrix, `2.3.1`–`2.3.5` GoshDOS session recovery commands, live-provider workstation verification results, and GoshDOS readiness assessment, see **[docs/auto-mode-guide.md](auto-mode-guide.md)**.

Rather than routing prompts blindly to random models, Auto Mode separates responsibilities cleanly:

- **TypeSafe Jev (`decision.rs`)** evaluates structured batched questions (`choice`, `score`, `noul`) and returns calibrated recommendations — never prose, never tool execution, and never `typesafe/jev-router`.
- **GoshCoder's Rust policy engine (`auto_lifecycle.rs`, `auto_runtime.rs`)** deterministically governs mandatory lifecycle progression and validates every Jev output against your configured profiles, validated structured audit results (`submit_audit_result` / `goshcoder-audit-result-v1` across native tools and external MCP relays), exact audit-specific advisor approvals (`AdvisorAuditApproval`), rubric rules, provider-specific catalog thinking capabilities, pinned auth/billing, 8 independent budgets, permissions, anti-audit-loop cooldowns and checkpoint resets, and unresolved verification/advisory gates — automatically progressing completed Stage 1 audits through mandatory advisor review into Stage 2 (without ever letting discretionary Jev retention block mandatory progression or repeating completed stages on `/auto resume` / `-continue`), continuing incomplete hardening autonomously while Ralph is suspended, and completing fully verified hardening deterministically even if Jev is uncertain or temporarily unavailable.
- **Independent inexpensive summarizer (`summarizer.rs`)** produces schema-validated `HandoverV1` narratives with **zero tools, zero shell/MCP access, and secret redaction**, while GoshCoder preserves authoritative runtime state directly in Rust.
- **Model-first Engineering Team sidebar, Provider Usage & background monitor (`activity.rs`, `provider_usage.rs`, `background.rs`, `ui.rs`)** keeps Executor, Advisor, Arbitrator, Jev, Summarizer, Ralph, Lifecycle, long-running background jobs (`4h` default ceiling), and Provider Usage visible with real 25-state activity tracking while Auto Mode runs off the TUI event loop.
- **You** retain ultimate authority through operating modes, `/auto profile reapply`, `/auto override`, `/auto pause`, `/auto resume`, `/auto audit recover|submit`, `/sidebar`, `/auto off`, and non-blocking `Esc`.

### Operating modes

| Mode | Command | Behavior |
| --- | --- | --- |
| **Manual** (default) | `/auto off` or `/auto manual` | Zero Jev calls, no Auto Mode sidebar rows, no active orchestration loop. |
| **Assisted Auto** | `/auto on` or `/auto assisted` | Jev evaluates tasks and checkpoints; GoshCoder stages consequential profile/phase/context transitions for explicit approval (`/auto approve` / `/auto reject`). |
| **Full Auto** | `/auto full` | Permitted transitions apply automatically within your configured profiles, rubric, permissions, billing pins, and budgets. |

### Architecture

```mermaid
flowchart TB
    User["Human Engineer (Ultimate Authority)"] --> UI["TUI / Line Mode / CLI (/auto, /advisor, /ralph)"]
    UI --> Runtime["AutoRuntime (13-Stage Transactional Switch + Write-Ahead Journal)"]
    Runtime --> Policy["Rust Policy Engine (auto_lifecycle.rs)"]
    Policy -->|"Batched structured questions (choice/score/noul)"| Jev["TypeSafe Jev API (/v1/systemone or OpenRouter /api/alpha/decisions)"]
    Jev -->|"Validated probabilities + confidence"| Policy
    Policy -->|"Authorized plan + deterministic hardening gate + budgets"| Runtime
    Runtime -->|"Tool-less JSON handover"| Sum["Independent Inexpensive Summarizer (HandoverV1 + Redactor)"]
    Runtime --> Exec["Executor Profile (Native API or Official Coding-Agent Bridge)"]
    Runtime --> Adv["Existing Advisor, Opt-in Substitute Advisor & Independent Arbitrator"]
    Runtime --> Ralph["Existing Ralph Iterative Loop (Suspended & Resumed Preserving Iterations)"]
    Runtime --> Store["Session Archives + Persistent auto/state-*.json"]
```

### Engineering lifecycle

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Classifying : Substantive prompt
    Classifying --> Planning : Complex / New App
    Classifying --> Implementation : Routine / Simple
    Classifying --> IndependentAuditStage1 : Audit request
    Planning --> ArchitectureReview : Plan drafted
    ArchitectureReview --> Implementation : Approved -> Sustained profile
    Implementation --> Verification : Milestone / tests
    Verification --> MilestoneCheckpoint : Verified evidence
    MilestoneCheckpoint --> IndependentAuditStage1 : Periodic or milestone trigger
    IndependentAuditStage1 --> IndependentAuditStage2 : Stage-1 independent assessment complete
    IndependentAuditStage2 --> Hardening : Validated blocking findings + advisor review (deterministic)
    IndependentAuditStage2 --> Implementation : Explicit validated clean audit + advisor review -> sustained dev
    IndependentAuditStage2 --> Paused : Missing/malformed audit result or low confidence
    Hardening --> FinalVerification : Fixes + fresh reliable verification pass
    FinalVerification --> Implementation : Baseline verified -> resume/activate Ralph
    FinalVerification --> Completed : Task objective satisfied
    Implementation --> Paused : Budget cap / Low confidence / /auto pause
    Paused --> Implementation : /auto resume
```

### Quick setup

1. **Configure Jev credentials.** Store a `typesafe` API key (`/login` or `TYPESAFE_API_KEY`) for direct `https://api.typesafe.ai/v1/systemone`, or an `openrouter` API key (`OPENROUTER_API_KEY`) for `https://openrouter.ai/api/alpha/decisions` (`~typesafe/jev-latest`).
2. **Open the interactive Auto Mode panel.** Run `/auto` (or `/auto settings`, `/auto profiles`, `/auto rubric`, `/auto history`) inside chat — no hand-editing JSON required:
   - **Settings tab:** Choose operating mode, Jev provider/model/confidence thresholds, inexpensive summarizer model, context rotation thresholds, periodic audit intervals, and budget caps.
   - **Profiles tab:** Create reusable engineering profiles (`simple`, `arch`, `sustained`, `specialist`, `audit`, `hardening`) with independent provider-validated thinking levels for executor, advisor, fallback advisor, and arbitrator, plus optional opt-in substitute advisor recovery and Ralph settings.
   - **Rubric tab:** Map task categories, L1–L5 complexity levels, risk tiers, and project types to profiles.
   - **History tab:** Inspect every recorded decision, confidence score, decision authority (`accepted`, `deterministic-policy`, `paused-low-confidence`), and structured rationale.
3. **Validate before turning on Full Auto:**

```sh
goshcoder auto test                                         # verify Jev + summarizer connectivity
goshcoder auto test "Refactor the WAL crash recovery path"  # dry-run classification (no edits, no state change)
goshcoder auto shadow 10                                    # evaluate recent session prompts in shadow mode
```

4. **Enable Assisted or Full Auto:** Run `/auto assisted` first to inspect proposed transitions, then `/auto full` when satisfied. Start one-shot runs with `-auto=assisted` or `-auto=full`.

---

### Worked examples

#### 1. Simple code change

A quick typo fix or question (`"Fix the typo in docs/guide.md line 42"`) must never spin up an entire engineering organization:

- **Jev classification:** `simple_modification`, complexity `L1 (Trivial)`, risk `low`, `needs_ralph = 0.04`, `context_strategy = continue`.
- **Policy outcome:** Selects your lightweight `simple` profile (inexpensive fast coding model, advisor disabled, Ralph disabled, `Continue` context). Executes immediately in the current session with minimal token overhead.

#### 2. Building a new application

Prompt: `"Build a new Rust CLI and daemon for distributed log compaction with full crash recovery tests."`

- **Initial classification:** `new_application`, complexity `L4 (Advanced)`, `needs_planning = 0.93`, `needs_ralph = 0.95`.
- **Phase 1 (`Planning` -> `ArchitectureReview`):** Switches transactionally to your `arch` profile (high-reasoning executor + independent advisor) in a fresh session with a structured handover, establishing architecture and acceptance criteria.
- **Phase 2 (`Implementation`):** Transitions to your affordable `sustained` profile and starts a single Ralph loop carrying the original objective, acceptance criteria, iteration budget, and reflection checkpoints.
- **Phase 3 (`IndependentAudit` -> `Hardening` -> `Implementation`):** At configured checkpoints, conducts isolated fresh-session audits, fixes confirmed findings under feature freeze, and automatically returns to `sustained` development.

#### 3. Continuing an existing project

Reopening a workspace with `goshcoder -continue` and asking `"Add Prometheus metrics to the WAL segment writer we just finished"`:

- **Continuity detection:** Because an active task and persisted `auto/state-*.json` exist, Jev receives `is_continuation` and recognizes follow-up continuity (`is_continuation = 0.92`) instead of reclassifying the workspace as a brand-new project.
- **Preservation:** Keeps the active `sustained` profile, existing Ralph iteration counter, consultation/arbitration budgets, and authoritative requirements intact without creating duplicate Ralph loops.

#### 4. Long-running operating system development

For multi-hour / multi-day OS kernel or systems engineering (`GoshDOS`-style workloads) using a tiered profile configuration in `~/.goshcoder/agent/auto.json` (or `/trust`-ed `.goshcoder/auto.json`):

```json
{
  "version": 1,
  "mode": "full",
  "decision": {
    "provider": "typesafe",
    "model": "jev-latest",
    "confidenceThreshold": 0.70,
    "highImpactConfidenceThreshold": 0.85,
    "minIntervalSeconds": 10
  },
  "summarizer": {
    "enabled": true,
    "provider": "openai",
    "model": "gpt-4.1-mini",
    "auth": "environment",
    "onFailure": "authoritative-state-only"
  },
  "rotation": {
    "enabled": true,
    "compactAtPercent": 72,
    "freshSessionAtPercent": 88,
    "hysteresisPercent": 10,
    "cooldownTurns": 4
  },
  "audit": {
    "enabled": true,
    "auditProfile": "audit",
    "hardeningProfile": "hardening",
    "returnProfile": "sustained",
    "everyNRalphIterations": 25,
    "everyNMinutes": 90,
    "onMajorMilestone": true,
    "maxAuditsPerTask": 8
  },
  "escalation": {
    "enabled": true,
    "specialistProfile": "specialist",
    "consecutiveFailuresThreshold": 3,
    "maxEscalationsPerTask": 4,
    "returnAfterResolved": true
  },
  "profiles": {
    "sustained": {
      "name": "sustained",
      "role": "sustained",
      "categories": ["new_application", "project_continuation", "routine_implementation"],
      "minComplexity": 2,
      "maxComplexity": 5,
      "executor": { "provider": "muse-code", "model": "default", "auth": "agent-login" },
      "advisorEnabled": true,
      "advisor": { "provider": "claude-code", "model": "opus", "auth": "agent-login" },
      "advisorPolicy": "strict",
      "arbitratorEnabled": true,
      "arbitrator": { "provider": "codex-cli", "model": "default", "auth": "agent-login" },
      "ralphEnabled": true,
      "ralphMaxIterations": 120,
      "ralphReflectEvery": 10,
      "contextPolicy": "compact"
    },
    "audit": {
      "name": "audit",
      "role": "audit",
      "categories": ["independent_audit"],
      "minComplexity": 3,
      "maxComplexity": 5,
      "executor": { "provider": "anthropic", "model": "claude-opus-4-6", "thinking": "high", "auth": "environment" },
      "advisorEnabled": true,
      "advisor": { "provider": "openai", "model": "o3", "auth": "environment" },
      "advisorPolicy": "strict",
      "contextPolicy": "fresh_session"
    },
    "hardening": {
      "name": "hardening",
      "role": "hardening",
      "categories": ["feature_freeze_hardening"],
      "minComplexity": 3,
      "maxComplexity": 5,
      "executor": { "provider": "anthropic", "model": "claude-opus-4-6", "thinking": "high", "auth": "environment" },
      "advisorEnabled": true,
      "advisor": { "provider": "openai", "model": "o3", "auth": "environment" },
      "advisorPolicy": "strict",
      "contextPolicy": "fresh_session"
    }
  }
}
```

Note: These provider/model pairings are illustrative examples; Auto Mode imposes no mandatory providers and validates whatever you configure against your live catalog.

#### 5. Independent premium-model audits & mandatory structured result contract

When a periodic or initial audit triggers (every `N` Ralph iterations, every `M` elapsed minutes, verified changed-file threshold, major milestone, release readiness, or `/auto audit`):

1. **Fresh isolated session:** GoshCoder archives the active session intact (never deleting it), opens a fresh audit session, and updates live session/header labels (`Auto: Independent Audit (Stage 1) (audit)`).
2. **Stage 1 (`IndependentAuditStage1`):** The audit profile receives original user requirements, current git revision, acceptance criteria, test/verification evidence, and mandatory constraints — **withholding the prior executor's subjective conclusions** so the auditor forms an independent assessment first.
3. **Stage 2 (`IndependentAuditStage2`):** Once Stage 1 is recorded, GoshCoder updates the live header to Stage 2, restores the prior team's handover narrative out-of-band, and requires a validated structured audit result via `submit_audit_result` (or fenced ```` ```goshcoder-audit-result-v1 ```` JSON). Empty findings never imply a clean audit; prose-only or malformed output triggers up to 2 bounded clarification turns and pauses safely preserving the narrative.
4. **Mandatory audit-phase advisor review:** When the `audit` profile enables an Advisor, independent review runs *before* exiting the audit phase (a `revise` verdict requires an updated structured submission and fresh advisor re-review).

#### 6. Deterministic feature-freeze hardening

If the validated audit result confirms blocking defects:

- Rust policy deterministically enters `Hardening` (`hardeningProfile`, `FreshSession`, logged as `deterministic-policy`) regardless of Jev's recommendation or confidence score, suspending new feature development. If the hardening profile is unavailable, over budget, or would violate billing pins, GoshCoder pauses safely rather than falling back to feature development.
- Confirmed findings, unresolved advisory objections, and verification requirements stay attached in `AuthoritativeState`.
- Findings must be resolved (`resolve_audit_findings` / ```` ```goshcoder-hardening-resolution-v1 ````) **and** fresh reliable passing verification checks must run before exiting `Hardening`.

#### 7. Returning to affordable sustained development & Ralph continuity

Once hardening fixes and fresh verification pass (or after an explicit validated `completed-clean` audit with completed advisor review):

- Auto Mode transactionally switches back to `audit.returnProfile` (e.g., `sustained`), transfers Ralph ownership cleanly to the new session without resetting iteration counts or duplicating loops, resumes a suspended Ralph mission at its exact prior iteration (or activates the first authorized Ralph loop after an initial audit), and dispatches the continuation prompt automatically.

#### 8. Context rotation using a cheap summarization model

Auto Mode tracks **active context occupancy** separately from cumulative processed tokens (never rotating merely because cumulative token counts grew high) and enforces hysteresis, turn/time cooldowns, and per-task rotation caps:

- **`Continue`:** Keeps the current session untouched when context is clean.
- **`Compact`:** Calls your configured inexpensive summarizer model (e.g., `anthropic/claude-haiku-5.5` with `thinking: "off"`, `gpt-4.1-mini`, or a local/OmniRoute fast model) with **no tools** to generate a validated `HandoverV1` narrative, merges it with Rust's verbatim `AuthoritativeState`, and compacts older history in place.
- **`FreshSession`:** Archives the prior `.jsonl` session non-destructively (still inspectable via `/resume`), creates a fresh session seeded with the validated `HandoverV1`, and transfers active Ralph ownership. If the summarizer fails or times out, `onFailure` deterministically applies `authoritative-state-only` (continuing safely with verbatim machine state), `pause`, or `abort-transition`.

For how these building blocks fit together under **Tiered AI Engineering** (cost per verified engineering outcome, vendor neutrality, human governance), the validated PowerShell engineering-department setup script, `2.3.x` migration and recovery commands, and live-provider acceptance checklists, see **[docs/auto-mode-guide.md](auto-mode-guide.md)**.

---

## Configuration Wizard, Presets & Portable Configurations (`2.4.0`)

GoshCoder `2.4.0` introduces a keyboard-driven **10-stage Configuration Wizard** built directly on the authoritative `auto.json` (`version: 2`) schema so new and experienced users can configure complete engineering teams without hand-editing JSON:

```sh
goshcoder setup               # guided 10-stage wizard (Basic mode by default)
goshcoder setup --advanced    # expose all advanced TAIE, audit, Git, failover, scope & budget controls
goshcoder setup --project     # edit project-scoped <repo>/.goshcoder/auto.json (requires /trust)
goshcoder setup --edit        # jump directly to Stage 3: Engineering Team
```

Inside a live TUI session, run `/setup` or `/settings` at any time.

### The 10 Wizard Stages

1. **Welcome & Preset** — Choose Basic vs. Advanced mode (`a`), Global vs. Project scope, and a capability-driven engineering preset (**Single-agent development**, **Economical engineering**, **Tiered AI Engineering (TAIE)**, **Balanced engineering**, **Maximum assurance**, or **Custom**). Presets resolve against your actual installed coding CLIs and configured providers rather than locking you to one vendor.
2. **Providers & Auth** — Runs asynchronous, cancellable (`Esc`) host discovery of installed coding CLIs (`claude-code`, `codex-cli`, `muse-code`, `copilot-cli`, etc.) and API credentials, distinguishing verified runtime capabilities from inferred or unavailable capabilities and supporting live connection tests.
3. **Engineering Team** — Configure Executor, independent Advisor, and optional Arbitrator across all six TAIE profiles (`simple`, `architecture`, `sustained`, `specialist`, `audit`, `hardening`) using a **searchable model & reasoning picker** (`Enter` to search, `Tab` to filter providers, `Ctrl+B` to filter billing, `←`/`→` to select only supported reasoning efforts). Preserves the distinction between an optional Arbitrator and an explicitly authorized substitute advisor.
4. **Auto Mode & Mission Scope** — Configure Operating Mode (`Manual`, `Assisted`, `Full`), TypeSafe Jev decision engine, confidence thresholds, hardening/background limits, and **Mission Scope & Roadmap Authorization** defaults.
5. **Context & Audits** — Configure the tool-less context summarizer, context rotation thresholds, and two-stage independent audit cadence.
6. **Git Automation** — Configure Manual, Automatic Local Checkpoints, or Automatic Verified Publication modes, checkpoint triggers, secret scanning, and explicit per-repository/remote/branch authorization.
7. **Provider Failover** — Configure failover strategy, billing isolation policy, provider-family diversity, approved fallback models, anti-flapping hold times, and HTTP `429` rate-limit recovery.
8. **Budgets & Limits** — Configure metered USD spend and call/token budgets per role and per task (never applied to subscription accounts).
9. **Validation & Review** — Inspect live validation diagnostics and exact configuration diffs, export/import secret-free bundles (`e`/`i`), or roll back from atomic backups (`b`).
10. **Save & Activate** — Writes configuration atomically with a recoverable backup. If an active turn or lifecycle transaction is running, GoshCoder schedules deferred activation for the next safe checkpoint rather than resetting active Ralph missions, audit records, advisor approvals, budgets, usage history, background jobs, or pending Git operations.

**Navigation keys:** `↑`/`↓` (`j`/`k`) move · `Enter`/`Space` select/edit · `←`/`→` (`h`/`l`) adjust · `Tab`/`]` next stage · `[`/`Shift+Tab` previous stage · `a` Basic/Advanced · `?` help · `Esc`/`q` exit with unsaved-change protection.

![Wizard Stage 1: Welcome & Engineering Presets](screenshots/wizard-stage1-welcome.png)

![Wizard Stage 3: Engineering Team across 6 TAIE Profiles](screenshots/wizard-stage3-team.png)

![Wizard Searchable Model & Reasoning Picker](screenshots/wizard-model-picker.png)

![Wizard Stage 4: Auto Mode & Mission Scope Authorization](screenshots/wizard-stage4-mission-scope.png)

### Portable Configurations, Atomic Backups & Rollback

```sh
goshcoder config validate [--json]
goshcoder config export [--scope global|project|team|preset|profile] [--profile <name>] team.json
goshcoder config import team.json [--project] [--dry-run] [--yes]
goshcoder config backups [--project]
goshcoder config rollback <backup-path> [--project] [--yes]
```

- **Secret exclusion:** Exported JSON bundles (`schemaVersion: 2`) strip all API keys, OAuth tokens, credentials, and session secrets.
- **No silent privilege expansion:** Importing a bundle validates every field, previews an exact diff before applying, and **never** silently authorizes new metered billing providers, Git remote publication destinations, project trust, or mission scope boundaries.
- **Migration from `2.3.x`:** Existing `v1` `auto.json` files migrate non-destructively to `v2` preserving all custom profiles, rubric rules, budgets, and unknown forward-compatible fields.

---

## Deterministic Automated Git Management (`2.4.0`)

GoshCoder `2.4.0` treats Git checkpointing and remote publication as deterministic Rust-enforced lifecycle operations — **never** a probabilistic Jev loop and never requiring redundant advisor approvals when the revision already carries a valid bound approval.

| Mode | `auto.json` value | Behavior |
| --- | --- | --- |
| **Manual** | `manual` | Default. GoshCoder never creates commits or pushes automatically. |
| **Automatic local checkpoints** | `local-checkpoints` | Creates recoverable local checkpoints on configured triggers (Ralph iteration, milestone, corrective work, hardening, safe context rotation) without pushing remotely. |
| **Automatic verified publish** | `verified-publish` | Commits verified work locally and publishes automatically **only** to an explicitly authorized repository, remote push URL, and destination branch. |

### Safety Guarantees

- **Explicit per-repository authorization:** Run `goshcoder git authorize --remote <name> --branch <branch> [--allow-hardening-ff] [--local-only]` (or authorize in Wizard Stage 6 / `/git authorize`). GoshCoder never assumes `main`. Revoke anytime with `goshcoder git revoke`.
- **Worktree provenance & dirty-file preservation:** Tracks agent-owned files with exact content fingerprints (`f:<sha256>`) and Git blob hashes (`git hash-object`) so pre-existing dirty human files stay completely untouched. If file ownership is ambiguous (for example, a human edited an agent-touched file concurrently), GoshCoder pauses the Git operation and explains the ambiguity.
- **Mandatory publication gates:** Remote pushes require explicit repo/remote/branch authorization, passed verification checks, bound advisor approval (when configured), zero unresolved blocking findings, zero unconfirmed mandatory background jobs, zero unrelated staged changes, clean secret scanning (blocking leaked tokens/keys before commit or push), and a safe fast-forward remote relationship.
- **Zero destructive history rewrites:** Never force-pushes, rewrites published history, deletes branches, or silently rebases/merges. Remote divergence pauses safely with all local commits preserved. Interrupted pushes persist publication state for idempotent reconciliation without duplicate commits.

![Wizard Stage 6: Deterministic Git Automation](screenshots/wizard-stage6-git.png)

---

## Intelligent Subscription & Provider Failover (`2.4.0`)

> **Jev recommends discretionary engineering decisions. Rust enforces mandatory lifecycle and safety rules.**
>
> **Failover respects provider limits rather than bypassing them.** GoshCoder never extracts undocumented tokens, circumvents subscription quotas, or silently falls back from a subscription to a paid metered API.

When a provider becomes unavailable during long autonomous work, GoshCoder classifies the exact failure mode (`confirmed subscription exhaustion`, `temporary HTTP 429 rate limiting`, `service outage`, `expired/revoked authentication`, `unsupported model`, `provider model limit`, `network failure`, `metered budget exhaustion`, or `unknown`) instead of guessing from a single `429`.

- **Temporary rate limits stay on your provider:** Bounded exponential backoff with `Retry-After` honoring recovers transient `429` limits without churning your engineering team.
- **Team-level replacement across all 5 roles:** Supports failover for **Executor**, **Advisor**, **Arbitrator**, **Summarizer**, and **Decision Engine (Jev)** across all six profiles while preserving your permanent `auto.json` profile untouched (separating configured profile from effective temporary team).
- **Independence & quality preserved:** Replacing one role automatically checks and reassigns conflicting roles so an executor can never review its own work, provider-family diversity holds when configured, independent audits never silently downgrade below `minimumAuditCapability`, and an unavailable advisor never falsely triggers arbitration (an outage is not an engineering disagreement).
- **Four strategies & three billing policies:**
  - Strategies: `disabled`, `ordered-deterministic`, `intelligent-recommendation` (Jev recommends an eligible team from structured metadata — zero secrets or repository dumps — and Rust validates every constraint before applying), and `recommendation-with-approval` (approve via `goshcoder failover approve` or `/failover approve`).
  - Billing policies: `subscription-only` (default — strictly rejects metered APIs), `prefer-subscription-with-authorized-metered`, and `any-authorized-within-budget`.
  - Restoration policies: `restore-at-next-safe-checkpoint`, `restore-after-milestone`, or `retain-until-manual`, with anti-flapping hold windows (`antiFlappingMinHoldSeconds`) and safe-boundary switching that never interrupts an active tool call or consultation.
- **No recursive Jev dependency:** When Jev itself is unavailable, GoshCoder uses deterministic fallback priorities or pauses safely according to `whenJevUnavailable`.

```sh
goshcoder failover status                          # show configured profile, effective team & provider health
goshcoder failover test executor exhaustion        # non-mutating preview of eligible failover team
goshcoder failover approve                         # approve a pending recommendation-with-approval switch
goshcoder failover restore                         # safely restore the original configured engineering team
```

![Wizard Stage 7: Subscription & Provider Failover](screenshots/wizard-stage7-failover.png)

---

## Mission Scope & Roadmap Authorization (`2.4.0`)

In long multi-phase Ralph missions (such as progressing from one completed roadmap milestone to the next), GoshCoder distinguishes **authorized roadmap progression** from **genuine mission scope expansion** using a persistent, structured `MissionScopeAuthorization` record stored in workspace state (surviving Ralph iterations, context compaction, fresh sessions, profile transitions, independent audits, hardening cycles, provider failover, advisor replacement, and application restarts).

```sh
goshcoder scope authorize --roadmap ROADMAP.md --policy approved-roadmap-progression \
  --exclude "Do not add external network services"
goshcoder scope status [--json]
goshcoder scope policy approved-roadmap-with-bounded-improvements
goshcoder scope decide reject --request-id <id> --note "Out of scope per roadmap exclusion"
```

- **Four clear autonomy policies:**
  1. `strict-task-scope` — Complete only the explicitly assigned task.
  2. `approved-roadmap-progression` — Progress automatically across approved roadmap phases and permitted corrective work without re-asking at each phase boundary.
  3. `approved-roadmap-with-bounded-improvements` — Progress across approved phases plus bounded directly related improvements.
  4. `ask-before-material-expansion` — Pause and ask before any material scope expansion.
- **Pinned roadmap integrity & anti-self-expansion:** `scope authorize` pins exact SHA-256 digests and structural phase fingerprints of every authorized roadmap document. Routine progress checkoffs are permitted, while adding new unapproved phases or objectives to `ROADMAP.md` is flagged as roadmap drift and cannot silently expand authorization.
- **Advisor scope visibility:** Advisors receive the authoritative mission scope record during consultations so they separate substantive technical objections (which remain fully enforced) from already-authorized roadmap transitions.
- **Explicit bound decisions:** When genuine scope expansion or low-confidence ambiguity occurs, GoshCoder presents the proposed work, why it falls outside scope, consequences, and five explicit options (`approve-action`, `approve-phase`, `approve-roadmap`, `reject`, `pause`) bound to `--request-id` / `--fingerprint`. Persisted decisions are never re-asked on identical follow-up requests and cannot be expanded by models or imported configurations.

---

## Good to know

- **Workspace confinement.** Built-in tools act inside the directory where you
  start `goshcoder`. Commit or back up important work before big changes.
- **Repository trust.** A repo's `.goshcoder/` settings (including `.goshcoder/auto.json`), prompts, skills, and
  `.mcp.json` only load after you run `/trust`.
- **Where data lives.** Settings, stored keys (`auth.json`, owner-only `0600` permissions), `auto.json`, `auto/state-*.json`, and saved sessions live in
  `~/.goshcoder/agent`.
- **Testing honesty (`2.4.0`).** Automated suites (**1,705 passing tests** across Linux standard and 4-var AWS-probe hermetic runs, plus **Native Windows 11 NTFS** Gates 1 & 2 `223/223` + `324/324` and `5,102.13 s` 100-cycle `s41_extended_stress`), Section 36 performance benchmarks vs. `2.3.6` (`28.13 ms` CLI startup, `32.43 MB` TUI RSS, `26.05 MB` Wizard RSS / `0.00%` post-discovery idle CPU), and an unshortened **121.1-minute (`7,266.5 s`) active native Windows PTY + lifecycle soak** (`201` full cycles, `201` ConPTY wizard sessions, `100` TUI cancel/restart cycles, `201` real Git checkpoints & verified bare-remote pushes, `20` secret-scan blocks, `201` failover cycles, `804` concurrent status reads, flat `27.12 MB` median RSS, `149–150` handles, `5` threads, `0` orphans, `0` errors) use deterministic fixtures to avoid unnecessary metered expenditure. Separately, **genuine native Windows 11 live-provider acceptance** (isolated spaces+Unicode repo, isolated `GOSHCODER_AGENT_DIR`, `< $0.05 USD` metered spend) verified real installed **Claude Code `2.1.302`**, **Codex CLI `0.177.4`**, **Muse Code `1.5.0`**, live **OpenRouter Jev** (`~typesafe/jev-latest`), and live **OpenRouter `claude-sonnet-5.5`** replacement execution end-to-end across multi-phase roadmap progression, live scope escalation & persisted decisions, real Git automation, and 5-role failover. See [docs/auto-mode-guide.md](auto-mode-guide.md#86-reproducible-native-windows-live-verification-240) and [Auto Mode verification boundaries](reference.md#auto-mode-verification-and-known-limitations) for the exact separation between live, local integration, and simulated evidence.
