# GoshCoder testing and verification

## Scope

This guide explains how to reproduce the checks that exercise GoshCoder's implementation and documentation. It distinguishes fast local checks, compiled-binary integration tests, platform-specific release checks, and live-provider acceptance. A passing suite supports only the behavior that suite exercises.

The current CI definition is [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml). The release workflow is [`.github/workflows/release.yml`](../../.github/workflows/release.yml). The [evidence index](../evidence/index.md) records observed documentation-time verification, while [CHANGELOG.md](../../CHANGELOG.md) preserves release-time results.

## Prerequisites

Rust 1.100.1 is pinned in `rust-toolchain.toml`, and `Cargo.toml` requires Rust 1.100 or later. Use `rustup` so the pinned compiler and components are selected automatically. Git is required for version stamping and tests that create repositories, and `python3` for the stand-in coding agents.

Some checks need additional tools:

- `cargo-audit` for the advisory database check.
- `cargo-zigbuild`, Zig, `zip`, and `python3` for Linux cross-platform release archives.
- macOS with the Apple SDK for native macOS release archives.
- `shellcheck` for `install.sh` and PowerShell for `install.ps1` validation in CI.

## Unit and integration tests

Run the complete ordinary suite from the repository root:

```sh
make test
```

This runs `cargo test --workspace --all-targets --locked`. The suite includes unit tests in `src/` and compiled-binary or fixture-driven integration tests under `tests/`:

| Suite | Primary coverage |
| --- | --- |
| `src/orchestrator.rs` unit tests | The deterministic controller: dispatch, verification before review, revision rounds, disputes, Lead decisions, temporary assignments returning to their parent, budgets, fallbacks, bounded restarts, human requests; each confirmed 2.4.x production failure has a reproduction |
| `src/mission.rs`, `src/mission_store.rs`, `src/team.rs`, `src/briefs.rs`, `src/roadmap.rs`, `src/provider_failure.rs`, `src/migration.rs`, `src/file_lock.rs`, `src/setup_wizard.rs` unit tests | Record schema, atomic store and journal recovery, configuration validation and trust rules, reply parsing, roadmap parsing, failure classification, 2.x migration mapping, the edit lock, and the wizard's steps |
| `tests/mission_e2e.rs` | The real binary running a mission end to end against the stand-in agents: objection, repeated objection, Lead decision, corrective work, verification under GoshCoder's monitoring, approval, checkpoint, completion, a restart that keeps the mission's identity, a review of unchanged, unverified work that the Lead asks for, files that change after their tests and during a review, and a roadmap reworded to suit a wrong review |
| `tests/driven_agents.rs` | External coding-agent protocols using stand-ins |
| `tests/mcp_servers.rs` | MCP server discovery, configuration, and tool interaction |
| `tests/aperture_core.rs` | Aperture gateway behavior |

The stand-in programs in `tests/agents/programs/` let integration tests exercise external-agent protocols, including the three mission roles, without requiring vendor subscriptions or network access. They do not prove that a real vendor CLI behaves identically.

## Hermeticity check

The tests are also run with deliberately invalid AWS variables:

```sh
make test-hermetic
```

