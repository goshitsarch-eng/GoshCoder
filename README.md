# GoshCoder

GoshCoder is a terminal coding agent written in Rust. It combines direct access to model provider application programming interfaces (APIs) with the coding agents you already have installed, and adds optional review, audit, failover, and Git automation around them. It runs as a single binary on Linux, macOS, and Windows.

![GoshCoder 2.4.0 terminal interface showing the engineering team and provider usage sidebar](docs/screenshots/tui-240-sidebar.png)

The screenshot shows the 2.4.0 interface. Later maintenance releases may differ.

## Overview

GoshCoder supports two ways of reaching a model:

1. Configure an API key, gateway, or ambient cloud credentials for one of 42 model API and gateway providers. The catalog also includes TypeSafe for Auto Mode decisions and 11 external coding-agent providers.
2. Select an installed coding agent and use its existing sign-in. GoshCoder drives Claude Code, Codex, Muse Code, GitHub Copilot CLI, Grok Build, Kimi Code CLI, Mistral Vibe, OpenCode, Devin, Kiro, and Antigravity as child processes.

The second option keeps subscription credentials inside each vendor's own command line interface (CLI). GoshCoder does not sign in to those subscriptions itself. The only built-in subscription-style sign-in is `goshcoder auth login openrouter`, which uses OpenRouter's flow to create an ordinary metered OpenRouter API key.

Optional features include an independent Advisor, a read-only Arbitrator for unresolved disagreements, two-stage audits, Ralph iteration loops, and Auto Mode. Auto Mode uses TypeSafe Jev for structured recommendations while Rust policy code enforces lifecycle, permission, budget, and billing constraints. The default operating mode is Manual, so these features do not act unless you enable them.

Version 2.4.1 is the current release. See the [known limitations](docs/limitations/index.md) for behavior that is partial, unverified, or unsupported, and the [evidence index](docs/evidence/index.md) for the scope of recorded verification.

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

Run the setup wizard for a guided configuration, or launch directly and use `/login` when the interface opens:

```sh
goshcoder setup
goshcoder
```

The wizard edits the same `auto.json` configuration used by the CLI and runtime. It has Basic and Advanced modes, can configure global or trusted project scope, and creates a backup before saving. In a running session, `/setup` or `/settings` opens it again.

To use an already installed coding agent instead of an API key, select one of its models:

```sh
goshcoder -m codex-cli/default
goshcoder -m claude-code/default
goshcoder -m muse-code/default
```

For a one-shot command, pass `-tools` explicitly because `run` does not enable built-in tools by default:

```sh
goshcoder run -tools "fix the failing tests"
```

Other common commands are:

```sh
goshcoder providers                 # installed agents and credential status
goshcoder models [provider]          # models for configured providers
goshcoder chat -continue             # resume this workspace's latest session
goshcoder chat -resume               # choose a session to resume
goshcoder auto test                  # check Auto Mode decision and summarizer connectivity
goshcoder auto jobs status           # inspect, reconcile, or recover background verification jobs
goshcoder config validate --json     # validate merged global and project configuration
```

### In-session controls

| Input | Action |
| --- | --- |
| `/` | Open the command palette |
| `/model` or `Ctrl+L` | Change the executor model or coding agent |
| `/login` | Add an API key or gateway |
| `/advisor` | Configure the Advisor and Independent Arbitrator |
| `/auto` | Configure and inspect Auto Mode |
| `/ralph` | Start or manage an iterative Ralph mission |
| `/planner` | Draft and annotate a plan before editing |
| `/btw` | Ask a side question outside the main thread |
| `F2`, `F3`, `F4` | Expand details, focus the team panel, or open the narrow-screen team overlay |
| `Esc` | Cancel the current turn, probe, backoff, review, or decision request |

The [user guide](docs/guide.md) explains these workflows. The [Auto Mode guide](docs/auto-mode-guide.md) covers safe evaluation and unattended operation.

## Configuration and data

Global configuration and state are stored in `~/.goshcoder/agent/`. This includes `auth.json`, `auto.json`, Advisor settings, Auto Mode workspace state, and saved sessions. On Unix, `auth.json` is written with owner-only `0600` permissions. On Windows, the file is stored under your user profile and inherits its access controls; GoshCoder does not apply a separate access control list. The file is not encrypted at rest on either platform.

A project can provide `.goshcoder/auto.json`, `.goshcoder/advisor.json`, prompts, skills, and `.mcp.json`. Project resources load only after you trust the repository with `goshcoder trust` or `/trust`. Built-in tools act inside the workspace, but external coding agents have their own permission and sandbox behavior.

GoshCoder 2.4.x uses `auto.json` schema version 2. Existing version 1 configuration is migrated non-destructively with a backup. Use `goshcoder config export` to create a secret-free portable bundle and `goshcoder config import` to validate and preview one before applying it.

## Documentation

| Document | Contents |
| --- | --- |
| [User guide](docs/guide.md) | Installation, first-run setup, coding agents, Advisor, Auto Mode, Git automation, failover, mission scope, and troubleshooting |
| [Auto Mode guide](docs/auto-mode-guide.md) | Safe evaluation, configuration, operation, recovery, and historical migration notes |
| [Reference](docs/reference.md) | CLI flags, slash commands, configuration schema, lifecycle contracts, architecture, security boundaries, and known gaps |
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
- Screenshots in the handbook and this repository are release artifacts. They have not been recaptured for 2.4.1, so they document the 2.4.0 interface rather than a freshly verified 2.4.1 session.
- Auto Mode classification quality depends on the configured decision provider and rubric. Deterministic tests cover policy enforcement, not live model accuracy. Evaluate your own rubric before unattended use.
- The documentation evidence records distinguish repository tests and historical release acceptance from production behavior. Passing tests do not establish security, reliability, accessibility, or production readiness.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before changing code or documentation. Use `make check` for the local formatting, lint, test, and advisory gate when the required tools are installed. Documentation changes should follow the GoshDocs standard configured in `.goshdocs.yaml` and run `goshdocs check`.

## License

GoshCoder is licensed under the [MIT License](LICENSE). It is a Rust reimplementation derived from [pi](https://github.com/earendil-works/pi), and it is not affiliated with or endorsed by the pi project or the other projects credited in [NOTICE](NOTICE). Report GoshCoder defects in this repository rather than upstream.