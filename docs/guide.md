# GoshCoder user guide

## Introduction

GoshCoder is a terminal coding agent that can use model provider application programming interfaces (APIs) directly or drive coding agents that are already installed and signed in. It can also run unattended engineering missions with a three-model team: a Coder does the work, an Advisor reviews it, and an Engineering Lead settles disputes and directs recovery, all scheduled by a deterministic Rust engine.

This guide is for people installing and operating GoshCoder. It explains first-run configuration, everyday tasks, and recovery. The [reference](reference.md) is the authoritative source for command flags, configuration fields, lifecycle rules, and security boundaries. The [mission guide](mission-guide.md) provides the operational procedure for unattended work.

Three ideas explain most of the interface:

- The Coder performs the work. It can be a direct API model or an external coding agent; in an ordinary session it is simply the model you talk to.
- Review roles are separate models. The Advisor reviews completed work and audits the workspace; the Engineering Lead stays dormant until a disagreement, a bound, or a failure needs a senior decision.
- Deterministic Rust code governs every lifecycle step. Models give structured recommendations; the engine decides what happens next, enforces budgets and authorization, and asks you only for genuine authorization decisions.

Nothing runs unattended by default. A mission starts only when you run `goshcoder mission start` in a workspace whose team is configured.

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

The wizard configures the team that runs missions. It is not needed for ordinary interactive use.

```sh
goshcoder setup
goshcoder setup --advanced
goshcoder setup --project
goshcoder setup --edit
```

![Team setup wizard, step 1 of 9: the Coder, with its model, reasoning effort and metered-charge setting](screenshots/wizard-step1-coder.png)

![The model picker over installed coding agents and configured providers, with billing shown per model](screenshots/wizard-model-picker.png)

Basic mode shows the decisions every team needs. Advanced mode adds the per-role limits and the bounds on autonomous behavior that rarely change. `--project` edits `.goshcoder/team.json` inside a trusted repository, which may set roles and preferences but never widens budgets, Git permissions, or billing authorization. `--edit` opens on the review step of an existing configuration. `/setup` and `/settings` open the same wizard from an interactive session.

The nine steps are:

1. Coder: the model that does the engineering work.
2. Advisor: the independent reviewer; it must differ from the Coder.
3. Engineering Lead: the dispute-resolution and recovery authority; it must differ from the Coder.
4. Mission authorization: scope policy, roadmap files, exclusions, and workspace boundaries applied when a mission starts.
5. Budgets: the metered spending limit and per-role call limits. Subscription and coding-agent sessions are never charged invented dollar amounts.
6. Git permissions: manual, local checkpoints, or verified publication, and the repositories authorized for publication.
7. Review and audits: whether every completed assignment is reviewed, revision rounds before a dispute, audit cadence, and the managed verification commands.
8. Fallbacks: authorized replacements for a role whose model becomes unavailable.
9. Review and save: validation issues, the sections that changed, and the atomic save with a timestamped backup.

Use arrow keys or `j`/`k` to move, `Enter` or `Space` to edit, `Tab` and `[` to change steps, `a` to switch Basic and Advanced, `r` to rescan installed agents, `?` for help, and `Esc` to leave with unsaved-change protection. The model picker searches installed coding agents and configured providers and offers only the reasoning levels a model supports.

### Understand configuration locations and trust

Global configuration lives in `~/.goshcoder/agent/`. Project configuration lives in `.goshcoder/` or `.mcp.json` in the repository. Project resources are ignored until you run `goshcoder trust` or `/trust`. This prevents a cloned repository from silently enabling project prompts, Model Context Protocol (MCP) servers, automation, or weaker limits.

The main files are:

| File | Purpose |
| --- | --- |
| `auth.json` | Stored API credentials and the OpenRouter login, in pi-compatible format |
| `team.json` | The Coder, Advisor and Engineering Lead, mission authorization defaults, budgets, Git permissions, review and verification settings |
| `advisor.json` | The interactive session advisor and its arbitrator |
| `missions/<workspace key>/` | The workspace's mission record (`mission.json`), its append-only journal (`events.jsonl`), and archived missions |
| `sessions/` | Saved session transcripts |
| `*.json.bak-<timestamp>` | The previous version of a configuration file, kept whenever one is rewritten |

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

It records a session only with `-continue`, `-session`, or `-name`. Use `-no-session` when you explicitly do not want a recording. For unattended work use a mission (`goshcoder mission run`) rather than `run`; a mission carries its own authorization, budgets, verification, and recovery.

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

The session advisor can review plans, risky operations, repeated failures, and completed work in your own interactive sessions. Its arbitrator is a separate read-only role for unresolved technical disagreements. It does not run merely because work is slow or tests fail.

