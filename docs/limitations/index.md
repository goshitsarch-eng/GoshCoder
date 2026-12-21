# GoshCoder known limitations

## Scope

This document covers GoshCoder 2.4.3 as represented by the current source tree and release configuration. It distinguishes behavior that is implemented but unverified from behavior that is not supported. Release history is in [CHANGELOG.md](../../CHANGELOG.md); the scope and method of verification are in the [testing guide](../testing/index.md) and [evidence index](../evidence/index.md).

## Functional limitations

### Provider and model availability

The catalog contains 42 model API and gateway providers, the TypeSafe decision provider, and 11 external coding-agent providers. A catalog entry is not a guarantee that an account can use a particular model. Availability depends on the vendor, region, subscription, gateway routing, account policy, and installed agent version. Live provider behavior is not exercised by the ordinary test suite.

GoshCoder does not sign in to Claude, ChatGPT, GitHub Copilot, Grok, Kimi, Muse, or other subscriptions directly. Those subscriptions are used through the vendor's own CLI. If a vendor changes its CLI protocol, authentication flow, or automation terms, the corresponding integration may stop working until GoshCoder is updated.

### External coding agents

External agents retain control of their own tools and permissions. GoshCoder's built-in `-tools` setting does not restrict an external agent's internal loop. Read-only enforcement depends on the agent protocol. Agents that cannot enforce read-only execution from outside, including Antigravity, Kiro, and OpenCode, cannot be used as an Independent Arbitrator.

Claude Code background jobs started with its own `run_in_background` mechanism do not expose operating-system process IDs or out-of-turn completion events through the current protocol. GoshCoder labels these jobs `UnmonitoredExternal`; they require independent verification before an audit or hardening gate can treat them as complete.

### Auto Mode and classification

TypeSafe Jev produces recommendations, not guarantees of correct classification. Deterministic tests exercise the policy engine with fixtures; they do not establish live classification accuracy for a user's rubric or provider. The optional long-context decision header is experimental and disabled by default.

Full Auto is bounded by configured permissions, budgets, and policy. It is not a substitute for reviewing changes before publication. Live TypeSafe and OpenRouter decision behavior, including model-specific availability and pricing, must be evaluated in the user's environment.

### Git and failover

Git automation pauses on ambiguous file ownership, remote divergence, failed verification, unresolved findings, or secret detection. It does not resolve those conditions autonomously. Verified publication is limited to an explicitly authorized repository, remote, and fast-forward destination branch.

Provider failover depends on the availability and truthful reporting of the underlying provider or agent. An unknown failure does not prove that a subscription is exhausted. The default `subscription-only` billing policy prevents metered API fallback until the user authorizes a different policy.

### Interface and documentation artifacts

The illustrated handbook and screenshots are release artifacts from 2.4.0. They have not been recaptured against 2.4.3. Handbook search, filtering, and themes work locally in a browser, but the handbook does not provide a documentation website, hosting, or server-side search.

Automated `goshdocs check` CLI validation was not executed for the 2.4.3 documentation updates because the GoshDocs CLI is not installed on the release workstation. Documentation edits were reviewed manually against the GoshDocs editorial and release rules in `.agents/skills/goshdocs/`.

Screen reader behavior, high-contrast use, keyboard-only coverage beyond the documented shortcuts, and assistive technology compatibility have not been independently audited.

## Platform limitations

The published build matrix covers Linux x86-64 and ARM64, macOS x86-64 and Apple silicon, and Windows x86-64. Windows ARM64 uses the x86-64 binary through emulation. Native Windows ARM64, 32-bit Windows, and other operating systems or architectures are unsupported by the release installers. Source builds outside the CI matrix are implemented but unverified.

The interactive configuration wizard requires a fullscreen terminal. The main chat supports line mode for constrained terminals, but layout and interactive behavior vary with terminal size and capability. A terminal smaller than 80x24 may not present all sidebar information.

The installers require network access unless a local release archive or source checkout is supplied. `install.sh` requires `curl` or `wget`, plus `sha256sum`, `shasum`, or `openssl`. A source build requires the Rust toolchain pinned by `rust-toolchain.toml`.

## Verification gaps

The following claims do not have current, independently reproduced acceptance evidence in this documentation set:

- Release-time live-provider acceptance results recorded in [CHANGELOG.md](../../CHANGELOG.md), including third-party agent versions and account-specific model access. These are historical release records, not tests rerun for this documentation change.
- Native Windows extended soak, stress, and performance measurements from earlier releases. The test code remains in the repository, but equivalent long-duration runs are not part of ordinary documentation validation.
- Production behavior in any specific deployment, including uptime, data integrity, security, accessibility, or fitness for a particular purpose.
- Screenshot currency for 2.4.3 and behavior of every supported external coding-agent version.
- Automated `goshdocs check` CLI execution for 2.4.3 documentation changes (manual rule audit performed instead; GoshDocs CLI was not installed on the test workstation).
- Eight-hour continuous wall-clock duration on a single unattended engineering project. The 2.4.3 native Windows unattended multi-phase engineering acceptance project (`tinywal`) completed all four authorized phases honestly in 31 minutes 43.5 seconds with zero human interventions rather than padding runtime. Multi-day live runs remain dependent on vendor CLI stability, provider quotas, and user configuration.
- Live MCP interoperability with every client and agent. GoshDocs MCP validation is performed through the GoshDocs CLI and stdio protocol, which does not prove compatibility with other clients.
- A single default-parallel Windows test result. Three timing-sensitive tests failed under default parallelism and passed in isolation; a bounded four-thread run completed with 1,567 passes and no failures. See the [cargo test evidence](../evidence/cargo-tests.evidence.yaml).

Evidence records must not be promoted to `verified` without an artifact that directly supports the claim. Where no artifact exists, the state remains `implemented-unverified`, `partially-implemented`, `experimental`, `unsupported`, or `unknown`.

## Data safety and recovery

`auth.json` is protected by filesystem permissions rather than encryption. Anyone or any process that can read it as the same user can read stored credentials. Exported configuration bundles omit credentials, but exported sessions and transcripts can still contain source code or secrets and require manual review.

Auto Mode workspace state has a 4 MiB mandatory safety limit and a 64 KiB preferred size. Above the preferred size, GoshCoder uses lossless compaction and sidecar files; state above the mandatory limit is refused rather than silently truncated. Keep backups before repairing or deleting state manually.

Configuration saves and imports use atomic writes and backups, but no backup protects against every disk, filesystem, or operator failure. Store independent backups of important repositories and `~/.goshcoder/agent/`. Use version control for source changes and review agent-created commits before publication.