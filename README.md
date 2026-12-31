# GoshCoder

GoshCoder coordinates a coding team in your terminal. The Engineering Lead plans the work, the Coder proposes changes, and the Advisor reviews them. A deterministic controller decides when the work can advance.

| Choose a version | Where to start |
| --- | --- |
| **GoshCoder 3.0.2** · Released Rust application for Linux, macOS and Windows | [Install](#installation) · [Quick start](#quick-start) · [User guide](docs/guide.md) |
| **GoshCoder Foundation** · Development build tested on macOS and Debian ARM64 | [Build and try it](foundation/README.md#build-and-try-it) · [Team setup](foundation/README.md#team-setup) · [Terminal tour](foundation/README.md#follow-a-mission) · [Security limits](foundation/SECURITY-REVIEW.md) |

## GoshCoder Foundation

The native Foundation build runs a mission in an isolated local Git repository. Review the plan and request budget before authorizing work. The controller runs verification, checks the Advisor's decision against the same source, and records a checkpoint before moving local `main`.

![Foundation terminal overview waiting for operator authorization to change example.fn, with one of six requests used](docs/screenshots/foundation-overview.png)

This offline example used scripted roles. [Follow the mission](foundation/README.md#follow-a-mission) through a failed compiler check, a correction and a local merge. See the [feature comparison](foundation/FEATURE-PARITY.md) for the capabilities still under development.

## Overview

The remaining sections cover the **released Rust application**. Its installers provide GoshCoder 3.0.2.

There are two ways to reach a model.

1. Configure an application programming interface (API) key, gateway or cloud credentials for a provider in the catalog.
2. Select an installed coding agent and use its existing sign-in. GoshCoder drives Claude Code, Codex, Muse Code, GitHub Copilot CLI, Grok Build, Kimi Code CLI, Mistral Vibe, OpenCode, Devin, Kiro, and Antigravity as child processes.

The second option keeps subscription credentials inside each vendor's own command line interface (CLI). GoshCoder does not sign in to those subscriptions itself. The only built-in subscription-style sign-in is `goshcoder auth login openrouter`, which uses OpenRouter's flow to create an ordinary metered OpenRouter API key.

Interactive use is the default: a session with tools, an optional model advisor, Ralph iteration loops, and a planner. Unattended work is a *mission*: one authorized objective that the engine runs through assignments, verification, independent review, dispute resolution, Git checkpoints, session rotation, and recovery, asking the human only for genuine authorization decisions. Nothing runs unattended until you configure a team and start a mission.

The current version is 3.0.2; 3.0.1 was the first published 3.x release, and 2.4.3 remains available as the rollback to 2.x. See the [known limitations](docs/limitations/index.md) for behavior that is partial, unverified, or unsupported, and the [evidence index](docs/evidence/index.md) for the scope of recorded verification.

## Supported platforms

The continuous integration (CI) workflow builds and tests on GitHub-hosted Ubuntu, macOS, and Windows runners. Release automation produces these archives:

| Operating system | Architectures |
| --- | --- |
| Linux | x86-64, ARM64 |
| macOS | x86-64, Apple silicon |
| Windows | x86-64 |

Windows on ARM uses the x86-64 binary through Windows emulation; there is no native Windows ARM64 archive. Other operating systems, distributions, and architectures are not covered by the published build matrix. Installation and runtime behavior outside that matrix is implemented but unverified.

## Installation

### Prebuilt installers

The installers download the requested release archive and its `checksums.txt`, verify SHA-256, and refuse to install an archive that does not match.

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.ps1 | iex
```

To install the current `main` branch instead of a release, use the source option:

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.sh | sh -s -- --from-source
```

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.ps1))) -FromSource
```

`install.sh` accepts `--dir`, `--version`, `--from-source`, and `--no-modify-path`. When piping through `sh`, pass them after `sh -s --`. `install.ps1` provides `-InstallDir`, `-Version`, `-FromSource`, and `-NoModifyPath`; download the script before passing parameters because `irm | iex` cannot carry them. The [reference](docs/reference.md#install) documents installer fallback behavior and environment variables.

### Build from a checkout

Building requires Git and Rust 1.100 or later. The repository pins Rust 1.100.1 in `rust-toolchain.toml`, so rustup selects the same compiler used by CI.

```sh
git clone https://github.com/goshitsarch-eng/GoshCoder.git
cd GoshCoder
make build
make install
```

`make build` writes `bin/goshcoder`. `make install` copies it to `$CARGO_INSTALL_ROOT/bin`, or `~/.cargo/bin` when that variable is unset. Run `make help` for all targets, including release archives and the full validation gate.

The Makefile targets expect a POSIX shell. In native Windows PowerShell, build with Cargo directly and copy the resulting binary to a directory on your PATH:

```powershell
cargo build --release --locked --bin goshcoder
Copy-Item target\release\goshcoder.exe $env:USERPROFILE\.cargo\bin\goshcoder.exe
```

### Verify the installation

```sh
goshcoder version
goshcoder providers
```

`providers` reports installed coding agents, configured API credentials, and the setup command for each provider that is not configured. It does not require a provider to be configured before the terminal interface opens.

## Quick start

Launch directly and use `/login` when the interface opens, or run the team wizard first if you intend to run missions:

```sh
goshcoder
goshcoder setup
```

The wizard's nine steps configure the Coder, the Advisor, the Engineering Lead, mission authorization, budgets, Git permissions, review and audits, fallbacks, and then review and save `team.json`. The Advisor and the Lead must be different models from the Coder. In a running session, `/setup` or `/settings` opens the wizard again.

To use an already installed coding agent interactively, select one of its models:

```sh
goshcoder -m codex-cli/default
goshcoder -m claude-code/default
goshcoder -m muse-code/default
```

For a one-shot command, pass `-tools` explicitly because `run` does not enable built-in tools by default:

```sh
goshcoder run -tools "fix the failing tests"
```

To put the team to work unattended, start a mission in the workspace and open GoshCoder there, or drive it headlessly:

```sh
goshcoder mission start --objective "Implement the parser phase of ROADMAP.md" --roadmap ROADMAP.md --git local-checkpoints --budget 25
goshcoder mission run --max-turns 200
goshcoder mission status
```

Other common commands are:

```sh
goshcoder providers                 # installed agents and credential status
goshcoder models [provider]          # models for configured providers
goshcoder chat -continue             # resume this workspace's latest session
goshcoder chat -resume               # choose a session to resume
goshcoder mission team               # the configured Coder, Advisor and Engineering Lead
goshcoder mission migrate            # preview the migration from 2.3.x/2.4.x configuration and state
goshcoder git status                 # Git automation mode, authorization and checkpoints
```

### In-session controls

| Input | Action |
| --- | --- |
| `/` | Open the command palette |
| `/model` or `Ctrl+L` | Change the model or coding agent |
| `/login` | Add an API key or gateway |
| `/mission` | Start, inspect, pause, resume, or decide for the mission |
| `/setup` | Open the team wizard |
| `/git` | Git automation status, checkpoint, publish, authorize, revoke |
| `/advisor` | Configure the interactive model advisor |
| `/ralph` | Start or manage an iterative Ralph loop |
| `/planner` | Draft and annotate a plan before editing |
| `/btw` | Ask a side question outside the main thread |
| `F2`, `F3`, `F4` | Expand details, focus the team panel, or open the narrow-screen team overlay |
| `Esc` | Cancel the current turn, probe, backoff, or review |

The [user guide](docs/guide.md) explains these workflows. The [mission guide](docs/mission-guide.md) covers the three roles, the lifecycle, configuration, operation, recovery, and migration.

## Configuration and data

Global configuration and state are stored in `~/.goshcoder/agent/`. This includes `auth.json`, `team.json` (the three roles, authorization defaults, budgets, Git permissions, review and verification settings), `advisor.json` for the interactive advisor, mission records under `missions/`, and saved sessions. On Unix, `auth.json` is written with owner-only `0600` permissions. On Windows, the file is stored under your user profile and inherits its access controls; GoshCoder does not apply a separate access control list. The file is not encrypted at rest on either platform.

A project can provide `.goshcoder/team.json` (roles and preferences only; never budgets, Git permissions, or billing authorization), `.goshcoder/advisor.json`, prompts, skills, and `.mcp.json`. Project resources load only after you trust the repository with `goshcoder trust` or `/trust`. Built-in tools act inside the workspace, but external coding agents have their own permission and sandbox behavior.

A mission's record is `missions/<workspace key>/mission.json` with an append-only `events.jsonl` journal. Its identity is permanent and never tied to a provider session. `goshcoder mission migrate` previews, and with `--apply` performs, a non-destructive migration from 2.3.x and 2.4.x `auto.json`, `advisor.json`, and workspace state; the 2.x files are left in place.

## Documentation

| Document | Contents |
| --- | --- |
| [User guide](docs/guide.md) | Installation, first-run setup, coding agents, the interactive advisor, Ralph loops, Git automation, and troubleshooting |
| [Mission guide](docs/mission-guide.md) | The three roles, the lifecycle, configuration, operation, recovery, and migration from 2.x |
| [Architecture](docs/architecture/goshcoder-3-design.md) | The 3.0 design: assessment of 2.4.x, the deterministic engine, the mission record, and what was removed |
| [Reference](docs/reference.md) | CLI flags, slash commands, configuration schema, data files, architecture, security boundaries, and known gaps |
| [Illustrated handbook](docs/handbook/index.html) | Offline browser manual with local screenshots and architecture notes; no server or build step to read |
| [Testing and verification](docs/testing/index.md) | Test suites, exact commands, and the limits of each verification method |
| [Known limitations](docs/limitations/index.md) | Functional, platform, data-safety, and verification limitations |
| [Security policy](SECURITY.md) | Security boundaries, supported versions, and private vulnerability reporting |
| [Contributing](CONTRIBUTING.md) | Development setup, test requirements, documentation rules, and review expectations |
| [Changelog](CHANGELOG.md) | Release history, including release-time verification records |
| [Evidence index](docs/evidence/index.md) | Evidence states and links to machine-readable verification records |
| [CONTINUE.md](CONTINUE.md) | Maintainer handoff history, not an end-user manual |

## Known limitations

- Subscription-backed use requires the corresponding vendor CLI to be installed and signed in. GoshCoder cannot verify every third-party CLI version or every vendor's terms for external automation.
- Provider and model availability depends on your account, region, gateway, and the installed agent version. A catalog entry does not prove that a model is available to you.
- The [mission guide](docs/mission-guide.md) shows the nine-step wizard from the 3.0.0 release candidate. Older handbook images show 2.x. The Foundation screenshots show a separate development build.
- The quality of reviews and decisions depends on the configured models. The engine makes the process deterministic and bounded; it does not make a model's judgment correct.
- The documentation evidence records distinguish repository tests and release acceptance from production behavior. Passing tests do not establish security, reliability, accessibility, or production readiness.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before changing code or documentation. Use `make check` for the local formatting, lint, test, and advisory gate when the required tools are installed. Documentation changes should follow the GoshDocs standard configured in `.goshdocs.yaml` and run `goshdocs check`.

## License

GoshCoder is licensed under the [MIT License](LICENSE). The released Rust application is a reimplementation derived from [pi](https://github.com/earendil-works/pi), and it is not affiliated with or endorsed by the pi project or the other projects credited in [NOTICE](NOTICE). Report GoshCoder defects in this repository rather than upstream.
