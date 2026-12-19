# GoshCoder user guide

## Introduction

GoshCoder is a terminal coding agent that can use model provider application programming interfaces (APIs) directly or drive coding agents that are already installed and signed in. It can also coordinate review and automated development work around those models: an Advisor reviews plans and changes, an Independent Arbitrator handles genuine deadlocks, Ralph repeats bounded implementation iterations, and Auto Mode manages multi-stage engineering workflows.

This guide is for people installing and operating GoshCoder. It explains first-run configuration, everyday tasks, and recovery. The [reference](reference.md) is the authoritative source for command flags, configuration fields, lifecycle rules, and security boundaries. The [Auto Mode guide](auto-mode-guide.md) provides a deeper operational procedure for unattended work.

Three ideas explain most of the interface:

- The executor performs the work. It can be a direct API model or an external coding agent.
- Review roles are separate. The Advisor reviews at policy checkpoints, while the Arbitrator stays dormant unless a technical disagreement exhausts the configured revision rounds.
- Deterministic policy governs automation. TypeSafe Jev recommends discretionary decisions in Auto Mode, but Rust code validates lifecycle transitions, permissions, billing pins, budgets, and audit gates.

Manual mode is the default. No Auto Mode decision calls or automatic lifecycle transitions occur until you select Assisted or Full Auto.

## Installation

