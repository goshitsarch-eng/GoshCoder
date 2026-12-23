# GoshCoder known limitations

## Scope

This document covers GoshCoder 3.0.2 as represented by the current source tree. It distinguishes behavior that is implemented but unverified from behavior that is not supported. Release history is in [CHANGELOG.md](../../CHANGELOG.md); the scope and method of verification are in the [testing guide](../testing/index.md) and [evidence index](../evidence/index.md).

## Functional limitations

### Provider and model availability

The catalog contains 42 model API and gateway providers and 11 external coding-agent providers. A catalog entry is not a guarantee that an account can use a particular model. Availability depends on the vendor, region, subscription, gateway routing, account policy, and installed agent version. Live provider behavior is not exercised by the ordinary test suite.

GoshCoder does not sign in to Claude, ChatGPT, GitHub Copilot, Grok, Kimi, Muse, or other subscriptions directly. Those subscriptions are used through the vendor's own CLI. If a vendor changes its CLI protocol, authentication flow, or automation terms, the corresponding integration may stop working until GoshCoder is updated.

### External coding agents

External agents retain control of their own tools and permissions. GoshCoder's built-in `-tools` setting does not restrict an external agent's internal loop. Read-only enforcement depends on the agent protocol. Agents that cannot enforce read-only execution from outside, including Antigravity, Kiro, and OpenCode, cannot serve as the interactive advisor's arbitrator; as a mission's Advisor or Engineering Lead they are consulted without tools, which does not depend on that enforcement.

Claude Code background jobs started with its own `run_in_background` mechanism do not expose operating-system process IDs or out-of-turn completion events through the current protocol. GoshCoder labels these jobs unmonitored; a mission's verification never assumes such a job passed, and configured managed verification commands are the reliable evidence.

### Missions

The mission engine makes scheduling, review ordering, dispute escalation, verification, budgets, and recovery deterministic and bounded. It does not make a model's judgment correct: the quality of implementation, reviews, and Lead decisions depends on the configured models. A review that passes bad work passes it.

Verification is only as strong as `verification.commands`. Without configured commands, the Coder's own reliable foreground runs are the evidence, which a careless Coder can fail to produce. The managed commands run as the user, inside the workspace, and are not sandboxed beyond what the operating system provides.

Without configured commands, checks are recognized from the command lines the Coder runs. A throwaway probe that fails can be taken for a check and holds the assignment up until it passes or a diagnostic review sets it aside; `goshcoder mission status` names it.

Whether files changed after they were verified or approved is told from Git. In a workspace that is not a Git repository, only edits that GoshCoder sees the Coder make withdraw a pass. Files that Git ignores are never compared. A change that lands in the moment between the last comparison and the commit is caught only by the commit's own checks.

Rewording of requirements is noticed in the authorized roadmap documents, not in other specifications they refer to, and by comparing text: whether a new wording means the same is the Lead's judgment. A rewording made before any review is shown to the Advisor and does not go to the Lead by itself.

The points listed under one minor finding are recorded as findings of their own, and a later review that mentions them again adds them again. The list of open non-blocking findings can therefore hold duplicates and grows during a long assignment. They hold nothing up; removing them is deferred to a later release.

Roadmap progression follows headings and checklists in the authorized documents. Documents that do not use headings or checklist items for phases yield a single-phase mission. Scope judgments beyond the recorded exclusions and boundaries are made by the Advisor and Lead, not by deterministic code.

A mission runs in one process at a time per workspace; a second one is refused, and operator commands given elsewhere are passed to the first. Files saved in the workspace while a mission runs cannot be told apart from the team's work, so they are verified, reviewed and checkpointed with it.

### Git

Git automation pauses on ambiguous file ownership, remote divergence, failed verification, or secret detection and asks the Coder to remediate, or the human when remediation fails. It does not resolve those conditions silently. When the process is killed during a Coder turn (a crash, a power loss, an antivirus product), the mission goes on, but files that the unfinished turn had changed cannot be told apart from yours. They are verified and reviewed as usual, and the checkpoint is held back; the Coder's attempt to clear that up may not succeed, and then you have to commit those files yourself. Verified publication is limited to an explicitly authorized repository, remote, and fast-forward destination branch and never force-pushes.

### Interface and documentation artifacts

The nine-step wizard screenshots were recaptured from the 3.0.0 release candidate on Windows 11. The sidebar screenshot in the README and the user guide, and the other handbook images, are release artifacts from 2.4.0 and earlier; they do not show the mission sidebar. Handbook search, filtering, and themes work locally in a browser, but the handbook does not provide a documentation website, hosting, or server-side search.

