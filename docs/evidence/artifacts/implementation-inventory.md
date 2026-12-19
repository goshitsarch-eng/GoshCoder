# Implementation verification inventory

Date: 2026-12-19

Base revision: `74a6cf2` (`test: widen CI contention timeouts in round21 and round23 regressions`)

Method: direct inspection of the Rust source, build configuration, installer scripts, CI workflows, and test files. No provider account, external coding-agent subscription, or live model endpoint was used for this inventory.

## Version and toolchain

- `Cargo.toml` declares package version `2.4.1`, edition 2024, and `rust-version = "1.100"`.
- `rust-toolchain.toml` pins channel `1.100.1` with the `clippy` and `rustfmt` components.
- `Makefile` builds `goshcoder` into `bin/`, installs into `$CARGO_INSTALL_ROOT/bin` or `~/.cargo/bin`, and stamps an untagged build as `2.4.1-dev+<sha>`.

## Provider and agent surface

`src/catalog.rs` defines `PROVIDER_DEFINITIONS`. Inspection of that table found 54 definitions: 42 model API/gateway providers, the TypeSafe decision provider, and 11 definitions with `AuthKind::Agent`. The agent IDs are:

| Agent provider | Implementation |
| --- | --- |
| `claude-code` | `src/agents_claude.rs` |
| `codex-cli` | `src/agents_codex.rs` |
| `muse-code` | `src/agents_muse.rs` |
| `antigravity` | `src/agents_acp.rs`, profile `ANTIGRAVITY` |
| `copilot-cli` | `src/agents_acp.rs`, profile `COPILOT` |
| `kiro-cli` | `src/agents_acp.rs`, profile `KIRO` |
| `kimi-cli` | `src/agents_acp.rs`, profile `KIMI` |
| `mistral-vibe` | `src/agents_acp.rs`, profile `VIBE` |
| `opencode-cli` | `src/agents_acp.rs`, profile `OPENCODE` |
| `grok-build` | `src/agents_acp.rs`, profile `GROK` |
| `devin-cli` | `src/agents_acp.rs`, profile `DEVIN` |

The provider count includes gateways and the TypeSafe decision provider. It is a catalog count, not evidence that every provider is configured or usable in a particular account.

## CLI and configuration surface

`src/main.rs` contains the top-level usage text and dispatches these commands: `run`, `chat`, `providers`, `models`, `auth`, `omni`, `aperture`, `ralph`, `auto`, `setup`, `config`, `git`, `failover`, `scope`, `sessions`, `prompts`, `trust`, `mcp`, and `version`. Detailed help for `setup`, `config`, `git`, `failover`, and `scope` is in `subcommand_help` in `src/main.rs`.

`src/auto_config.rs` declares `SCHEMA_VERSION: u32 = 2`, the root `AutoSettings` structure, `DecisionSettings`, `SummarizerSettings`, `EngineeringProfile`, and budget/rotation/audit/escalation settings. The runtime rejects versions greater than the supported schema and falls back to safe Manual defaults.

`src/auto_lifecycle.rs` contains the workspace state size model used in the 2.4.1 documentation: a 64 KiB preferred target, a 4 MiB mandatory limit, sidecar externalization, and recovery behavior. The reference deliberately retains the ordinary bounds of 200 history entries, 200 archived-session index entries, and 100 audit findings.

The CLI also exposes `-continue`, `-resume`, `-session`, `-no-session`, `-model`, `-tools`, `-auto`, `-agent-permissions`, `-planner`, and the other session flags in `SESSION_FLAGS`. `goshcoder run` has tools disabled unless `-tools` is supplied.

## Installation and platforms

- `.github/workflows/ci.yml` tests on `ubuntu-latest`, `macos-latest`, and `windows-latest`, then builds release archives for Linux x86-64, Linux ARM64, Windows x86-64, macOS x86-64, and macOS ARM64.
- `install.sh` supports Linux and macOS, downloads the platform archive and `checksums.txt`, verifies SHA-256, and provides `--dir`, `--version`, `--from-source`, and `--no-modify-path`.
- `install.ps1` supports Windows x86-64, uses the x86-64 archive on ARM64 through emulation, verifies SHA-256, and provides `-InstallDir`, `-Version`, `-FromSource`, and `-NoModifyPath`.
- Both installers can build from source when an archive is unavailable; checksum failure or a missing checksum file stops installation.

## Test surface

The repository contains unit tests in `src/`, terminal/state-machine tests in `src/v240_tests.rs`, and integration suites under `tests/`. The latter include `auto_mode.rs`, `auto_mode_audit_matrix.rs`, `auto_mode_hardening.rs`, `auto_mode_v233.rs`, `driven_agents.rs`, `lifecycle_reliability_v235.rs`, `live_reassignment_audit_v234.rs`, `mcp_servers.rs`, `provider_usage_v234.rs`, `runtime_integration_v236.rs`, `v240_integration.rs`, and `aperture_core.rs`. Stand-in agents under `tests/agents/programs/` exercise protocols without live vendor accounts.

All compiled-binary integration suites except `aperture_core.rs` are Unix-only. Windows CI therefore runs unit tests and cross-platform code, while Unix runners exercise the process-level suites. `driven_agents.rs` and `mcp_servers.rs` also require `python3`. CI parse-checks `install.ps1` but does not run it end-to-end; the Linux release round trip exercises `install.sh`.

## Limitations

Source inspection establishes that the documented surfaces and rules exist. It does not establish that every command succeeds with every provider, that third-party CLIs remain compatible, or that the application is secure, accessible, reliable, or suitable for production. Runtime test evidence is recorded separately.