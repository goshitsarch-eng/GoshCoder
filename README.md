<div align="center">

# GoshCoder

**A fast terminal coding agent written in Rust.**
Use your API keys or drive the coding agents you already pay for, all in one terminal UI.

[![CI](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml/badge.svg)](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml)

![GoshCoder reading a project's README and answering a question about it](docs/screenshots/chat.png)

</div>

GoshCoder is a single-binary terminal coding agent for Linux, macOS, and Windows. It speaks the same session and credential formats as [pi](https://github.com/earendil-works/pi), works with 43 API providers and gateways (including TypeSafe Jev), and can run eleven installed coding agents (Claude Code, Codex, Muse Code, Copilot CLI, Grok Build, Kimi Code CLI, Mistral Vibe, OpenCode, Devin, Kiro, and Antigravity) using the sign-ins you already have.

## What it does

- **Use any model or coding agent you have.** Plug in an API key, point it at OmniRoute or Tailscale Aperture, or run a vendor's CLI directly without handing GoshCoder your subscription credentials.
- **Edit code and run tools safely.** Reads, searches, edits, creates files, runs shell commands inside your project folder, and connects your MCP servers (`goshcoder mcp add`).
- **Second opinion and deadlock arbitration.** Pair your primary model with an **Advisor** (`/advisor`) to review plans, risky steps, and finished work, plus an optional read-only **Independent Arbitrator** that only steps in when the two models genuinely deadlock.
- **Intelligent Auto Mode (optional, off by default).** Powered by TypeSafe's structured **Jev** decision engine (`/auto`), Auto Mode classifies tasks against your rubric, switches configured engineering profiles (executors, advisors, arbitrators, and coding-agent bridges), starts Ralph loops when appropriate, rotates context via an independent inexpensive summarizer, and runs periodic fresh-session independent audits and hardening while Rust deterministically enforces every policy, permission, and budget gate.
- **Built for long unattended runs.** Run multi-iteration **Ralph** loops (`/ralph`) that wait on background tests, keep evidence fresh, and survive compaction and restarts (`-continue`, `-resume`).
- **Honest usage and context sidebar.** Keeps active context occupancy, cumulative session tokens, official subscription allowances, rate limits, and API spend separate, and shows `unavailable` whenever an agent doesn't expose quota data.
- **Plan before touching code.** `/planner` drafts a plan you can review and annotate in your browser before edits begin, and `/btw` answers quick side questions without cluttering your thread.
- **Stays snappy on huge sessions.** Incremental transcript rendering keeps keypresses and streaming fast even in multi-megabyte sessions, and idle external agents shut down automatically after ten minutes.

## Install

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1 | iex
```

Both installers check SHA-256 checksums before installing. To build from source instead, install [rustup](https://rustup.rs), clone the repo, and run `make install`.

## Quick start

Run `goshcoder` in any project folder:

```sh
goshcoder                              # open the terminal UI (picks a provider on first run)
goshcoder providers                    # see which APIs and coding agents are ready
goshcoder -m claude-code/default       # start directly with an installed coding agent
goshcoder auto status                  # inspect Intelligent Auto Mode (Manual by default)
goshcoder run -tools "fix the tests"   # one-shot run for scripts
```

Handy commands and shortcuts inside chat:

| Input | Action |
| --- | --- |
| `/` | Open the command palette |
| `Ctrl+L` or `/model` | Switch model or coding agent |
| `/login` | Add an API key |
| `/auto` | Configure Intelligent Auto Mode (Jev, profiles, rubrics, summarizer, audits) |
| `/advisor` | Configure the Advisor and optional Independent Arbitrator |
| `/ralph` | Start or manage an autonomous multi-iteration loop |
| `/planner` | Draft and review a plan in the browser |
| `/resume` or `-continue` | Pick up an earlier session |
| `/compact` | Compact conversation context |
| `Esc` | Stop the current reply, classification, summarization, consultation, or arbitration |

## In action

**Three-role session and usage sidebar.** Muse Code running in a Ralph loop, Claude Code Opus advising under Strict policy, Codex on standby as arbitrator, with context, session tokens, and subscription allowance kept separate:

![GoshCoder 2.2.0 sidebar with Muse Code primary, Claude Code advisor, Codex arbitrator, and live allowance reporting](docs/handbook/screenshots/usage-sidebar.png)

**Independent Arbitrator settings.** Off by default, read-only, separate from advisor fallback, and dormant until a real technical deadlock happens:

![Advisor settings panel scrolled to the Independent Arbitrator section](docs/handbook/screenshots/arbitrator-settings.png)

**Driving an external coding agent.** Inline diffs, questions, and permission prompts right in the terminal:

![A session where an external coding agent asked a question and now asks permission before editing a file](docs/screenshots/agents.png)

## Documentation

The README stays short on purpose. Deeper docs live here:

- **[User Guide](docs/guide.md):** Using the 11 coding agents, Auto Mode architecture/lifecycle overview and 8 worked examples, Advisor & Independent Arbitrator workflow, overnight Ralph config, and the usage/allowance matrix.
- **[Practical Auto Mode User Guide](docs/auto-mode-guide.md):** Step-by-step setup (Jev, cheap summarizer, profiles, validated PowerShell script, rubrics, budgets), mandatory audit-result contracts & deterministic hardening, opt-in substitute advisor recovery, `2.3.1` session recovery, Tiered AI Engineering methodology, troubleshooting, 15-item live-provider acceptance checklist, and GoshDOS orchestration readiness.
- **[Reference](docs/reference.md):** Every CLI flag, `/auto` command, `auto.json` setting, Jev API detail, provider, policy rule, MCP option, and security boundary.
- **[Illustrated Handbook](docs/handbook/index.html):** Full searchable manual with screenshots and architecture notes (open in a browser).
- **[Changelog](CHANGELOG.md):** Release notes for 2.3.2 and earlier versions.
- **[CONTINUE.md](CONTINUE.md):** Maintainer and contributor notes.

## Credits & License

Built on [pi](https://github.com/earendil-works/pi) by Mario Zechner and the pi extensions credited in [NOTICE](NOTICE) (not affiliated with or endorsed by them). Licensed under the [MIT License](LICENSE).
