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

## Good to know

- **Workspace confinement.** Built-in tools act inside the directory where you
  start `goshcoder`. Commit or back up important work before big changes.
- **Repository trust.** A repo's `.goshcoder/` settings, prompts, skills, and
  `.mcp.json` only load after you run `/trust`.
- **Where data lives.** Settings, stored keys, and saved sessions live in
  `~/.goshcoder/agent`.
- **Testing honesty.** Automated suites and screenshots exercise the real
  `goshcoder` binary against deterministic protocol stand-ins and local mock
  gateways. See [How the advisor is tested](reference.md#how-the-advisor-is-tested)
  for what has been verified against live third-party accounts versus stand-ins.
