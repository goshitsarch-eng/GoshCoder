# Historical parity

The [2.4.3 source](https://github.com/goshitsarch-eng/GoshCoder/tree/v2.4.3) is the functional baseline. File names below refer to src. See audit/ for path hashes, public structure fields (before serde renaming), catalog layer counts including retirements and test declarations. Run `make audit` from foundation/ with all three Git tags present. It checks tag identities and regenerates the indexes from pinned Git objects. The index covers tracked files. Manual review sampled key paths and tests, not every line.

| Area | Evidence | Decision | Foundation status |
|---|---|---|---|
| Auto, planning and scope | auto_runtime, planner_runtime, mission_scope, v243_tests | Preserve permanent parent identity and explicit revisions, remove competing phase writers | Partially implemented. Single or paired nested paths with up to 16 pinned read-only files |
| Profiles and Ralph | auto_config, presets, ralph_runtime | Simplify six profiles into assignment policy. Keep finite iterations and exact restart | Partially implemented. Bounded revisions |
| Advisor and arbitration | advisor_policy, advisor_runtime, runtime_integration_v236 | Preserve independent inputs, timeout isolation, escalation and no substitution by default | Partially implemented. Isolated review and advisory arbitration |
| Direct models and gateways | providers, bedrock, google_auth, catalog, provider_usage | Restore Chat, Responses, Azure, Messages, Google, Vertex, Mistral and Converse separately. Pin provider and billing | Partially implemented. Nine loopback formats and exact historical catalog lookup. Direct vendor access and streaming remain open |
| Installed agents | agents, agents_rpc, agents_acp, driven_agents | Preserve session and cancellation semantics behind external confinement | Partially implemented. Generic native executable and fixed live CLI fixture |
| Budgets and failover | failover, auto_config, provider_usage_v234 | Reserve before dispatch. Never infer free usage from missing costs | Partially implemented. Request caps, model and provider pins, micro-USD reservations, warnings and operator receipts. No automatic upstream billing or failover |
| Git | git_auto, v243_tests | Keep checkpoints and divergence guards. Separate publication authorization | Partially implemented. Local direct main only |
| Jobs and context | background, compaction, summarizer, sessions, sessionlog | Preserve transcripts and bounded handover. Remove narrative authority | Partially implemented. Archive and transcripts |
| Terminal and CLI | ui, line_editor, session_picker, activity, auto_ui | Preserve keyboard, scrollback and headless status from one record | Partially implemented. Nine panels, team sidebar, local setup wizard, slash commands and CLI. No general chat editor |
| Migration | config, auto_config, setup_wizard | Import allowlisted fields with preview. Drop credentials and inherited autonomy | Partially implemented. Profile maxCalls only |
| Extensions | mcp_manager, aperture, omniroute, attachments, webaccess, export_html, resources | Reassess each tool against scope before enabling | Unsupported |
| Desktop automation | computeruse | Exclude from terminal product | Unsupported |

2.3.6 (2215d50) records 1,318 passes and a live Windows soak. Static Rust test attribute matching found 1,291, all still present by path and name in 2.4.3 (631603d, 1,714), with 1,172 retained in 3.0.2 (ec816be, 1,357). Counts exclude generated cases and do not indicate passing tests. The v236 suite changed by 118 diff lines in 2.4.3. Retest mixed providers, correlation and migration. The later v243 tests add parent restoration, blocked checkpoint and negation regressions. Replace prose-based authorization entirely.

Historical agents.rs reports enforced review for Codex, Claude and Muse, requested mode for Copilot, OpenCode, Kimi, Vibe, Devin and Grok, unavailable for Antigravity and Kiro. These labels are historical claims only. See audit/providers.tsv for exact IDs by layer.

## Historical reruns

Built 2.4.3 with Rust 1.100.1 using cargo build --release --locked in an exported copy. The retained runtime_integration_v236 and lifecycle_reliability_v235 suites passed 10 tests each. The v240_integration suite initially passed 3 of 5. The failover preview found an installed Codex option where the fixture expected a safe pause. The terminal wizard cancelled discovery where the test expected an unsaved-changes prompt. All five passed both serially and in parallel with PATH restricted to a temporary Python 3 link, /usr/bin and /bin. Treat installed-agent availability as explicit fixture input. These tests use simulated external protocols.
