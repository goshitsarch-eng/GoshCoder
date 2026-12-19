# GoshCoder testing and verification

## Scope

This guide explains how to reproduce the checks that exercise GoshCoder's implementation and documentation. It distinguishes fast local checks, compiled-binary integration tests, platform-specific release checks, and historical live-provider acceptance. A passing suite supports only the behavior that suite exercises.

The current CI definition is [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml). The release workflow is [`.github/workflows/release.yml`](../../.github/workflows/release.yml). The [evidence index](../evidence/index.md) records observed documentation-time verification, while [CHANGELOG.md](../../CHANGELOG.md) preserves release-time results.

## Prerequisites

Rust 1.100.1 is pinned in `rust-toolchain.toml`, and `Cargo.toml` requires Rust 1.100 or later. Use `rustup` so the pinned compiler and components are selected automatically. Git is required for version stamping and tests that create repositories.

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

This runs `cargo test --workspace --all-targets --locked`. The suite includes unit tests in `src/`, terminal and state-machine tests in `src/v240_tests.rs`, and compiled-binary or fixture-driven integration tests under `tests/`:

| Suite | Primary coverage |
| --- | --- |
| `tests/auto_mode.rs` | Auto Mode orchestration behavior |
| `tests/auto_mode_audit_matrix.rs` | Audit lifecycle scenarios and transition invariants |
| `tests/auto_mode_hardening.rs` | Hardening entry, verification, and recovery |
| `tests/auto_mode_v233.rs` | Regression coverage for background work and observability |
| `tests/driven_agents.rs` | External coding-agent protocols using stand-ins |
| `tests/lifecycle_reliability_v235.rs` | Lifecycle reconciliation and exactly-once behavior |
| `tests/live_reassignment_audit_v234.rs` | Profile reassignment and audit isolation |
| `tests/mcp_servers.rs` | MCP server discovery, configuration, and tool interaction |
| `tests/provider_usage_v234.rs` | Provider usage, allowance, and billing isolation |
| `tests/runtime_integration_v236.rs` | Compiled-binary runtime recovery scenarios |
| `tests/v240_integration.rs` | Configuration, Git, failover, mission scope, and wizard integration |
| `tests/aperture_core.rs` | Aperture gateway behavior |

The stand-in programs in `tests/agents/programs/` let integration tests exercise external-agent protocols without requiring vendor subscriptions or network access. They do not prove that a real vendor CLI behaves identically.

## Hermeticity check

The tests are also run with deliberately invalid AWS variables:

```sh
make test-hermetic
```

This sets `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, and `AWS_PROFILE` to `hermeticity-probe` values. A test that accidentally depends on the host's real cloud credentials fails or behaves differently. CI runs the entire suite twice: once normally and once with these values.

For a more direct check that no credential leaked into test output, inspect the test logs and compare a run in a clean environment. The hermeticity probe does not cover every provider environment variable, so a credential-dependent failure should still be treated as a test isolation defect.

### Windows stack and timing

CI sets `RUST_MIN_STACK=16777216`. A Windows run without that setting overflowed the stack in `round12_p0_p1_hardening_regressions`; rerunning with the CI value avoided that crash. Match CI before investigating a Windows failure:

```powershell
$env:RUST_MIN_STACK = "16777216"
cargo test --locked --all-targets
```

Some tests use short timing windows for cancellation and deadlock detection. They can fail under heavy parallel load on a slower or contended machine even when the behavior passes in isolation. Rerun a suspected timing failure with a test-name filter and `--test-threads=1`, and record both results rather than treating the first failure as proof of a product defect.

## Formatting, lint, and dependency checks

```sh
make fmt-check
make vet
make lint
make vuln
```

`fmt-check` verifies Rust formatting. `vet` type-checks all targets without producing a release binary. `lint` runs Clippy with warnings denied. `vuln` runs `cargo audit` when the tool is installed. `make check` combines formatting, checking, linting, ordinary tests, hermetic tests, and the advisory check.

These checks establish code quality signals and known-advisory status for the checked lockfile. They do not establish that the application is secure or suitable for a particular environment.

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

The generated handbook and its historical audit records are excluded from GoshDocs editorial checks in `.goshdocs.yaml`. Its build instead checks anchors, screenshot references, and duplicate IDs, and the source modules are reviewed separately for current-version accuracy. `evidence check` validates evidence metadata, state transitions, and artifact references. `--strict` treats warnings as blocking. The configured baseline records historical documentation debt so new findings remain visible without hiding the old ones.

A documentation change should also be reviewed for factual accuracy against the implementation. GoshDocs cannot prove that a claim is true, that a command works in every environment, or that a screenshot reflects the running application.

## Platform verification

GitHub Actions runs `cargo build --locked --all-targets` and the full test suite on Ubuntu, macOS, and Windows runners. Release archives are built separately as described above. A result on a GitHub-hosted runner does not prove behavior on every distribution, terminal, filesystem, or hardware configuration.

The compiled-binary integration suites are Unix-only except `tests/aperture_core.rs`, which compiles cross-platform Aperture code directly. On Windows, CI therefore exercises unit tests and cross-platform code rather than those Unix acceptance suites. `tests/driven_agents.rs` and `tests/mcp_servers.rs` also require `python3` for their stand-ins. CI parse-checks `install.ps1` but does not run the PowerShell installer end-to-end; the release round trip exercises `install.sh` on Linux. Native Windows live-provider and ConPTY acceptance results are release-specific workstation records in the changelog, not ordinary CI coverage.

Native Windows NTFS, ConPTY, long-running soak, and live-provider acceptance records are retained in the changelog for the releases where they were performed. They are not rerun by documentation validation. Treat them as release-specific evidence tied to their recorded version, environment, and commit, not as guarantees for later changes.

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

The ordinary suite does not exercise every real provider account, every vendor CLI version, every operating system release, or every terminal emulator. Long-duration performance and soak tests exist in the repository, but their runtime cost means they are not part of a normal documentation pass. Accessibility has not been independently audited.

When adding a feature or fixing a defect, add a test at the lowest layer that can detect the behavior, then add a compiled-binary or integration test when the defect involves process, filesystem, persistence, terminal, or cross-component behavior. Update the documentation and evidence record together. If verification cannot be run, record the gap rather than promoting the claim.