Use the prebuilt installer for your platform, or build from a checkout as described in the [README installation section](../README.md#installation). Continuous integration (CI) builds and tests Linux, macOS, and Windows, and release archives cover Linux x86-64 and ARM64, macOS x86-64 and Apple silicon, and Windows x86-64. Other environments are not covered by that build matrix.

After installation, confirm that the binary runs and inspect provider status:

```sh
goshcoder version
goshcoder providers
```

The provider command lists direct API providers, gateways, and external coding agents. It also reports which credentials or agent sign-ins are available. You do not need to configure every provider; one working model is enough to start.

## Initial configuration

### Choose how to reach a model

For direct API access, run `goshcoder auth set <provider>` or set the provider's usual environment variable. For example:

```sh
goshcoder auth set anthropic
goshcoder auth set openrouter
```

`goshcoder auth login openrouter` is the only built-in OAuth-style login. It creates a metered OpenRouter API key. Other providers either use an API key, ambient cloud credentials, or a gateway.

For subscription-backed use, install and sign in to the vendor's own coding agent, then choose one of its models. GoshCoder does not read or store that agent's login token.

| GoshCoder provider | Program | Sign-in command |
| --- | --- | --- |
| `claude-code` | `claude` | Sign in through Claude Code |
| `codex-cli` | `codex` | Sign in through Codex |
| `muse-code` | `muse` | Sign in through Muse Code |
| `copilot-cli` | `copilot` | `copilot login` |
| `grok-build` | `grok` | `grok login` |
| `kimi-cli` | `kimi` | `kimi login` |
| `mistral-vibe` | `vibe-acp` | `vibe --setup` |
| `opencode-cli` | `opencode` | `opencode auth login` |
| `devin-cli` | `devin` | `devin auth login` |
| `kiro-cli` | `kiro-cli` | `kiro-cli login` |
| `antigravity` | `agy` | Run `agy` and sign in |

Some agents also support an API key through their own environment. GoshCoder warns when such a variable may change which account or billing method an agent uses. It does not modify your environment.

### Run the setup wizard

The 10-stage wizard is the safest way to configure an engineering team:

```sh
goshcoder setup
goshcoder setup --advanced
goshcoder setup --project
goshcoder setup --edit
```

Basic mode shows the decisions needed for ordinary use. Advanced mode exposes Auto Mode, audit, Git, failover, scope, and budget settings. `--project` edits `.goshcoder/auto.json` inside a trusted repository. `--edit` goes directly to the engineering team stages. `/setup` and `/settings` open the same wizard from an interactive session.

The stages are:

1. Welcome and preset: choose Basic or Advanced, global or project scope, and a preset such as Single-agent development, Economical engineering, Tiered AI Engineering, Balanced engineering, Maximum assurance, or Custom.
2. Providers and authentication: discover installed agents and configured credentials, optionally with cancellable live connection tests.
3. Engineering team: configure executor, Advisor, and optional Arbitrator for the `simple`, `architecture`, `sustained`, `specialist`, `audit`, and `hardening` profiles. The searchable picker only offers supported reasoning levels for the selected model.
4. Auto Mode and mission scope: choose Manual, Assisted, or Full Auto, configure the decision engine, and set roadmap authorization defaults.
5. Context and audits: configure the tool-less summarizer, context rotation thresholds, and two-stage audit cadence.
6. Git automation: choose manual, local checkpoints, or verified publication and set checkpoint triggers.
7. Provider failover: configure failure handling, billing isolation, approved replacements, and rate-limit recovery.
8. Budgets and limits: set metered spend, call, and token limits. Subscription sessions are not assigned invented dollar costs.
9. Validation and review: inspect diagnostics and configuration diffs, export or import a portable bundle, or roll back a backup.
10. Save and activate: write atomically with a recoverable backup. During active work, activation is deferred to a safe checkpoint instead of resetting mission state.

Use arrow keys or `j`/`k` to move, `Enter` or `Space` to edit, `[` and `]` to change stages, `a` to switch Basic and Advanced, `?` for help, and `Esc` to leave with unsaved-change protection.

![Configuration wizard welcome and engineering presets](screenshots/wizard-stage1-welcome.png)

### Understand configuration locations and trust

Global configuration lives in `~/.goshcoder/agent/`. Project configuration lives in `.goshcoder/` or `.mcp.json` in the repository. Project resources are ignored until you run `goshcoder trust` or `/trust`. This prevents a cloned repository from silently enabling project prompts, Model Context Protocol (MCP) servers, automation, or weaker limits.

The main files are:

| File | Purpose |
| --- | --- |
| `auth.json` | Stored API credentials and the OpenRouter login, in pi-compatible format |
| `auto.json` | Auto Mode, engineering profiles, audits, budgets, Git automation, failover, and mission scope |
| `advisor.json` | Advisor and Arbitrator settings |
| `auto/state-*.json` | Per-workspace Auto Mode lifecycle and mission state |
| `sessions/` | Saved session transcripts |
| `backups/` | Atomic configuration backups |

Set `GOSHCODER_AGENT_DIR` to use a different global directory, for example for an isolated test environment. GoshCoder otherwise requires `HOME` on Unix or `USERPROFILE` on Windows so the location cannot silently fall back to a relative directory.

`auth.json` is protected by filesystem permissions, not encryption. On Unix it uses `0600`. On Windows it is stored under your user profile and inherits the profile's access controls; GoshCoder does not apply a separate access control list. Avoid placing credentials in shell history, screenshots, exported bundles, or shared configuration.

## Common tasks

### Start an interactive session

```sh
goshcoder
goshcoder -m anthropic/claude-sonnet-5
goshcoder -m codex-cli/default
```

Type a prompt in the composer. Press `/` for the command palette, `Ctrl+L` for the model picker, and `Esc` to cancel the active operation. `-continue` reopens the latest session for the workspace, while `-resume` lets you choose one.

Built-in file, shell, and web tools are enabled in chat by default. Fullscreen mode is the default on a terminal. Line mode remains available for constrained terminals, but the interactive setup wizard requires fullscreen mode.

### Run a one-shot task

`goshcoder run` executes one prompt and exits nonzero when the turn fails. It has no tools unless you request them:

```sh
goshcoder run -tools "run the test suite and summarize failures"
```

It records a session only with `-continue`, `-session`, or `-name`. Use `-no-session` when you explicitly do not want a recording. For unattended Auto Mode in a one-shot run, set `nonInteractive` deliberately and use a configuration with bounded permissions and budgets.

### Use an external coding agent

Select the agent's model and send work normally:

```sh
goshcoder -m codex-cli/default
goshcoder -m copilot-cli/default
goshcoder -m opencode-cli/default
```

The agent keeps its own tools, permission rules, model settings, and sign-in. GoshCoder's `-tools` switch does not reach inside the agent's loop. Use `/permissions` or `-agent-permissions` to choose how GoshCoder answers the agent's permission requests:

- `ask` is the default. Requests appear in the terminal for approval.
- `full` starts or configures the agent in its allow-everything mode where supported. Planning and Advisor consultations remain read-only.

Only the user can enable `full`; a repository or environment variable cannot enable it. Use full permissions in a container or disposable checkout. The [reference](reference.md#full-permissions) lists per-agent behavior.

Other integration points:

- `/planner` starts a read-only planning session. For agents without an enforceable read-only mode, GoshCoder withholds write and shell capability where the agent protocol permits.
- `/compact` asks the external agent to compact its own context where supported.
- `@path/to/image.png` attaches an image to the prompt.
- Configured MCP servers are passed to supported agents, except during planning and read-only consultations.
- Each vendor has its own terms for automation through another tool. Review [the vendor terms](reference.md#the-vendors-terms) before unattended use.

### Configure Advisor review and arbitration

The Advisor can review plans, risky operations, repeated failures, and completed work. The Arbitrator is a separate read-only role for unresolved technical disagreements. It does not run merely because work is slow or tests fail.

```text
/advisor
/advisor on
/advisor arbitrator on
/advisor arbitrator test
```

Advisor policies determine when review runs. `strict` reviews more checkpoints than `balanced`. `maxRevisionRounds` bounds executor and Advisor revisions; only an unresolved disagreement at that boundary can invoke the configured Arbitrator.

Arbitration uses a bounded, secret-redacted evidence package containing the requirements, scope, positions, diffs, and verification state. A malformed or contradictory verdict fails closed and pauses for you. The Arbitrator cannot waive workspace confinement, high-risk approvals, credential rules, or missing and stale tests.

For unattended work, set `onUnavailable` deliberately. `pause` waits for a person. A fallback advisor or an explicitly authorized substitute advisor is a different mechanism from arbitration and does not transfer approvals to a new reviewer.

### Run a Ralph mission

Ralph repeats an objective with bounded iterations and reflection checkpoints:

```text
/ralph start add-tests Write focused tests for the parser and keep them passing
/ralph status
/ralph pause
/ralph resume
/ralph complete
```

The same functionality is available through `goshcoder ralph <subcommand>`. State is stored in the workspace `.ralph/` directory and can be resumed with `goshcoder -continue`. Ralph does not make an unsafe action safe by itself; combine it with suitable permissions, Advisor review, and budgets.

### Evaluate and use Auto Mode

Auto Mode has three operating modes:

| Mode | Behavior |
| --- | --- |
| Manual | No Jev calls or automatic orchestration; this is the default |
| Assisted | Jev evaluates work and GoshCoder stages consequential transitions for approval |
| Full Auto | Permitted transitions run automatically within configured profiles, rubric, permissions, billing pins, and budgets |

Before enabling Full Auto, configure a decision provider and a separate tool-less summarizer, create profiles, and validate connectivity:

```sh
goshcoder auth set typesafe
goshcoder auto test
goshcoder auto test "Refactor the storage recovery path"
goshcoder auto shadow 10
```

`auto test` without a prompt checks decision and summarizer connectivity. With a prompt it performs a dry-run classification without editing files or changing lifecycle state. `auto shadow` evaluates recent prompts without applying transitions. Review the classifications and then start with `/auto assisted`. Move to `/auto full` only after the proposed transitions match your intent.

The lifecycle can include Planning, Implementation, Verification, independent Audit Stage 1, Audit Stage 2, Hardening, and return to sustained development. A validated blocking audit result enters Hardening deterministically. Hardening requires resolved findings and fresh passing verification before returning to normal development. The Advisor's approval is bound to the exact audit ID, stage, revision, content hash, and reviewer identity, so an approval cannot be reused for different content.

Auto Mode supports eight budget ledgers: executor, advisor, arbitrator, decision engine, summarizer, specialist, audits, and total task. Zero means zero. Subscription sessions track calls and tokens but do not invent dollar spend.

The [Auto Mode guide](auto-mode-guide.md) covers configuration, lifecycle behavior, recovery, and historical migration notes.

### Automate Git checkpoints and publication

Git automation is manual by default:

| Mode | Behavior |
| --- | --- |
| `manual` | GoshCoder does not commit or push automatically |
| `local-checkpoints` | Creates local checkpoints on configured triggers without pushing |
| `verified-publish` | Publishes verified commits to an explicitly authorized repository, remote, and branch |

Authorize a destination explicitly:

```sh
goshcoder git authorize --remote origin --branch dev/feature
goshcoder git status
goshcoder git checkpoint "feat: complete verified milestone"
goshcoder git publish --dry-run
goshcoder git publish
```

GoshCoder records agent-owned file content fingerprints and Git blob hashes. Pre-existing dirty human files are left alone, and ambiguous concurrent ownership pauses the operation. Publication requires the configured verification and Advisor gates, no unresolved blocking findings, clean secret scanning, and a safe fast-forward relationship. It never force-pushes or rewrites published history. Remote divergence pauses with local commits preserved.

### Configure provider failover

Failover distinguishes confirmed subscription exhaustion, temporary HTTP 429 rate limits, outages, expired authentication, unsupported models, provider limits, network errors, budget exhaustion, and unknown failures. Temporary rate limits use bounded backoff and `Retry-After` handling instead of immediately replacing the team.

```sh
goshcoder failover status
goshcoder failover test executor exhaustion
goshcoder failover approve
goshcoder failover restore
```

A replacement team can cover the executor, advisor, arbitrator, summarizer, and decision engine without editing the permanent profile. The default billing policy is `subscription-only`; metered fallback requires explicit authorization. Self-review, provider-family diversity, minimum audit capability, and budget constraints are checked before a switch. An unavailable Advisor does not trigger arbitration, because an outage is not a technical disagreement.

### Authorize a multi-phase roadmap

Mission Scope separates approved roadmap progression from new scope:

```sh
# On Windows PowerShell, enter the next command on one line without backslashes.
goshcoder scope authorize --roadmap ROADMAP.md \
  --policy approved-roadmap-progression \
  --exclude "Do not add external network services"
goshcoder scope status
goshcoder scope policy approved-roadmap-with-bounded-improvements
goshcoder scope decide reject --request-id <id> --note "Outside the approved roadmap"
```

Authorization pins document SHA-256 digests and structural phase fingerprints. Routine progress checkoffs do not change the authorized scope. Adding phases or objectives creates roadmap drift and requires review. Persisted decisions are bound to a request ID and fingerprint.

The four policies are `strict-task-scope`, `approved-roadmap-progression`, `approved-roadmap-with-bounded-improvements`, and `ask-before-material-expansion`.

### Read usage and allowance information

The sidebar separates the active engineering team from provider consumption. Model-first role cards show the actual model identity when an agent exposes it, while Provider Usage groups allowances by verified subscription account. Missing values are shown as unavailable rather than zero.

Metered API spend, task budget, session spend, unpriced usage, and an optional provider account balance are separate values. A temporary HTTP 429 response is not treated as subscription exhaustion. On short terminals, Provider Usage collapses and yields space to the team; `F2` opens expanded details and `F4` opens the narrow-screen overlay.

![Provider usage and engineering team sidebar](screenshots/tui-240-sidebar.png)

This screenshot was captured for 2.4.0 and has not been recaptured for 2.4.1.

## Settings reference

The setup wizard is preferred for routine changes. For automation and review, `auto.json` uses schema version 2 and camelCase fields. A minimal example is:

```json
{
  "version": 2,
  "mode": "assisted",
  "defaultProfile": "sustained",
  "decision": {
    "provider": "typesafe",
    "model": "jev-latest",
    "confidenceThreshold": 0.65,
    "highImpactConfidenceThreshold": 0.80
  },
  "summarizer": {
    "enabled": true,
    "provider": "openai",
    "model": "gpt-4.1-mini",
    "auth": "environment",
    "onFailure": "authoritative-state-only"
  },
  "audit": {
    "enabled": false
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
      "ralphEnabled": true,
      "ralphMaxIterations": 50,
      "contextPolicy": "compact",
      "verificationRequired": true
    }
  }
}
```

This example is illustrative, not a recommended vendor combination. It defines only the `sustained` profile and disables independent audits so it is self-contained. Before enabling audits, define compatible `audit` and `hardening` profiles. GoshCoder validates the configured models against your catalog and connected providers. Missing fields receive defaults, and unknown forward-compatible fields are preserved. A configuration with an unsupported future schema version is not loaded; GoshCoder falls back to safe Manual defaults and reports the problem.

The [reference](reference.md#intelligent-auto-mode-typesafe-jev) documents the full schema, including rotation, audit, escalation, rate-limit recovery, Git, failover, and mission scope settings.

## Backup and recovery

Back up `~/.goshcoder/agent/` before a major upgrade or migration. Include project `.goshcoder/` directories if they contain trusted project settings. Keep `.ralph/` and the workspace state files when preserving an active mission.

Configuration writes create timestamped backups. Inspect and restore them with:

```sh
goshcoder config backups
goshcoder config validate
goshcoder config rollback <backup-path>
goshcoder config rollback <backup-path> --yes
```

The first rollback command previews the restore. Add `--yes` to apply it. A rollback also validates the resulting configuration. Exported configuration bundles deliberately exclude credentials, so importing one does not restore API keys or agent sign-ins.

To recover an interrupted Auto Mode transition, restart with `goshcoder -continue` and inspect `goshcoder auto status`. The write-ahead transaction journal either rolls back the uncommitted transition or completes adoption of an archived session. Do not delete state files while the runtime is active. The [Auto Mode recovery section](auto-mode-guide.md#recovery-and-troubleshooting) gives symptom-specific steps.

## Import and export

```sh
goshcoder config export --scope global team.json
goshcoder config import team.json --dry-run
goshcoder config import team.json --yes
```

Exports use a versioned JSON bundle and strip credentials, tokens, and session secrets. Import validates the bundle and previews a diff. It never silently authorizes new metered billing providers, Git publication destinations, project trust, or mission scope boundaries. Review the diff and grant those permissions separately.

Sessions can also be exported as JSONL, Markdown, or self-contained HTML:

```sh
goshcoder sessions list
goshcoder sessions export <id> transcript.html
goshcoder sessions export <id> --md notes.md
```

Review exported transcripts before sharing because prompts and tool output may contain source code or secrets.

## Accessibility

The terminal interface is keyboard driven. The composer, command palette, model picker, and wizard do not require a mouse. Wizard and sidebar layouts adapt across the tested terminal sizes from 80x24 through 200x60, with `F2`, `F3`, and `F4` providing alternate access to details on narrow screens.

Screen reader behavior, high-contrast themes, and assistive technology compatibility have not been independently verified. The browser handbook provides selectable text and search, but its accessibility has also not been audited. Report accessibility barriers as issues with the terminal, operating system, and assistive technology details.

## Troubleshooting

### The command is not found

Confirm that the installation directory is on `PATH`. `install.sh` prefers an existing user-writable Cargo or `~/.local/bin` path and may offer to update your shell profile. `install.ps1` installs to the configured user directory. Restart the shell after changing `PATH`, then run `goshcoder version`.

### No provider is configured

Run `goshcoder providers`. For an API provider, use `goshcoder auth set <provider>` or set its documented environment variable. For a coding agent, install and sign in to that agent first, then select `<agent>/default`. If an environment variable unexpectedly changes billing, GoshCoder reports the conflict but leaves the environment unchanged.

### The wizard reports an invalid model or reasoning level

Open the model picker again and choose a model offered for the configured provider. GoshCoder prevents unsupported reasoning levels and invalid authentication combinations. If you edited `auto.json` directly, run `goshcoder config validate --json` and correct the indicated field. Avoid copying model names from another account or gateway without checking `goshcoder models`.

### Auto Mode does not start

Check `goshcoder auto status` and `goshcoder auto test`. Common causes are missing decision credentials, an unavailable summarizer, no eligible profile, an unsupported future `auto.json` schema, or an untrusted project configuration. Manual mode remains usable while Auto Mode is unavailable. A Jev failure applies the configured `decision.onFailure` policy; deterministic Hardening completion can still proceed when its requirements are already satisfied.

### A turn, review, or retry appears stuck

Press `Esc` to cancel the active operation. Network requests, provider discovery, Advisor reviews, and summarization run off the UI thread, so the interface should remain responsive. If a provider returns HTTP 429, GoshCoder applies bounded backoff and honors `Retry-After` rather than immediately changing providers. Use `/auto pause` when you want automation to stop after the current safe boundary.

### Git automation pauses

Run `goshcoder git status`. Ambiguous file ownership means a human and an agent may both have changed the same file; commit or stash the human work separately. Remote divergence requires manual reconciliation and a non-destructive push. Secret scanning blocks the operation until the reported content is removed from the agent-owned changes. Publication never force-pushes.

### Failover does not use a metered API

This is intentional. The default billing policy is `subscription-only`. Authorize a different billing policy and budget explicitly if you want metered fallback. An unavailable Advisor also does not trigger arbitration.

### A resumed session looks inconsistent

Inspect `goshcoder auto status`, `goshcoder auto history`, and the latest session with `goshcoder sessions show <id>`. Restarting with `goshcoder -continue` runs the reconciliation path for incomplete transitions. Do not delete `auto/state-*.json`, `.ralph/`, or session archives while diagnosing a problem. If a configuration save is pending, use `/config abort` or the configuration recovery commands rather than editing state by hand.

### Collect diagnostic information

Include the output of `goshcoder version`, `goshcoder config validate --json`, `goshcoder providers`, and, for Auto Mode, `goshcoder auto status`. Remove API keys, tokens, personal paths, and proprietary source before sharing. The [known limitations](limitations/index.md) and [evidence index](evidence/index.md) explain which environments and behaviors have recorded verification.