This sets `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, and `AWS_PROFILE` to `hermeticity-probe` values. A test that accidentally depends on the host's real cloud credentials fails or behaves differently. CI runs the entire suite twice: once normally and once with these values.

### Windows stack and timing

CI sets `RUST_MIN_STACK=16777216`. Match CI before investigating a Windows failure:

```powershell
$env:RUST_MIN_STACK = "16777216"
cargo test --locked --all-targets
```

Some tests use short timing windows for cancellation and process coordination. They can fail under heavy parallel load on a slower or contended machine even when the behavior passes in isolation. Rerun a suspected timing failure with a test-name filter and `--test-threads=1`, and record both results rather than treating the first failure as proof of a product defect.

## Formatting, lint, and dependency checks

```sh
make fmt-check
make vet
make lint
make vuln
```

`fmt-check` verifies Rust formatting. `vet` type-checks all targets without producing a release binary. `lint` runs Clippy with warnings denied. `vuln` runs `cargo audit` when the tool is installed. `make check` combines formatting, checking, linting, ordinary tests, hermetic tests, and the advisory check.

These checks establish code quality signals and known-advisory status for the checked lockfile. They do not establish that the application is secure or suitable for a particular environment.

## Live acceptance

Live acceptance runs the built binary against real installed coding agents in an isolated agent directory (`GOSHCODER_AGENT_DIR`) and a disposable workspace, never against the production agent directory or a live project. The 3.0 acceptance has three parts, recorded in [CHANGELOG.md](../../CHANGELOG.md) with their environment and results:

- A three-model mission on native Windows with genuinely different models in the three roles, where disagreements arise from the work rather than from scripted objections.
- A migration and continuation run against an isolated, sanitized copy of a real 2.4.x production workspace state, with credentials removed.
- An unattended workload long enough to exercise session rotation, verification, review, disputes, recovery, and budgets, with its real duration reported rather than padded.

## Installer and release checks

CI validates the installer scripts on every change:

```sh
shellcheck --shell=sh install.sh
```

PowerShell parses `install.ps1` with its language parser. The release archive job then builds the platform artifacts and runs `scripts/release-roundtrip.sh` on Linux. That script serves a locally built archive, runs the real installer against it, and confirms that a tampered archive is refused.

To build release artifacts on the current host:

```sh
make dist
```

Linux hosts produce Linux x86-64, Linux ARM64, and Windows x86-64 archives with cargo-zigbuild. macOS hosts produce macOS x86-64 and Apple silicon archives natively. A complete release gathers both hosts' artifacts under one checksum file. Windows on ARM uses the x86-64 binary through emulation.

`make dist` requires the platform tools listed above. It is not necessary for ordinary documentation or source changes.

## Documentation validation

The repository uses GoshDocs standard 1.0 with the `cli` profile. The configuration maps existing paths rather than moving documents to fit defaults.

```sh
goshdocs scan
goshdocs check
goshdocs evidence check
goshdocs check --strict
sh scripts/check-docs.sh
```

`check` validates structure, local links and anchors, image alternatives, editorial rules, and configured terminology. `scripts/check-docs.sh` additionally compares the Cargo version with the changelog and handbook metadata, then rebuilds the handbook and fails if the generated HTML changes.

The generated handbook and its historical audit records are excluded from GoshDocs editorial checks in `.goshdocs.yaml`. Its build instead checks anchors, screenshot references, and duplicate IDs, and the source modules are reviewed separately for current-version accuracy. `evidence check` validates evidence metadata, state transitions, and artifact references. `--strict` treats warnings as blocking.

A documentation change should also be reviewed for factual accuracy against the implementation. GoshDocs cannot prove that a claim is true, that a command works in every environment, or that a screenshot reflects the running application.

## Platform verification

GitHub Actions runs `cargo build --locked --all-targets` and the full test suite on Ubuntu, macOS, and Windows runners. Release archives are built separately as described above. A result on a GitHub-hosted runner does not prove behavior on every distribution, terminal, filesystem, or hardware configuration.

The compiled-binary integration suites are Unix-only except `tests/aperture_core.rs`, which compiles cross-platform Aperture code directly. On Windows, CI therefore exercises unit tests and cross-platform code rather than those Unix acceptance suites. `tests/driven_agents.rs`, `tests/mcp_servers.rs`, and `tests/mission_e2e.rs` require `python3` for their stand-ins. CI parse-checks `install.ps1` but does not run the PowerShell installer end-to-end; the release round trip exercises `install.sh` on Linux. Native Windows live acceptance results are release-specific workstation records in the changelog, not ordinary CI coverage.

## Evidence states

Use the GoshDocs evidence vocabulary consistently:

| State | Meaning |
| --- | --- |
| Verified | Appropriate evidence directly supports the claim |
| Implemented but unverified | Implementation exists, but adequate verification is incomplete |
| Partially implemented | Only part of the intended functionality exists |
| Experimental | Functionality exists but remains significantly uncertain or changeable |
| Planned | Intended but not implemented |
| Unsupported | Not supported |
| Unknown | Available information is insufficient |

A successful build, a unit test, a screenshot, and a live acceptance run have different scopes. None of them alone establishes production readiness, security, accessibility, or reliability.

## Verification gaps

The ordinary suite does not exercise every real provider account, every vendor CLI version, every operating system release, or every terminal emulator. Live acceptance is tied to the agents, accounts, and workstation it ran on. Accessibility has not been independently audited.

When adding a feature or fixing a defect, add a test at the lowest layer that can detect the behavior (for the engine, a controller test with the failing sequence of inputs), then add a compiled-binary or integration test when the defect involves process, filesystem, persistence, terminal, or cross-component behavior. Update the documentation and evidence record together. If verification cannot be run, record the gap rather than promoting the claim.
