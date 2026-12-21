# GoshCoder Intelligent Auto Mode guide

Applies to GoshCoder 2.4.x. Auto Mode is disabled by default. In Manual mode it makes no decision-engine calls and runs no automatic orchestration loop.

This guide covers safe setup, evaluation, operation, and recovery. For command flags and the full configuration schema, see the [reference](reference.md#intelligent-auto-mode-typesafe-jev). For Advisor, coding-agent, and provider usage basics, see the [user guide](guide.md).

## Safety model

Auto Mode separates four responsibilities:

1. The decision engine, TypeSafe Jev, answers structured questions about classification, routing, and scope. It does not execute tools or shell commands.
2. GoshCoder's Rust policy engine validates recommendations against lifecycle rules, profiles, permissions, billing pins, budgets, audit results, and approval bindings. It can reject a recommendation or complete a mandatory transition even when Jev is uncertain.
3. An independent summarizer produces a `HandoverV1` narrative for context rotation. It runs without tools, shell, or Model Context Protocol (MCP) access. Rust keeps authoritative state separately from the narrative.
4. Execution roles do the work: the executor, Advisor, optional substitute Advisor, Independent Arbitrator, and Ralph loop.

The central rule is that Jev recommends discretionary decisions while Rust enforces mandatory lifecycle and safety rules. A model cannot turn a malformed audit into approval, reuse an approval for different content, authorize a new billing provider, or expand mission scope by itself.

Auto Mode also preserves user authority. `/auto pause`, `/auto override`, `/auto off`, and `Esc` remain available, and full external-agent permissions can only be enabled by the user.

## First-time setup

Obtain API credentials from the relevant provider's account console before starting. Decision-engine and summarizer calls are metered API usage even when your executor uses a subscription-backed coding agent; they are separate services with separate billing. The wizard can help select models, but it cannot create provider accounts.

### 1. Choose a decision provider

GoshCoder supports TypeSafe Direct and OpenRouter decision surfaces:

| Provider | Endpoint | Example model | Authentication |
| --- | --- | --- | --- |
| TypeSafe Direct | `https://api.typesafe.ai/v1/systemone` | `jev-latest` | `goshcoder auth set typesafe` or `TYPESAFE_API_KEY` |
| OpenRouter Decisions | `https://openrouter.ai/api/alpha/decisions` | `~typesafe/jev-latest` | `goshcoder auth login openrouter`, `goshcoder auth set openrouter`, or `OPENROUTER_API_KEY` |
| OpenRouter System One compatibility | `https://openrouter.ai/api/v1/systemone` | `~typesafe/jev-latest` | Same OpenRouter credentials |

`typesafe/jev-router` is not a supported decision model. It is a generative router rather than the structured decision interface, and configuration validation rejects it.

The optional `decision.longContext` flag sends TypeSafe's long-context header for larger decision inputs. It is experimental and off by default.

### 2. Choose a summarizer

Select a fast, inexpensive generative model from a configured API or gateway. The summarizer must not be a Jev model. External coding-agent bridges are disabled for summarization by default because direct API models can be called with no tools, shell, or MCP access.

Set `summarizer.onFailure` according to the unattended behavior you want:

- `authoritative-state-only` continues rotation with Rust's machine-recorded state and no model narrative.
- `pause` stops for review when a narrative cannot be produced.
- `abort-transition` cancels the rotation and leaves the current session in place.

### 3. Configure the engineering team

Use the wizard for a validated starting point:

```sh
goshcoder setup --advanced
```

The relevant stages are Providers and Auth, Engineering Team, Auto Mode and Mission Scope, Context and Audits, Git Automation, Provider Failover, Budgets and Limits, and Validation and Review. Presets resolve against the providers actually available on the host.

Profiles can also be managed from the CLI or from `/auto profiles` in chat:

```sh
goshcoder auto profiles add simple openai/gpt-4.1-mini \
  --role simple --context continue

goshcoder auto profiles add sustained claude-code/default \
  --role sustained \
  --advisor codex-cli/default --advisor-policy strict \
  --arbitrator muse-code/default \
  --ralph --ralph-max 50 --ralph-reflect 5 \
  --context compact

goshcoder auto profiles list
```

Use model names that your configured providers actually offer. GoshCoder rejects unsupported reasoning levels and invalid role combinations instead of silently choosing a different model.

On Windows PowerShell, enter each command on one line. The backslashes in the examples are Unix shell line continuations.

The six standard profile roles are:

| Profile | Purpose |
| --- | --- |
| `simple` | Questions and small edits with minimal orchestration |
| `architecture` | Planning and architecture review |
| `sustained` | Normal implementation, usually with Ralph and an Advisor |
| `specialist` | Bounded escalation for difficult investigation |
| `audit` | Fresh-session independent assessment |
| `hardening` | Feature-freeze remediation of confirmed findings |

Custom profile names are allowed. The role and configured capabilities determine whether a profile is compatible with a lifecycle phase; the name alone is not authoritative.

### 4. Configure rubric and budgets

The built-in rubric covers task categories, L1 to L5 complexity, and low, moderate, high, and critical risk. Add explicit mappings for routes you want to make deterministic:

```sh
goshcoder auto rubric add small-edits simple_modification 1-2 simple
goshcoder auto rubric add core-dev routine_implementation 2-4 sustained
goshcoder auto rubric add audits independent_audit 3-5 audit
goshcoder auto rubric add hardening feature_freeze_hardening 3-5 hardening
goshcoder auto rubric list
```

Eight independent budget ledgers are available: executor, advisor, arbitrator, decision engine, summarizer, specialist, audits, and total task. Profiles can also carry their own budget. A zero cap blocks calls; it does not mean unlimited. Metered dollar limits apply to metered API use, while subscription and external-agent sessions track calls and tokens without inventing dollar spend.

### 5. Review an auto.json example

`~/.goshcoder/agent/auto.json` is the global file. A trusted project can override it with `.goshcoder/auto.json`. The current schema is version 2:

```json
{
  "version": 2,
  "mode": "assisted",
  "defaultProfile": "sustained",
  "decision": {
    "provider": "typesafe",
    "model": "jev-latest",
    "confidenceThreshold": 0.65,
    "highImpactConfidenceThreshold": 0.80,
    "onFailure": "retain-current"
  },
  "summarizer": {
    "enabled": true,
    "provider": "openai",
    "model": "gpt-4.1-mini",
    "auth": "environment",
    "thinking": "off",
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
    "enabled": false
  },
  "budgets": {
    "totalTask": {
      "maxCalls": 200,
      "maxSpendUsd": 25.0
    },
    "onExhausted": "pause"
  },
  "profiles": {
    "sustained": {
      "name": "sustained",
      "role": "sustained",
      "executor": {
        "provider": "claude-code",
        "model": "default",
        "auth": "agent-login"
      },
      "advisorEnabled": true,
      "advisor": {
        "provider": "codex-cli",
        "model": "default",
        "auth": "agent-login"
      },
      "advisorPolicy": "strict",
      "arbitratorEnabled": true,
      "arbitrator": {
        "provider": "muse-code",
        "model": "default",
        "auth": "agent-login"
      },
      "ralphEnabled": true,
      "ralphMaxIterations": 50,
      "ralphReflectEvery": 5,
      "contextPolicy": "compact",
      "verificationRequired": true,
      "allowBillingChangeOnFallback": false
    }
  }
}
```

The provider and model choices are illustrative. This minimal example defines only the `sustained` profile and disables independent audits so it is self-contained. Before enabling audits, define compatible `audit` and `hardening` profiles and set their names in the `audit` block. `goshcoder config validate --json` reports unresolved references and invalid combinations.

## Safe initial evaluation

Evaluate Auto Mode in stages rather than starting with Full Auto.

### Check connectivity in Manual mode

```sh
goshcoder auto test
```

This checks the decision provider and summarizer without enabling automation. Resolve authentication, endpoint, and model errors first.

### Dry-run a classification

```sh
goshcoder auto test "Refactor the write-ahead recovery path"
```

The dry run reports category, complexity, risk, confidence, and the selected profile without editing files or changing lifecycle state. Use prompts that represent your actual work.

### Shadow-evaluate recent prompts

```sh
goshcoder auto shadow 10
```

Shadow evaluation reads recent session prompts and records what would have happened. It does not apply transitions. Historical prompt content is not sent to an external decision provider unless `decision.allowShadowExternal` is explicitly true.

### Start with Assisted Auto

```text
/auto assisted
```

Assisted mode stages consequential transitions for review. Inspect the proposed profile, phase, context rotation, and budget effect. Approve or reject the proposal, then compare the result with what you expected.

### Enable Full Auto only after the checks pass

```text
/auto full
```

Start in a disposable repository with a bounded task and a small budget. Verify that the executor can perform the work, the Advisor reviews the intended checkpoints, and no provider or billing fallback occurs without authorization. Return to `/auto assisted` or `/auto off` when the task no longer needs automation.

## Operating Auto Mode

### Modes and commands

| Command | Effect |
| --- | --- |
| `/auto off` or `/auto manual` | Return to Manual mode |
| `/auto on` or `/auto assisted` | Enable Assisted Auto |
| `/auto full` | Enable Full Auto |
| `/auto status` | Show persisted state, active profile, and budgets |
| `/auto pause [reason]` | Pause automatic progression |
| `/auto resume` | Reconcile and resume a paused mission |
| `/auto override <profile>` | Pin a profile at the next safe boundary |
| `/auto override clear` | Return to normal policy selection |
| `/auto profile reapply --resume` | Reapply a configured profile after validation |
| `/auto history` | Inspect decisions and their authority |

The external `goshcoder auto <subcommand>` commands provide status and recovery without opening the terminal interface. `-continue` restores the last effective mode when it was Full Auto, while an explicit `-auto=manual` still takes precedence.

### Lifecycle

A substantive task can move through Planning, Architecture Review, Implementation, Verification, Audit Stage 1, Audit Stage 2, Hardening, and return to sustained development. Simple tasks can remain on a lightweight profile and skip most of this machinery.

Audit Stage 1 uses a fresh session and withholds the executor's subjective narrative so the auditor forms an independent assessment. Stage 2 reconciles findings against evidence and requires a structured result. Prose alone, an empty result, or malformed JSON does not count as a clean audit. Clarification turns are bounded, and failure preserves the narrative and pauses safely.

When a validated audit has blocking findings, Rust enters Hardening deterministically. Ralph is suspended, feature work stops, and the hardening profile must resolve the findings and run fresh passing verification. If the profile is unavailable, over budget, or incompatible with billing pins, GoshCoder pauses rather than continuing feature development.

An Advisor approval is bound to the audit ID, stage, result revision, content hash, and reviewer identity. Revised content invalidates the earlier approval. Timeouts and unavailability never count as approval. A substitute or fallback Advisor can handle an authorized consultation but cannot approve its own disputed arbitration verdict.

Returning to sustained development restores the configured return profile and Ralph ownership without resetting iteration counts. Completed stages are not replayed on `/auto resume` or `-continue`.

### Context rotation and handovers

Rotation uses active context occupancy, not cumulative processed tokens. The three strategies are:

- `continue`: keep the current session.
- `compact`: create a tool-less `HandoverV1` narrative and compact older history in place.
- `fresh_session`: archive the current session, open a fresh one with the handover, and transfer Ralph ownership.

Hysteresis, turn and time cooldowns, and per-task rotation caps prevent oscillation. If the summarizer fails, the configured `onFailure` behavior applies. Authoritative machine state remains separate from the narrative and is preserved regardless of the summarizer.

### Ralph and background work

Ralph iterations, reflection checkpoints, and ownership survive context rotation and process restarts. Auto Mode suspends Ralph during independent audits and hardening, then resumes the exact preserved iteration when work returns to sustained development.

Long-running verification jobs are tracked separately from the main turn. The default background wait ceiling is four hours and is configurable with `backgroundMaxWaitSeconds`. Claude Code jobs launched through its own background mechanism may be `UnmonitoredExternal`; GoshCoder does not invent a process ID or completion status for them. Hardening still requires independent verification output.

### Tiered AI Engineering

Tiered AI Engineering is the methodology behind the standard profiles: right-size orchestration to task complexity, use affordable sustained implementation for routine work, apply independent review where risk justifies it, escalate only genuine stalls, isolate audits, keep summarization cheap, and preserve human control over scope and publication. It is a configuration pattern, not a requirement to use a particular vendor.

## Git automation

Git automation is a deterministic Rust lifecycle operation. It does not ask Jev to decide whether a commit or push is safe.

| Mode | Behavior |
| --- | --- |
| `manual` | No automatic commits or pushes; this is the default |
| `local-checkpoints` | Create verified local checkpoints on configured triggers without pushing |
| `verified-publish` | Commit verified work and publish only to an explicitly authorized destination |

To enable verified local checkpoints for an autonomous mission without authorizing any remote push, set `git.mode` to `local-checkpoints` and allow intermediate checkpoints in `auto.json` (or via `goshcoder setup --advanced`):

```sh
goshcoder auto set git.mode local-checkpoints
goshcoder auto set git.allowIntermediateLocalCheckpoints true
goshcoder git status
```

Authorize and inspect remote publication separately and explicitly:

```sh
goshcoder git authorize --remote origin --branch dev/feature
goshcoder git status
goshcoder git checkpoint "feat: complete verified milestone"
goshcoder git publish --dry-run
goshcoder git publish
```

`--allow-hardening-ff` is an additional explicit grant for fast-forwarding the authorized destination from hardening. `--local-only` records local-only authorization. Revoke remote publication with `goshcoder git revoke`.

Agent-owned files carry content fingerprints and Git blob hashes. Pre-existing dirty human files are preserved untouched, internal Ralph metadata under `.ralph/` is excluded from agent checkpoints, and external coding-agent turns are validated against a synchronous turn-start snapshot so agent-authored edits are not misclassified as ambiguous while pre-existing or interleaved human edits still pause safely. Before commit or push, GoshCoder scans for secrets. Before publication, it checks verification, bound Advisor approval where required, unresolved findings, background jobs, staged changes, and the remote relationship.

GoshCoder never force-pushes or rewrites published history. Remote divergence pauses publication with local commits intact. An interrupted push records publication intent so restart reconciliation can determine whether the push already happened instead of creating a duplicate or reporting false success.

## Provider failover

Failover classifies a failure before replacing a team. The classes include confirmed subscription exhaustion, temporary HTTP 429 rate limiting, service outage, expired or revoked authentication, unsupported model, provider model limit, network failure, metered budget exhaustion, and unknown.

Failover is disabled by default. When enabled, temporary rate limits normally remain on the same provider with bounded exponential backoff and `Retry-After` handling. Team replacement is for failures that make the current role unavailable, not for every transient error.

```sh
goshcoder failover status
goshcoder failover test executor exhaustion
goshcoder failover approve
goshcoder failover restore
```

The strategies are `disabled`, `ordered-deterministic`, `intelligent-recommendation`, and `recommendation-with-approval`. Jev can recommend an eligible team from bounded metadata, but Rust validates the recommendation before applying it. The permanent `auto.json` profile is not rewritten; configured and effective temporary teams remain separate.

Failover covers all five roles across all profiles. Self-review bans, provider-family diversity, minimum audit capability, and budgets are revalidated after every replacement. Billing policies are:

| Policy | Effect |
| --- | --- |
| `subscription-only` | Reject metered fallback; this is the default |
| `prefer-subscription-with-authorized-metered` | Prefer subscription capacity but permit explicitly authorized metered fallback |
| `any-authorized-within-budget` | Allow any authorized candidate within budget |

Approvals stay bound to their original reviewer and content. An unavailable Advisor never triggers arbitration. Restoration policies include `next-safe-checkpoint`, `after-current-milestone`, and `manual-only`, with anti-flapping hold windows.

## Mission scope and roadmap authorization

Long missions need an authoritative distinction between approved phases and new work. No roadmap is authorized until you run `scope authorize`. Mission scope then provides that boundary and survives restarts, context rotation, audits, hardening, failover, and Advisor replacement.

```sh
goshcoder scope authorize --roadmap ROADMAP.md \
  --policy approved-roadmap-progression \
  --exclude "Do not add external network services"
goshcoder scope status --json
goshcoder scope policy approved-roadmap-with-bounded-improvements
goshcoder scope decide approve-phase --request-id <id>
```

Authorization pins the roadmap's SHA-256 and structural phase fingerprints. Routine progress checkoffs (including marking completed phases `[x]` or `(complete)`) are allowed. Adding a phase, objective, or exclusion bypass creates drift and requires a decision. The policies are `strict-task-scope`, `approved-roadmap-progression`, `approved-roadmap-with-bounded-improvements`, and `ask-before-material-expansion`.

When GoshCoder needs a decision, it presents the proposed work and why it is outside scope. The options are `approve-action`, `approve-phase`, `approve-roadmap`, `reject`, and `pause`. Decisions are persisted with a request ID and fingerprint, and repeated identical requests are not asked again. Models and configuration imports cannot expand those decisions.

## Configuring sustained unattended engineering (2.4.3)

Sustained unattended Full Auto requires explicit workspace authorization before starting. Without persisted mission scope and Git checkpoint settings, GoshCoder defaults to conservative pause behavior rather than silently assuming delegation.

1. Authorize the mission roadmap and routine engineering policy in the workspace:

   ```sh
   goshcoder scope authorize --roadmap ROADMAP.md \
     --policy approved-roadmap-with-bounded-improvements \
     --exclude "Do not flash physical hardware or push to remote branches"
   ```

   Use `approved-roadmap-with-bounded-improvements` when the engineering team should sequence implementation across authorized roadmap phases, select between routine technical alternatives, add regression tests, fix defects, perform bounded refactoring, and defer non-blocking follow-up items with documented justification.

2. Enable verified local Git checkpoints if you want the runtime to commit verified milestones automatically while preserving pre-existing dirty human files and keeping remote publication off:

   ```sh
   goshcoder auto set git.mode local-checkpoints
   goshcoder auto set git.allowIntermediateLocalCheckpoints true
   ```

3. Align operational ceilings across `advisor.json` and `auto.json`. A tight `advisor.json` `maxPerTask` limit (for example, 8 or 100) overrides a higher `auto.json` `budgets.advisor.maxCalls` budget and pauses multi-day missions early. Run `goshcoder auto status` to check for `LIMIT WARNING` notices before leaving a mission unattended.

4. Verify effective configuration with `goshcoder auto status`, `goshcoder scope status`, and `goshcoder config validate --json`.

### Parent missions and temporary objectives

GoshCoder separates the overarching parent mission from temporary lifecycle phases:

- The parent engineering mission records the full authorized objective (up to 65,536 characters), a concise summary, and the active authorized roadmap phase.
- Temporary objectives track bounded phases such as Independent Audit Stage 1, Independent Audit Stage 2, Feature-Freeze Hardening, and Specialist Escalation.
- When Hardening or Specialist Escalation finishes with fresh passing verification and mandatory independent Advisor approval, GoshCoder clears the temporary objective, records it as completed, restores the configured sustained return profile, refreshes the Advisor and Ralph prompt context with the restored parent mission, and resumes the preserved Ralph loop without resetting its name or iteration counter.
- Non-blocking audit findings remain tracked for optional follow-up and do not block return to the parent mission or later roadmap progression.

### How Full Auto handles executor BLOCKED declarations

In manual Ralph loops, an executor's `<promise>BLOCKED</promise>` pauses the loop immediately. In Full Auto, GoshCoder evaluates the blocker in deterministic Rust policy before suspending the mission:

1. Hard human boundaries always pause immediately. Explicit scope exclusions, unapproved material scope expansion, budget or spending-cap increases, unauthorized remote Git publication, destructive or irreversible actions, credential or permission changes, and active durability fences cannot be overridden by any model or by Jev.
2. When the executor asks permission to commit verified changes and `git.mode` is explicitly `local-checkpoints` (or `verified-publish`), GoshCoder executes the deterministic verified local checkpoint directly (preserving human files, scanning for secrets, and excluding `.ralph/`) and resumes the mission. When Git remains `manual`, GoshCoder pauses with a `Configuration` diagnosis showing the exact command to authorize local checkpoints if desired.
3. When a mission scope is explicitly authorized and the blocker is a routine engineering decision or stale post-hardening scope restriction, GoshCoder resolves it within the existing mandate and continues the Ralph loop with authoritative parent-mission context.
4. An anti-loop guard tracks consecutive blocker recovery attempts keyed to the workspace state (`HEAD`, dirty tree, and Ralph iteration). After two recovery attempts without workspace progress, GoshCoder pauses cleanly with an `Orchestration` diagnosis rather than spinning indefinitely.

### When human intervention remains necessary

Delegated Full Auto authority does not remove human control over consequential boundaries. GoshCoder still pauses for explicit operator authorization on:

- Any action matching an explicit mission exclusion or expanding scope beyond the authorized roadmap.
- Any request to raise monetary spending limits, call caps, or provider billing authorization.
- Any remote Git push to an unauthorized repository or branch, or any remote divergence.
- Ambiguous concurrent human edits or detected secrets during a Git checkpoint.
- Unresolved technical deadlocks escalated by the Independent Arbitrator.
- Unconfigured workspace state (missing `scope authorize`, manual Git mode when a commit is requested, or mismatched `advisor.json` call caps).

## Recovery and troubleshooting

### Diagnosing paused missions

Run `goshcoder auto status` to inspect why autonomous development stopped. Starting in 2.4.3, status output shows:

- `Parent mission` and `Active temporary objective` (or confirmation that the parent mission was restored after Hardening).
- `Mission scope` status distinguishing explicitly `AUTHORIZED` roadmaps from `NOT AUTHORIZED` workspaces.
- `Git automation` mode and last verified checkpoint.
- `LIMIT WARNING` notices when `advisor.json` ceilings conflict with `auto.json` task budgets.
- `Pause diagnosis` naming the pause category (`Configuration`, `HumanBoundary`, `Engineering`, `Provider`, `Budget`, or `Orchestration`), whether human authorization is genuinely required, which existing authority was evaluated, and the exact recovery command.

### General recovery sequence

1. Stop automation with `/auto pause` or `/auto off` if continuing would be unsafe.
2. Inspect `goshcoder auto status`, `goshcoder scope status`, `goshcoder git status`, `goshcoder auto history`, and `goshcoder config validate --json`.
3. Preserve `~/.goshcoder/agent/`, workspace `.goshcoder/`, `.ralph/`, and session archives before editing anything.
4. Restart with `goshcoder -continue` so the reconciliation path can process an interrupted transition without replacing the active Ralph mission identity.
5. Resume only after the reported state matches the work you expect.

### Symptom table

| Symptom | Likely cause and action |
| --- | --- |
| Mission paused after `<promise>BLOCKED</promise>` on routine engineering or commit | Run `goshcoder auto status` and read `Pause diagnosis`. If the category is `Configuration`, authorize the roadmap with `goshcoder scope authorize --roadmap ROADMAP.md --policy approved-roadmap-with-bounded-improvements` and enable local checkpoints with `goshcoder auto set git.mode local-checkpoints` before running `/auto resume`. |
| Executor stayed confined to a finished Hardening scope | Upgrade to 2.4.3 and run `goshcoder -continue`. Parent mission restoration injects the restored overarching objective, active roadmap phase, and closed-hardening status into both Ralph and Advisor context. |
| Advisor call ceiling reached unexpectedly during a long mission | Check `goshcoder auto status` for `LIMIT WARNING` notices showing a lower `advisor.json` `maxPerTask` cap than `auto.json` `budgets.advisor.maxCalls`. Raise `maxPerTask` deliberately with `/advisor set maxPerTask <n>` if authorized. |
| No Auto Mode decisions occur | Auto Mode is Manual, decision credentials are missing, or no profile is eligible. Run `goshcoder auto status` and `goshcoder auto test`. |
| A decision request returns HTTP 401 or 403 | Check the TypeSafe or OpenRouter credential and run `goshcoder auto test`. Authentication failures are not retried as transient outages. |
| A decision request times out or returns 429, 500, 503, or 529 | GoshCoder retries within bounds and then applies `decision.onFailure`. Use `/auto pause` or `/auto off` if the provider remains unavailable. |
| Summarization fails | Inspect `summarizer.onFailure`. `authoritative-state-only` continues without a narrative, while `pause` waits for review. |
| A transition appears stuck | Press `Esc`, then inspect `/auto history` and `goshcoder auto status`. Restart with `-continue` if a write-ahead transaction was interrupted. |
| `/auto resume` repeats completed work | Check the audit and lifecycle state rather than deleting it. Current releases use durable stage dispatch and reconciliation; old 2.3.x sessions may need the historical steps below. |
| Hardening does not exit | Confirm that every blocking finding is resolved and fresh passing verification is recorded. A timeout or unavailable Advisor is not approval. |
| Unmonitored external background job remains active | GoshCoder 2.4.2 automatically reconciles external background jobs from trustworthy provider evidence (`TaskStop`, task notifications/output markers, and OS/WSL process checks) and arranges fresh monitored or foreground verification when safe. For exceptional cases, inspect with `/auto jobs status` (or `goshcoder auto jobs status`), reconcile with `/auto jobs reconcile [job-id\|--all]`, or recover a confirmed-stopped job with `/auto jobs recover <job-id\|--all> [--status unverifiable\|cancelled\|failed] [--reason "<why>"] [--force]` (recovery never marks a job `completed`/`passed`). |
| Ralph does not resume | Check whether an audit or hardening phase still owns the lifecycle. Ralph resumes at its preserved iteration after the configured return conditions are met. |
| A budget stops work | Inspect `/auto status` and Provider Usage. Raise the cap deliberately or start a new task; budgets do not reset on rotation or restart. |
| Git checkpoint pauses | Run `goshcoder git status`. Commit or stash concurrent human edits, remove detected secrets, or resolve ambiguous ownership before retrying. |
| Git publish pauses | Reconcile the remote manually. GoshCoder will not force-push over collaborator commits. |
| A temporary failover team remains | Run `goshcoder failover status`, wait for the reset and hold window, or use `goshcoder failover restore`. |
| Scope clarification keeps appearing | Run `goshcoder scope status`, inspect the request ID and drift summary, and persist an explicit decision. Reauthorize intentionally changed roadmaps. |

### Configuration recovery

```sh
goshcoder config validate --json
goshcoder config backups
goshcoder config rollback <backup-path>
goshcoder config rollback <backup-path> --yes
```

The first rollback command previews the restore; `--yes` applies it. `/config abort` cancels a pending configuration activation. Saving or importing during active work defers activation to a safe checkpoint rather than resetting Ralph, audits, approvals, budgets, or usage history. If a durability recovery fence is reported, resolve it before applying new configuration.

### Historical 2.3.x session recovery

The following procedures preserve context for older sessions. They are not required for a clean 2.4.x installation. Upgrade with a current installer or `make build`, and keep the original agent directory and workspace state untouched until the upgraded binary has opened the session successfully.

For a 2.3.5 session stuck in Hardening with the `audit` profile active:

```sh
goshcoder auto status
goshcoder auto resume
goshcoder auto override clear
goshcoder -continue
```

Current reconciliation detects the Hardening/audit mismatch, applies the configured hardening profile atomically, clears only the invalid pre-implementation review marker, and preserves valid audit approvals, findings, spend, and Ralph state.

For a completed but unreconciled 2.3.4 Stage 1 audit, upgrade and run `goshcoder -continue`. Startup reconciliation submits the preserved structured result through the same validation and Advisor-review path as a live result. Do not create a replacement audit manually.

For a 2.3.2 hardening session, inspect `goshcoder auto status`. If it reports that recovery is available, `goshcoder auto resume` completes the remaining deterministic transition. If blocking findings remain, continue verification in the terminal interface instead.

For a 2.3.1 session, reopen with `goshcoder -continue -auto=full` and then run `/auto resume`. This restores the persisted lifecycle before applying new work.

To replace a configured model in an older session, such as moving an auditor from one provider to another, configure the new target first, validate its binary, authentication, model, and reasoning capability, then use `goshcoder auto profile reapply --resume`. The old incomplete audit is archived rather than deleted, and approvals are not transferred to the new reviewer.

## Verification and evidence

Three kinds of verification have different meanings:

- Deterministic unit and integration tests exercise policy, migration, persistence, and protocol behavior with fixtures and stand-ins. They are reproducible and are the primary automated evidence.
- Compiled-binary, installer, stress, and soak tests exercise process, filesystem, terminal, and release behavior. Long-duration results are tied to the release and environment where they were recorded.
- Live-provider acceptance exercises real vendor CLIs or APIs. It is account-, version-, region-, and date-specific, and it is not reproduced by ordinary tests.

See the [testing guide](testing/index.md) for commands and the [evidence index](evidence/index.md) for machine-readable records. The 2.4.0 changelog entry records native Windows live-provider, ConPTY wizard, Git, failover, performance, and soak results. Those are historical release records. This guide does not claim that they were rerun for 2.4.1 or for another operating system.

Before relying on Full Auto, perform your own evaluation in a disposable repository. Check classification quality against your rubric, verify billing and fallback behavior, and confirm that recovery works with the providers and agent versions you actually use.