`goshdocs check --strict` (GoshDocs 0.1.0, standard 1.0) was run on the 3.0 documentation tree; see `docs/evidence/documentation-validation.evidence.yaml`. It validates structure, links, editorial rules, and evidence references, not the truth of a claim.

Screen reader behavior, high-contrast use, keyboard-only coverage beyond the documented shortcuts, and assistive technology compatibility have not been independently audited.

## Platform limitations

The published build matrix covers Linux x86-64 and ARM64, macOS x86-64 and Apple silicon, and Windows x86-64. Windows ARM64 uses the x86-64 binary through emulation. Native Windows ARM64, 32-bit Windows, and other operating systems or architectures are unsupported by the release installers. Source builds outside the CI matrix are implemented but unverified.

The Windows binaries are not signed. Microsoft Defender's machine-learning detection can take an unsigned, newly built binary for malware. It did so twice with local cross-compiled builds during live tests: a build of 3.0.1 on 2026-12-21 (`Behavior:Win32/DefenseEvasion.A!ml`) and one of 3.0.2 on 2026-12-22 (`Trojan:Win32/Bearfoos.A!ml`), which it ended and quarantined during a mission. The cause is not established. Its scan of the archive that continuous integration built from the same 3.0.2 source found nothing, and it did not interfere while that binary ran a live mission. The scan of the published binary is recorded in the release notes; a clean scan does not rule out a later detection. Check a download against the published checksums, and do not turn protection off to run it. A mission ended this way goes on from its record with the next `goshcoder mission run`, with the limit on checkpoints described under [Git](#git).

The team wizard requires a fullscreen terminal. The main chat supports line mode for constrained terminals, but a mission is driven only by the fullscreen session or by `goshcoder mission run`; line mode does not run missions. Layout varies with terminal size, and a terminal smaller than 80x24 may not present all sidebar information.

The installers require network access unless a local release archive or source checkout is supplied. `install.sh` requires `curl` or `wget`, plus `sha256sum`, `shasum`, or `openssl`. A source build requires the Rust toolchain pinned by `rust-toolchain.toml`.

## Verification gaps

The following claims do not have current, independently reproduced acceptance evidence in this documentation set:

- Release-time live-provider acceptance results recorded in [CHANGELOG.md](../../CHANGELOG.md), including third-party agent versions and account-specific model access. These are release records, not tests rerun for this documentation change.
- Production behavior in any specific deployment, including uptime, data integrity, security, accessibility, or fitness for a particular purpose.
- The mission sidebar screenshot for 3.0, and behavior of every supported external coding-agent version.
- Sustained unattended operation: the eight-hour run planned for the release candidate was not performed; the live mission ran for 28 minutes (two roadmap phases) before the acceptance host stopped it for memory pressure.
- Disputes that arise by themselves between live models. Three disputes were settled by a live Engineering Lead, but each began with a planted review ([record](../evidence/live-dispute.evidence.yaml)). An Advisor's escalation, an authorization concern and an objection that comes back after a revision are covered by the automated tests only.
- The referral of a reworded roadmap to a live Engineering Lead, and the withdrawal of a pass because files changed, in a live mission. Neither situation arose in the live runs of 3.0.2; the automated tests cover both.
- Mission runs, driven agents and MCP servers on Windows in continuous integration. Those three integration suites are Unix-only; on Windows the evidence is the unit tests and the live runs recorded in the [evidence index](../evidence/index.md).
- Live MCP interoperability with every client and agent.
- The fixes made between the 3.0.0 candidate and 3.0.1 in a live mission. They are covered by the automated suite, which runs on Linux, macOS and Windows in CI; the live, migration and performance records are from the candidate.

Evidence records must not be promoted to `verified` without an artifact that directly supports the claim. Where no artifact exists, the state remains `implemented-unverified`, `partially-implemented`, `experimental`, `unsupported`, or `unknown`.

## Data safety and recovery

`auth.json` is protected by filesystem permissions rather than encryption. Anyone or any process that can read it as the same user can read stored credentials. `team.json` contains no credentials, but exported sessions, mission journals, and transcripts can contain source code or secrets and require manual review before sharing.

The mission record is written atomically with a previous-version fallback, and its journal is append-only with a checksum per line. A torn journal line is quarantined on load. No backup protects against every disk, filesystem, or operator failure: store independent backups of important repositories and `~/.goshcoder/agent/`, use version control for source changes, and review agent-created commits before publication.

The 2.x migration never modifies or deletes `auto.json`, `advisor.json`, or `auto/state-*.json`; 2.4.3 stays available as the rollback. Re-running the migration against a workspace that already has a mission is refused unless `--force` is given, which replaces the mission record.
