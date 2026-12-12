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

## Usage, allowance, and context reporting

The sidebar and `/status` keep **context occupancy**, **session tokens**,
**subscription allowance**, **rate limits**, and **API spend** strictly
separate. Nothing is guessed or scraped, snapshots older than 5 minutes are
labeled `(stale)`, and subscription/agent sessions never display a misleading
`$0.0000 spent`.

![GoshCoder 2.2.0 sidebar showing Primary Muse Code context, session tokens and allowance, Advisor Claude Code consultations and allowance, and Arbitrator Codex standby status](handbook/screenshots/usage-sidebar.png)

| Source | Subscription allowance / rate limits | Context occupancy & compaction |
| --- | --- | --- |
| **Muse Code** (`muse-code`) | Official `usage/read` & `usage/changed` (`window` & `weekly`, reset times, tier) | Live `session/contextUsage` separate from cumulative `session/tokenUsage`; tracks auto vs manual `/compact` |
| **Codex** (`codex-cli`) | Official `account/rateLimits/read` & `account/rateLimits/updated` (`5h` & `7d`, resets, plan) | Active per-turn input (`last`) separate from cumulative (`total`); invalidated on `contextCompaction` |
| **Claude Code** (`claude-code`) | Official `rate_limit_event` passively during turns (never spawns `-p` polls) | Live turn context separate from `result.modelUsage`; invalidated on `compact_boundary` |
| **ACP agents** (`copilot-cli`, `kimi-cli`, `mistral-vibe`, `grok-build`, `devin-cli`, `antigravity`, `kiro-cli`, `opencode-cli`) | Shown only when the agent advertises `agentCapabilities.quota`; otherwise `allowance: unavailable` with zero polling | Live `usage_update` separate from `PromptResponse.usage` (where reported); invalidated on `/compact` |
| **Native HTTP APIs** (`anthropic`, `openai`, `xai`, `mistral`, gateways, etc.) | Official response headers (`anthropic-ratelimit-*`, `x-ratelimit-*`, `retry-after`), isolated per account/auth scope | Turn usage vs catalog context window; dollar spend shown only for API-key billing |

---

## Intelligent Auto Mode (TypeSafe Jev)

**Auto Mode** is GoshCoder's optional adaptive engineering orchestration system (introduced in `2.3.0`, independently audited in `2.3.1`, and hardened after live GoshDOS integration testing in `2.3.2`). It is **disabled (`Manual`) by default** so existing workflows, subscriptions, and commands remain unchanged unless you opt in.

For the full step-by-step setup walkthrough, validated Windows PowerShell engineering-department configuration script, Tiered AI Engineering methodology, troubleshooting matrix, `2.3.1` session recovery commands, 15-item live-provider acceptance checklist, and GoshDOS readiness assessment, see **[docs/auto-mode-guide.md](auto-mode-guide.md)**.

Rather than routing prompts blindly to random models, Auto Mode separates responsibilities cleanly:

- **TypeSafe Jev (`decision.rs`)** evaluates structured batched questions (`choice`, `score`, `noul`) and returns calibrated recommendations — never prose, never tool execution, and never `typesafe/jev-router`.
- **GoshCoder's Rust policy engine (`auto_lifecycle.rs`, `auto_runtime.rs`)** deterministically validates every Jev output against your configured profiles, validated structured audit results (`submit_audit_result` / `goshcoder-audit-result-v1`), rubric rules, provider-specific catalog thinking capabilities, pinned auth/billing, 8 independent budgets, permissions, and unresolved verification/advisory gates.
- **Independent inexpensive summarizer (`summarizer.rs`)** produces schema-validated `HandoverV1` narratives with **zero tools, zero shell/MCP access, and secret redaction**, while GoshCoder preserves authoritative runtime state directly in Rust.
- **Executors, Advisor, optional Substitute Advisor, Independent Arbitrator, and Ralph** reuse GoshCoder's existing runtime systems without competing implementations.
- **You** retain ultimate authority through operating modes, `/auto override`, `/auto pause`, `/auto audit recover|submit`, `/auto off`, and `Esc`.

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

For how these building blocks fit together under **Tiered AI Engineering** (cost per verified engineering outcome, vendor neutrality, human governance), the validated PowerShell engineering-department setup script, `2.3.1` session recovery commands, 15-item live-provider acceptance checklist, and GoshDOS readiness assessment, see **[docs/auto-mode-guide.md](auto-mode-guide.md)**.

---

## Good to know

- **Workspace confinement.** Built-in tools act inside the directory where you
  start `goshcoder`. Commit or back up important work before big changes.
- **Repository trust.** A repo's `.goshcoder/` settings (including `.goshcoder/auto.json`), prompts, skills, and
  `.mcp.json` only load after you run `/trust`.
- **Where data lives.** Settings, stored keys (`auth.json`, owner-only `0600` permissions), `auto.json`, `auto/state-*.json`, and saved sessions live in
  `~/.goshcoder/agent`.
- **Testing honesty.** Automated suites (`1,241` passing tests in `2.3.2`, including the 40-item compiled-binary audit regression matrix), compiled-binary stress campaigns (`1,040` exact Ralph iterations, `182` audits, `0` errors), and an uninterrupted `123.01`-minute continuous soak (`3,978` cycles, `9,940` exact Ralph iterations, `2,487` audits, `1,492` verified hardening cycles, `26.53 MB` median RSS, `0` errors, `0` anomalies) exercise the real
  `goshcoder` binary against realistic loopback mock HTTP servers speaking exact TypeSafe Jev, OpenRouter Decisions, and OpenAI SSE wire formats plus stand-in coding-agent bridges. Simulated providers prove GoshCoder's protocol, policy, and runtime invariants — not live model compliance or Jev accuracy. See [How the advisor is tested](reference.md#how-the-advisor-is-tested), [Auto Mode verification boundaries](reference.md#auto-mode-verification-and-known-limitations), and the [Live-Provider Acceptance Checklist](auto-mode-guide.md#6-reproducible-live-evaluation--acceptance-checklist)
  for what has been verified against live third-party accounts versus stand-ins.
