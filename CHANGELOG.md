# Changelog

All notable changes to GoshCoder are documented in this file.
For detailed technical handoff notes and earlier release history back to `0.7.0`, see [`CONTINUE.md`](CONTINUE.md) and [`docs/reference.md`](docs/reference.md).

## [2.2.0] - 2026-12-10

### Independent Arbitrator (Third Model Role)

- **Optional read-only Independent Arbitrator** (`src/advisor.rs`, `src/advisor_policy.rs`, `src/advisor_runtime.rs`, `src/advisor_ui.rs`):
  - Disabled by default (`arbitrator.enabled: false`), preserving all pre-2.2.0 Advisor and Ralph behavior when off, and strictly dormant during normal coding when enabled.
  - Reuses existing catalog model discovery (no hardcoded model names), provider protocols, external agent bridges, credential redactor, and auth/billing pinning.
  - Integrated into the `/advisor` settings panel (with global `advisor.json` and `/trust`-gated `.goshcoder/advisor.json` layering), plus `/advisor arbitrator on|off|model|test|status|history [n]|set|unset` commands.
  - Defaults: `enabled: false`, `maxPerTask: 5`, `maxPerSession: 10`, `maxAttemptsPerDispute: 1`, `timeoutSeconds: 180`, `onUnavailable: "pause"`.
- **Genuine Disagreement Classification:** distinguishes productive corrective work (executor editing files / rerunning checks after advice, awaiting background tests, or advisor identifying a genuinely new defect) from true deadlocks (repeated revisions without progress, explicit rejection, conflicting technical stances), with an overall `3 × maxRevisionRounds` loop-protection cap.
- **Bounded Redacted Evidence Package & Two-Step Review:** sends user requirements, authorized scope, architectural constraints, executor & advisor positions, outstanding objections, diffs, workspace state, confirmed vs failed/pending checks, evidence freshness, prior attempts, file excerpts, and safety constraints through `Redactor`; runs an independent evidence-only assessment before seeing model positions when `independentReview` is enabled.
- **Structured Fail-Closed Verdicts:** strictly parses the 8-section format or strict JSON (`uphold_advisor`, `uphold_executor`, `require_corrective_work`, `recommend_alternative`, `require_additional_evidence`, `escalate_to_user`). Malformed, partial, unsupported, or contradictory outputs always fail closed to pausing for the user and are never treated as approval.
- **Hard Safety Boundaries:** arbitration can never override user approvals (`requireApproval` on high-risk operations), advisor `escalate` verdicts, workspace confinement, agent permissions, `/trust` restrictions, credential/billing pinning, subscription usage limits, or mandatory verification (cannot turn a failed, stale, or unverified check into passed/verified work). External coding agents without enforceable read-only interfaces (`antigravity`, `kiro-cli`, `opencode-cli`) are refused as arbitrators both in config and at session start (`holds_to_reading()`).
- **Strict Separation from Advisor Fallback:** arbitration resolves technical disagreements; `onUnavailable: fallback` handles an unavailable advisor. Never substitutes one for the other or silently switches billing sources.

### Unattended Long-Running Development & Ralph Reliability

- **Ralph + Arbitration Integration (`src/ralph.rs`, `src/ralph_runtime.rs`, `src/advisor_policy.rs`):**
  - Holds completion while arbitration, arbitrator-ordered corrective work (`arbitration_review_owed` + `Gate::FinalReview`), or verification remains owed.
  - Automatically continues the active Ralph iteration after eligible arbitration verdicts and advances once fresh verification passes advisor review.
  - Persists held `<promise>COMPLETE</promise>` claims (`claimedIteration`) in `.ralph/<name>.json` across application restarts.
- **Session Durability & Recovery:** reopening a session (`-continue` / `/resume`) now restores task/session consultation & arbitration budgets, unresolved standoff state, arbitration history, and held objections instead of resetting them.
- **Cancellation Hardening:** `Esc`, `Ctrl+C`, `/advisor cancel`, and `leave_chat()` cancel in-flight consultations, plan reviews (`review_plan_for_agent`), and arbitrations immediately with zero post-cancel follow-up turns.
- **Read-Only Hardening & Memory Bounds:**
  - `MuseDriver` resume fallback for `:read-only` sessions explicitly enforces `session/setApprovalMode(mode="denyUnmatched")`.
  - Bounded `Tracker` maps (`MAX_TRACKED_KEYS = 256`), `Bridge.contexts` (`MAX_CACHED_CONTEXTS = 128`), and `NATIVE_RATE_LIMITS` (`MAX_RATE_LIMIT_ENTRIES = 64`).
  - Fixed Advisor settings panel viewport scrolling (`src/ui.rs`) so `↑ N more` / `↓ N more` indicators never overwrite the selected row.