This advisor belongs to interactive sessions. A mission's Advisor and Engineering Lead are configured in `team.json` and run through the mission engine; the session advisor leaves mission turns alone.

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

The same functionality is available through `goshcoder ralph <subcommand>`. State is stored in the workspace `.ralph/` directory and can be resumed with `goshcoder -continue`. Ralph does not make an unsafe action safe by itself; combine it with suitable permissions, advisor review, and budgets.

A mission uses the same durable loop mechanics for each of its assignments and keeps the Coder's notebook in `.ralph/mission-<id>.md`; you do not start Ralph yourself for a mission.

### Run a mission

A mission is one authorized objective that the team runs unattended. Configure the team with the wizard, then start the mission from the workspace root:

```sh
goshcoder mission start --objective "Implement the parser phase of ROADMAP.md" --roadmap ROADMAP.md --policy approved-roadmap-progression --git local-checkpoints --budget 25
goshcoder
```

Opening GoshCoder in that workspace runs the mission in the fullscreen session, with the sidebar showing the three roles, the phase, the current assignment, verification jobs, checkpoints, and provider usage. `goshcoder mission run --max-turns 200` drives the same mission without a terminal and exits when it completes, fails, pauses, needs you, or reaches the limit.

The engine breaks the objective into assignments, runs the Coder, verifies every completion claim with the configured commands, has the Advisor review the verified result, settles disputes through the Engineering Lead, checkpoints verified work when Git permits, rotates sessions as contexts fill, and recovers from provider failures. It asks you only for scope expansion, spending beyond the budget, external or destructive actions, credentials, infrastructure, and failures it cannot recover from:

```text
/mission status
/mission pause
/mission resume
/mission decide <request-id> approve --note "go ahead"
/mission abandon
```

While a mission runs it owns the Coder's session; typing a prompt is refused with a notice until you pause; Esc pauses it. `goshcoder mission pause`, `resume` and `decide` also work from another terminal. The [mission guide](mission-guide.md) explains the roles, the lifecycle, disputes, verification, budgets, recovery, and the migration from 2.x.

### Automate Git checkpoints and publication

Git automation is manual by default:

| Mode | Behavior |
| --- | --- |
| `manual` | GoshCoder does not commit or push automatically |
| `local-checkpoints` | Creates local checkpoints on configured triggers without pushing |
| `verified-publish` | Creates the same checkpoints, and lets `goshcoder git publish` send verified ones to an explicitly authorized repository, remote, and branch |

Authorize a destination explicitly:

```sh
goshcoder git authorize --remote origin --branch dev/feature
goshcoder git status
goshcoder git checkpoint "feat: complete verified milestone"
goshcoder git publish --dry-run
goshcoder git publish
```

GoshCoder records which files the team changed and leaves pre-existing dirty human files alone; ambiguous ownership pauses the checkpoint and the mission asks the Coder to remediate it. Publication requires verified work, clean secret scanning, an explicit authorization, and a safe fast-forward relationship. It never force-pushes or rewrites published history. Remote divergence pauses with local commits preserved.

### Configure fallbacks

Each role may list authorized fallback models in `team.json` (wizard step 8). Provider failures are classified deterministically: temporary rate limits are waited out with bounded backoff and `Retry-After` handling, and only a confirmed exhaustion, expired authentication, or unsupported model moves the role to its next fallback. A fallback replaces a role; it never adds one, and the Advisor and Lead must still differ from the Coder. A role never incurs metered charges unless its `meteredAllowed` is true, so nothing selects an expensive provider on its own.

### Read usage and allowance information

The sidebar separates the active engineering team from provider consumption. Model-first role cards show the actual model identity when an agent exposes it, while Provider Usage groups allowances by verified subscription account. Missing values are shown as unavailable rather than zero.

Metered API spend, task budget, session spend, unpriced usage, and an optional provider account balance are separate values. A temporary HTTP 429 response is not treated as subscription exhaustion. On short terminals, Provider Usage collapses and yields space to the team; `F2` opens expanded details and `F4` opens the narrow-screen overlay.

![Provider usage and engineering team sidebar](screenshots/tui-240-sidebar.png)

This screenshot was captured for 2.4.0 and has not been recaptured for 3.0.

## Settings reference

The setup wizard is preferred for routine changes. For automation and review, `team.json` uses schema version 3 and camelCase fields. A minimal example is:

```json
{
  "schemaVersion": 3,
  "coder": { "provider": "muse-code", "model": "muse-ember-1.1", "reasoning": "high" },
  "advisor": { "provider": "claude-code", "model": "opus" },
  "lead": {
    "provider": "codex-cli",
    "model": "default",
    "fallbacks": [{ "provider": "openrouter", "model": "google/gemini-4-neon", "meteredAllowed": true }]
  },
  "authorization": {
    "scopePolicy": "approved-roadmap-progression",
    "roadmapPaths": ["ROADMAP.md"],
    "exclusions": ["Do not push to remote branches"]
  },
  "budget": { "maxSpendUsd": 25.0 },
  "git": { "mode": "local-checkpoints", "secretScanning": true },
  "review": { "reviewEachAssignment": true, "maxRevisionRounds": 2, "auditEveryAssignments": 8 },
  "verification": { "commands": ["cargo test"], "required": true, "timeoutSeconds": 14400 }
}
```

This example is illustrative, not a recommended vendor combination. The Advisor and the Lead must be different models from the Coder. Missing fields receive defaults, unknown fields are rejected by validation, and a file with an unsupported future schema version is not loaded. `goshcoder mission team` prints the effective team and any validation issues.

The [reference](reference.md#missions) documents every field, the defaults, the bounds on autonomous behavior, and the mission record.

## Backup and recovery

Back up `~/.goshcoder/agent/` before a major upgrade or migration. Include project `.goshcoder/` directories if they contain trusted project settings, and keep the workspace `.ralph/` directory when preserving an active mission's notebook.

Every rewrite of `team.json` or `advisor.json` keeps the previous version beside it as `<name>.json.bak-<timestamp>`; restore one by copying it back. The mission record is written atomically with a previous-version fallback (`mission.json.prev`), and its journal is append-only with a checksum per line. A torn journal line is quarantined on load rather than losing the record.

To recover an interrupted mission, start GoshCoder again in the workspace or run `goshcoder mission run`. The engine re-dispatches the work that was in flight, reruns verification that was running, and never counts transcript messages twice. If the mission waits for you or verification keeps failing, `mission status` names the exact reasons; see [Recover a stuck mission](mission-guide.md#recover-a-stuck-mission). Inspect `goshcoder mission status` and `goshcoder mission log` before deleting anything by hand, and do not delete mission files while the runtime is active.

## Import and export

`team.json` contains no credentials, so it can be copied between machines as it is. API keys and agent sign-ins are never part of it; configure them on each machine with `goshcoder auth set` or the vendor's own CLI.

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

Open the model picker again and choose a model offered for the configured provider. GoshCoder prevents unsupported reasoning levels and invalid authentication combinations. If you edited `team.json` directly, run `goshcoder mission team`, which reports validation issues, and correct the indicated field. Avoid copying model names from another account or gateway without checking `goshcoder models`.

### A mission does not start

Run `goshcoder mission team`. Common causes are an incomplete team (all three roles must be configured and the Advisor and Lead must differ from the Coder), a model that is not available to your account, an invalid `team.json`, or a mission that already exists in the workspace (archive or abandon it first). Interactive use remains available while a mission cannot start.

### A turn, review, or retry appears stuck

Press `Esc` to cancel the active operation. Network requests, provider discovery, Advisor reviews, and summarization run off the UI thread, so the interface should remain responsive. If a provider returns HTTP 429, GoshCoder applies bounded backoff and honors `Retry-After` rather than immediately changing providers. Use `/mission pause` when you want the team to stop after the current turn.

### Git automation pauses

Run `goshcoder git status`. Ambiguous file ownership means a human and an agent may both have changed the same file; commit or stash the human work separately. Remote divergence requires manual reconciliation and a non-destructive push. Secret scanning blocks the operation until the reported content is removed from the agent-owned changes. Publication never force-pushes.

### A fallback model is not used

This is usually intentional. A temporary rate limit or outage is retried with backoff rather than treated as exhaustion, and a fallback whose `meteredAllowed` is false is never charged. Check `goshcoder mission log` for the classified failure and the recovery attempts.

### A resumed session looks inconsistent

Inspect `goshcoder mission status`, `goshcoder mission log`, and the latest session with `goshcoder sessions show <id>`. Restarting GoshCoder in the workspace re-dispatches interrupted work from the record. Do not delete `missions/`, `.ralph/`, or session files while diagnosing a problem.

### Collect diagnostic information

Include the output of `goshcoder version`, `goshcoder providers`, `goshcoder mission team`, and, for a mission, `goshcoder mission status` and `goshcoder mission log`. Remove API keys, tokens, personal paths, and proprietary source before sharing. The [known limitations](limitations/index.md) and [evidence index](evidence/index.md) explain which environments and behaviors have recorded verification.