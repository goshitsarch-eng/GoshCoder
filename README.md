<div align="center">

# GoshCoder

**A fast Rust terminal agent that turns your existing coding CLIs, subscriptions, and API keys into one governed engineering team.**

[![CI](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml/badge.svg)](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/goshitsarch-eng/GoshCoder)](https://github.com/goshitsarch-eng/GoshCoder/releases/latest)

![GoshCoder 2.4.0 Engineering Team, Git Automation, and Provider Usage Sidebar](docs/screenshots/tui-240-sidebar.png)

</div>

GoshCoder is a single-binary terminal coding agent for Linux, macOS, and Windows (compatible with [pi](https://github.com/earendil-works/pi) session and credential formats). It connects to **43 API providers and gateways** and drives **11 installed coding agents**—Claude Code, Codex, Muse Code, Copilot CLI, Grok Build, Kimi Code CLI, Mistral Vibe, OpenCode, Devin, Kiro, and Antigravity—through the official sign-ins you already have.

---

## How GoshCoder is different

Most coding tools lock you into one vendor, run one model at a time, and rely on prompts to keep long sessions on track. GoshCoder is built as a **Tiered AI Engineering (TAIE)** orchestrator with hard deterministic guardrails:

> **Jev recommends discretionary engineering decisions. Rust enforces mandatory lifecycle and safety rules.**

- **Interactive 10-stage Configuration Wizard & Portable Team Presets (`2.4.0`).** Configure Basic or full Advanced TAIE teams directly in the terminal (`goshcoder setup`, `/setup`, `/settings`) with asynchronous cancellable provider discovery, searchable model & reasoning pickers, capability-driven presets (Single-agent, Economical, TAIE, Balanced, Maximum Assurance, Custom), atomic backups/rollbacks, and secret-free JSON bundle import/export.
- **Use the subscriptions you already pay for — alongside API keys.** Drive official vendor CLIs directly without handing GoshCoder your subscription credentials, or mix in API keys and gateways (OpenRouter, OmniRoute, Tailscale Aperture). GoshCoder tracks metered spend separately from subscriptions and never silently falls back from a subscription to a paid API.
- **Intelligent Subscription & Provider Failover (`2.4.0`).** Respects provider limits rather than bypassing them: distinguishes confirmed subscription exhaustion, temporary HTTP `429` rate limits (`Retry-After` backoff), outages, expired auth, and budget caps; switches to an eligible temporary replacement team across all 5 roles (`executor`, `advisor`, `arbitrator`, `summarizer`, `jev`) while enforcing self-review bans, provider-family diversity, and billing boundaries; and safely restores your original profile at the next checkpoint with anti-flapping protection.
- **Deterministic Automated Git Checkpointing & Publication (`2.4.0`).** Supports Manual, Automatic Local Checkpoints, and Automatic Verified Publication modes. Tracks per-file agent provenance (`f:<sha256>` + Git blob hashes) to preserve pre-existing dirty human worktrees, blocks secrets before commit/push, requires explicit per-repository/remote/branch authorization plus verification and bound advisor approvals before publishing, never force-pushes, and pauses safely on remote divergence.
- **Persistent Mission Scope & Roadmap Authorization (`2.4.0`).** Authorize an entire multi-phase engineering roadmap (`goshcoder scope authorize --roadmap ROADMAP.md`, `/scope`) with pinned document SHA-256 digests so Ralph progresses automatically across approved phases without repeated prompts, while detecting unauthorized roadmap drift and escalating genuine scope expansions with explicit `--request-id` decision persistence.
- **A real team of models, not one model grading its own homework.** Assign different providers to distinct roles: an **Executor** writes code, an independent **Advisor** (`/advisor`) reviews plans and finished work, a dormant read-only **Arbitrator** steps in only on genuine deadlocks, a fresh-session **Auditor** runs two-stage reviews without inheriting prior bias, and a cheap tool-less **Summarizer** prepares context handovers.
- **Native Rust speed that stays responsive.** Network calls, provider discovery, advisor reviews, summarization, and usage refreshes run off the UI thread so scrolling, inspecting details (`F2`/`F3`/`F4`), and cancelling (`Esc`) remain instant even during multi-hour runs.

### At a glance

| Capability | Typical single-vendor CLI | Generic multi-model CLI | GoshCoder 2.4.0 |
| --- | --- | --- | --- |
| **Setup & portability** | Manual config edits | Flat JSON files | **10-stage TUI wizard, capability presets, secret-free export/import, atomic backups** |
| **Models & billing** | Locked to one vendor | Metered API keys only | **43 API providers + 11 coding CLIs** via existing official sign-ins |
| **Review & audits** | Same model self-reviews | Manual model switching | **Advisor + read-only Arbitrator + fresh two-stage Audits** |
| **Continuity & failover** | Stops on quota limits | Hard crash or silent paid fallback | **Limit-respecting 5-role failover, billing isolation & anti-flapping restore** |
| **Git & roadmap scope** | Unchecked commits / prompt drift | Manual git & phase re-approvals | **Provenance-safe Git checkpoints, gated publish & pinned Roadmap authorization** |
| **Long-running work** | Drifts or stalls on restart | Manual recovery | **Ralph loops, 4h background tracking, Mission Scope & non-destructive resume** |

---

## Install

Installers verify SHA-256 checksums against the latest published GitHub release:

**Linux & macOS**
```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.sh | sh
```

**Windows (PowerShell)**
```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1 | iex
```

<details>
<summary>Build the latest commit directly from <code>main</code> (requires <a href="https://rustup.rs">rustup</a>)</summary>

```sh
# Linux / macOS
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.sh | sh -s -- --from-source
```

```powershell
# Windows (PowerShell)
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1))) -FromSource
```

Source installs preserve `~/.goshcoder/agent/` and workspace sessions. Upgrading from `2.3.x` migrates `auto.json` (`v1 -> v2`) automatically with atomic backups without resetting active Ralph missions, audit records, advisor approvals, budgets, or usage history. Pre-built CI archives for every commit on `main` are also available under [GitHub Actions](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml).

</details>

---

## Quick start

Run the guided setup wizard or launch straight into a workspace:

```sh
goshcoder setup                        # interactive 10-stage configuration wizard (Basic/Advanced)
goshcoder setup --advanced             # full TAIE, audit, Git, failover, scope & budget settings
goshcoder setup --project              # configure project-scoped settings (<repo>/.goshcoder/auto.json)
goshcoder setup --edit                 # jump straight to editing engineering team profiles
goshcoder providers                    # inspect installed coding CLIs and API credential status
goshcoder                              # open the fullscreen terminal UI
goshcoder -continue                    # resume your last session (restores active Auto Mode & Scope)
goshcoder run -tools "fix the tests"   # one-shot run for scripts and CI
```

### Key CLI subcommands (`2.4.0`)

```sh
goshcoder config validate [--json]                     # validate merged global + project configuration
goshcoder config export [--scope global] team.json     # export secret-free portable bundle
goshcoder config import team.json [--dry-run] [--yes]  # validate, preview diff, and import safely
goshcoder config backups | rollback <backup> [--yes]   # inspect or restore atomic configuration backups

goshcoder git status | checkpoint [msg] | publish      # deterministic Git checkpointing & gated publish
goshcoder git authorize --remote origin --branch dev   # explicit per-repo remote publication grant
goshcoder git revoke                                   # revoke remote publication authorization

goshcoder failover status                              # inspect active failover state & availability
goshcoder failover test [role] [class]                 # non-mutating failover simulation preview
goshcoder failover approve | restore                   # approve pending switch or restore original team

goshcoder scope authorize --roadmap ROADMAP.md         # pin roadmap digests & authorize progression
goshcoder scope status [--json]                        # inspect authorized phases, drift & decisions
goshcoder scope decide <action> --request-id <id>      # persist explicit decision on scope expansion
goshcoder scope policy <policy>                        # update workspace scope autonomy policy
```

### Essential in-session commands & keys

| Input | What it does |
| --- | --- |
| `/` | Open the command palette |
| `/setup` or `/settings` | Open the 10-stage interactive configuration wizard inside the TUI |
| `/config` | Validate, export, import, inspect backups, roll back, or abort pending config |
| `/git` | Check Git automation status, create local checkpoints, publish, or authorize/revoke |
| `/failover` | Inspect failover status, preview simulations, approve pending teams, or restore |
| `/scope` | Authorize a roadmap, check drift/status, update policy, or resolve scope clarifications |
| `Ctrl+L` or `/model` | Switch executor model or coding CLI |
| `/login` | Add an API key or gateway |
| `/advisor` | Configure Advisor and dormant Independent Arbitrator |
| `/auto` | Manage Intelligent Auto Mode (profiles, Jev, audits, budgets, resume) |
| `/ralph` | Start or manage an autonomous multi-iteration mission |
| `/planner` | Draft and annotate a plan in your browser before editing code |
| `/btw` | Ask a side question without cluttering the main thread |
| `F2` / `F3` / `F4` | Expand sidebar details / focus & scroll team panel / narrow-screen Team overlay |
| `Esc` | Cancel the current turn, discovery probe, backoff, review, or decision call immediately |

---

## In action

**Interactive 10-Stage Configuration Wizard (`goshcoder setup --advanced`)** — capability-driven presets, live async provider discovery, searchable model & reasoning pickers, Git automation, failover, and mission scope governance without hand-editing JSON:

![GoshCoder 2.4.0 Configuration Wizard — Stage 1 Welcome & Engineering Presets](docs/screenshots/wizard-stage1-welcome.png)

![GoshCoder 2.4.0 Configuration Wizard — Stage 3 Engineering Team across 6 TAIE Profiles](docs/screenshots/wizard-stage3-team.png)

![GoshCoder 2.4.0 Configuration Wizard — Searchable Model & Reasoning Picker](docs/screenshots/wizard-model-picker.png)

![GoshCoder 2.4.0 Configuration Wizard — Stage 7 Subscription & Provider Failover](docs/screenshots/wizard-stage7-failover.png)

**Driving an external coding agent** — inline diffs, clarifying questions, and permission prompts directly in the terminal:

![Driving Claude Code inside GoshCoder with inline diffs and permission prompts](docs/screenshots/agents.png)

---

## Documentation

- **[User Guide](docs/guide.md)** — Configuration Wizard walkthrough, Engineering Presets, Portable Configs, Git Automation, Subscription Failover, Mission Scope & Roadmap Authorization, Coding Agents, and Sidebar usage.
- **[Auto Mode Guide](docs/auto-mode-guide.md)** — Step-by-step TAIE & Jev setup, Git/Failover/Mission Scope lifecycle integration, migration from `2.3.x`, recovery procedures, troubleshooting, and native Windows verification.
- **[Reference](docs/reference.md)** — Complete CLI flags, slash commands, `auto.json` v2 schema, lifecycle invariants, Git/failover/scope contracts, MCP servers, and security boundaries.
- **[Illustrated Handbook](docs/handbook/index.html)** — Searchable self-contained browser manual with screenshots and architecture notes.
- **[Changelog](CHANGELOG.md)** — Release history (`2.4.0`, `2.3.6` and earlier).
- **[CONTINUE.md](CONTINUE.md)** — Maintainer and contributor handoff notes.

---

## Credits & License

Built on [pi](https://github.com/earendil-works/pi) by Mario Zechner and the pi extensions credited in [NOTICE](NOTICE) (not affiliated with or endorsed by them). Licensed under the [MIT License](LICENSE).