### Usage, Allowance & Rate-Limit Reporting and Context Accounting

- **Strict Metric Separation (`src/agents.rs`, `src/providers.rs`, `src/advisor_ui.rs`, `src/main.rs`):**
  - Separates **context occupancy**, **session token consumption**, **subscription allowance**, **rate limits**, and **metered API spend** in the sidebar and `/status`.
  - Never fabricates percentages or reset times, marks cached snapshots older than 5 minutes as `(stale)`, isolates cached data per `(provider, auth_scope)` using a non-secret SHA-256 credential tag (cleared on login/logout), and hides `$0.0000 spent` on subscription/agent-login sessions.
- **Official Coding Agent & Native HTTP Interfaces:**
  - **Muse Code (`muse-code`):** `usage/read` RPC, `usage/changed` notifications, and `quota` errors (`window` & `weekly`, resets, tier); live `session/contextUsage` separate from cumulative `session/tokenUsage.cumulative`; distinct automatic vs manual compaction reporting.
  - **Codex (`codex-cli`):** `account/rateLimits/read` RPC & `account/rateLimits/updated` notifications (`5h` & `7d`, resets, plan); per-turn active input context (`last`) separate from cumulative (`total`); `contextCompaction` invalidates cached context occupancy.
  - **Claude Code (`claude-code`):** passive capture of official `rate_limit_event` frames (`five_hour` / `seven_day` or active window); never spawns background `-p` calls to poll; `compact_boundary` invalidates cached context occupancy; live turn context separated from `result.modelUsage`.
  - **ACP agents (`copilot-cli`, `kimi-cli`, `mistral-vibe`, `grok-build`, `devin-cli`, `antigravity`, `kiro-cli`, `opencode-cli`):** optional `agentCapabilities.quota` (`quota/status` & `quota/status_update`) only when advertised; otherwise honestly shows `allowance: unavailable` with zero polling; separates `usage_update` context occupancy from cumulative `PromptResponse.usage` and invalidates occupancy on `/compact`.
  - **Native HTTP providers (`src/providers.rs`):** captures `anthropic-ratelimit-unified-5h/7d-*`, `anthropic-ratelimit-*`, `x-ratelimit-*`, and `retry-after` / `retry-after-ms` headers on success and error responses with zero extra requests.

### Verification & Documentation

- Added comprehensive unit, security, sidebar/terminal-width, bridge, HTTP header, full-binary GoshDOS 16-step end-to-end, full-binary native HTTP arbitration end-to-end, and 105-iteration accelerated overnight stress tests.
- Executed a 60+ minute real-time soak test of the compiled `2.2.0` binary against deterministic stand-in agents (with `-continue` restarts and 4-way concurrent bursts) and before/after performance benchmarks.
- Updated `README.md`, `docs/reference.md`, `CONTINUE.md`, and the illustrated handbook (`docs/handbook/index.html`) with new screenshots (`arbitrator-settings.png`, `usage-sidebar.png`, `arbitration-lifecycle.png`).

## [2.1.2] - 2026-12-10

- Fixed Muse Code live context occupancy gauge (`session/contextUsage` notifications + `model/list` `contextLimit` fallback) and distinct automatic vs manual compaction reporting.

## [2.1.1] - 2026-12-10

- Allowed read-only coding agent advisors to use their own reading tools without discarding advice; added single-retry misuse correction.
- Hardened Windows/PowerShell/WSL path handling, non-check command classification (`Get-FileHash`, `Copy-Item`, `git`), exit-status reliability, and untracked build-output filtering for evidence freshness.

## [2.1.0] - 2026-12-10

- Re-armed end-of-turn final reviews when refused on stale evidence (bounded to 3 send-backs), enabled Ralph loops on coding agents, and added background command completion tracking for Muse Code.

## [2.0.0] - 2026-12-09

- Removed remaining built-in subscription logins (`openai-codex`, `github-copilot`, `xai`, `kimi-coding` sign-ins); all subscriptions now run exclusively through their vendor coding agents.
