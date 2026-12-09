# GoshCoder reference

The full reference: everything the [README](../README.md) leaves out, from the
relationship to pi and every flag and key to each extension's details,
security notes, known gaps and deviations from pi. The
[handbook](handbook/index.html) is the illustrated manual.


**GoshCoder is a derivative work, not an original one.** It is a Rust
reimplementation of [pi](https://github.com/earendil-works/pi) — Mario
Zechner's TypeScript coding agent — and the design it is good at is pi's.
Its interactive interface is built with
[Ratatui](https://ratatui.rs/) and Crossterm.

[Relationship to pi](#relationship-to-pi) explains what that means in
practice. [`NOTICE`](../NOTICE) credits every project adapted here, and
[`LICENSE`](../LICENSE) covers GoshCoder itself.

## Handbook

The full user manual, architecture guide and audit report is
[`docs/handbook/index.html`](handbook/index.html). It is one
self-contained page: open the file in any browser (double-click it, or
`xdg-open docs/handbook/index.html`, `open …` on macOS, `start …` on Windows).
It needs no server, network connection or build step. It has search, filters,
light and dark themes, and screenshots of the running program. It also lists
the defects found when version 0.6.0 (revision `3870a05`) was audited on
2026-10-08, with evidence, and marks which of them version 0.7.0 fixed. This
README is the short version.

## Relationship to pi

GoshCoder is a **fork in substance**. It is not a git fork — the two share no
source language, and every file here was written against pi's source rather
than branched from it — but the lineage is not incidental. The wire protocols,
the session format, the tool surface, the resource conventions, the credential
layout and the model catalog are all pi's, and the project would not exist
without it.

What that means concretely:

- **The formats are pi's on purpose.** `auth.json` uses pi's encoding, and
  sessions are written in pi's v3 JSONL, so `-sessions-dir
  ~/.pi/agent/sessions` reads and writes the same files pi does.
  Interoperability is a goal here, not a side effect.
- **The model catalog is generated from the pi reference**, not maintained by
  hand. Models pi does not carry yet live in a separate
  `catalog_extra.json` so a regeneration cannot silently drop them.
- **Ported files name their source.** Each opens with a comment giving the pi
  path it was written against, and documents inline wherever GoshCoder's
  behaviour diverges.
- **Where it differs, it says so.** See [Deviations from pi](#deviations-from-pi)
  for the list, and [Known gaps](#known-gaps) for what is not implemented.

Several pi extensions are reimplemented here as native Rust built-ins rather
than loaded as npm packages. Each is an adaptation with no upstream code
bundled, and each is credited with its author, repository and licence in
[`NOTICE`](../NOTICE) — see [Extensions](#extensions).

GoshCoder is not affiliated with, sponsored by, or endorsed by the pi project,
its author, or any other project named in `NOTICE`. **Bugs you find here are
GoshCoder's own — please report them on this repository, not upstream.**

## Install

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1 | iex
```

Both installers download the release archive for your platform and its
`checksums.txt`, check the SHA-256, and refuse an archive that does not match.
Re-running upgrades in place.

- `install.sh` flags: `--dir <path>`, `--version <tag>`, `--from-source`,
  `--no-modify-path` (pass them after `sh -s --` when piping). The same can be
  set with `GOSHCODER_INSTALL_DIR`, `GOSHCODER_VERSION` and
  `GOSHCODER_FROM_SOURCE=1`. It verifies with `sha256sum`, `shasum` or
  `openssl`, and refuses to install when none of them exists.
- `install.ps1` parameters: `-InstallDir`, `-Version`, `-FromSource`,
  `-NoModifyPath`. They cannot be passed through `irm | iex`; set
  `GOSHCODER_INSTALL_DIR` or `GOSHCODER_VERSION` first, or download the script.
- When no release is published at all, both installers build the default
  branch from source. When the version is known (pinned, or the latest
  release) but its archive cannot be downloaded, they build exactly that tag
  from source instead, and fail if the tag does not exist. A checksum mismatch
  or a missing `checksums.txt` always stops the install. Ctrl-C stops it too.

**From a checkout**

Requires Rust 1.100 or newer. `rust-toolchain.toml` pins the exact release
(1.100.1), which rustup installs on first use, so every build, the installers'
source builds included, uses the same compiler and lints; bump it together with
`rust-version` in `Cargo.toml`.

```sh
make build      # release binary in bin/, stamped with `git describe`
make install    # copied to $CARGO_INSTALL_ROOT/bin or ~/.cargo/bin
make check      # rustfmt, cargo check, Clippy, tests, and cargo audit when installed
```

`make help` lists the targets. `make dist` builds the release archives for
the host it runs on: on Linux it cross-compiles Linux amd64/arm64 and Windows
amd64 with cargo-zigbuild (Windows on ARM runs that build under emulation); on
macOS it builds both Mac architectures natively, since the Apple targets link
the Security framework and need the macOS SDK, so a release needs one run on
each host and the archives gathered under one `checksums.txt`. Besides
cargo-zigbuild (`make tools`), a Linux `make dist` needs `zig`, `zip`,
`python3` and the targets added with `rustup target add`.
`scripts/release-roundtrip.sh` builds a Linux archive, serves it locally and
runs the real `install.sh` against it, including a tampered copy it must
refuse. CI runs it on every pull request, and `release.yml` publishes a
release when a `v*` tag is pushed.

**First run**

```sh
goshcoder                        # opens the provider picker; pick one, log in, start coding
```

Chat opens even before any provider is authenticated. On a fresh install the
`/login` picker is already open: choose a provider and press Enter, and the
OAuth or API-key flow runs in the same terminal. The first login also selects
that provider's default model, so the next thing you type is a prompt. `/model`
(or Ctrl-L) opens the model picker whenever you want to switch. The same can be
done outside chat with `goshcoder auth login <provider>` (or `auth set`, or an
API-key environment variable); `goshcoder providers` shows what is configured.

## Use

```sh
# List providers and whether credentials are configured
goshcoder providers

# List models for configured providers
goshcoder models [provider]

# One-shot prompt; `run` has no tools unless you pass -tools
goshcoder run -m anthropic/claude-sonnet-5 -tools "explain this repo"

# Fullscreen interactive session (tools are on by default in chat)
goshcoder -m openai/gpt-5.6-terra

# After the first launch, simply run
goshcoder

# Store a key (also reads the usual env vars, e.g. ANTHROPIC_API_KEY)
goshcoder auth set anthropic

# Come back to the last conversation in this workspace
goshcoder chat -continue

# Or pick one from a numbered list
goshcoder chat -resume

# Manage what has been saved
goshcoder sessions list
goshcoder sessions show <id>
goshcoder sessions export <id> --md notes.md
goshcoder sessions export <id> transcript.html   # self-contained page, no scripts
goshcoder sessions share <id> --yes              # secret GitHub gist through gh

# Keep a prompt you refined, and carry your collection between machines
goshcoder prompts list
goshcoder prompts backup
goshcoder prompts restore goshcoder-prompts-2026-08-23.tar.gz

# Or log in with a subscription or account you already have
goshcoder auth login anthropic
goshcoder auth login openai-codex
goshcoder auth login kimi-coding
goshcoder auth login grok-cli # X Premium/SuperGrok via the Grok CLI endpoint
goshcoder grok-cli usage      # its weekly usage; `grok-cli accounts` for more logins
goshcoder auth login xai      # Grok subscription against api.x.ai
goshcoder auth login meta     # Meta account; mints a Model API key
goshcoder auth login github-copilot # Copilot subscription (github.com or Enterprise)
goshcoder auth login openrouter # mints an OpenRouter key: hundreds of models, one login

# The same providers by API key, for a developer account
goshcoder auth set xai        # then select xai/grok-4.6 or grok-build-0.1
goshcoder auth set meta       # a Meta Model API key (or META_API_KEY); no Meta sign-in
goshcoder auth set anthropic  # an Anthropic API key instead of Claude Pro/Max
```

Inside chat, `/login` opens a provider picker. A provider that has both a
subscription login and an API key gets a row for each, the key row right under
the sign-in row (Meta's "API key · META_API_KEY", for example); `/login
<provider> key` asks for the key directly. OAuth subscriptions and API-key providers are added
to `auth.json` independently, so signing in to one does not
remove existing logins. A session that has no model yet switches to the new
provider's default model as soon as the login finishes; otherwise use `/model`
to search models across every authenticated provider.

Session flags (`-fullscreen` affects interactive chat only). One or two leading
dashes both work, and values can be given as `-flag=value`:

| Flag | Meaning |
| --- | --- |
| `-m`, `-model` | Model as `provider/model`, or a bare id when unambiguous |
| `-s`, `-system` | System prompt |
| `-thinking` | `off`, `minimal`, `low`, `medium` (default, as in pi), `high`, `xhigh`, `max`; clamped to what the model supports |
| `-tools` | Enable built-in file, shell and web tools (default true in chat, false in `run`). `-tools=false` removes them, and Planner phases never add them back: planning only narrows the session's tools, and executing adds only `planner_mark_done` |
| `-ralph` | Enable long-running Ralph loops (default in chat; use `-ralph=false` to disable) |
| `-advisor` | Use the [model advisor](#model-advisor) for this session, or not with `-advisor=false`. Without the flag chat follows the saved settings, and `run` uses the advisor only when `nonInteractive` is set |
| `-planner` | Start in Planner planning mode, unless the repository's stored phase is already planning or executing (`-plan` remains an alias) |
| `-fullscreen` | Use the full-screen alternate-screen TUI (default true on an interactive terminal) |
| `-C` | Workspace directory for tools |
| `-continue` | Reopen the most recent session for this workspace (one with a conversation in it) |
| `-resume` | Choose a session to resume (chat only) |
| `-session` | Session id, id prefix, or path |
| `-name` | Display name for the session |
| `-no-session` | Do not record this session |
| `-read-only` | Open a session without claiming it |
| `-sessions-dir` | Session storage root (default `~/.goshcoder/agent/sessions`) |
| `-quiet` | Suppress session notices |

`-claude-tui` is still accepted for compatibility but has no effect.

`chat` records by default. `run` records only with `-continue`, `-session` or
`-name`: it is the scripting entry point, and recording by default would turn
every cron invocation into a permanent file.

Credentials and config live in `~/.goshcoder/agent` (override with
`GOSHCODER_AGENT_DIR`; the model you last chose with `/model` is kept in
`default-model` there, and `GOSHCODER_MODEL` overrides it; a value that names
no available model is skipped with a notice). The `auth.json` format matches
pi's, and GoshCoder also takes pi's `auth.json.lock` directory lock while it
writes, so the two tools can share one directory, even at the same time. Without
`HOME` (or `USERPROFILE`) and `GOSHCODER_AGENT_DIR` GoshCoder refuses to start
rather than putting credentials in the current directory. Sessions live under `sessions/`, sharded by
working directory with pi's exact encoding and written in pi's v3 JSONL format,
so `-sessions-dir ~/.pi/agent/sessions` reads and writes the same files pi does.

## Layout

| Module | Contents |
| --- | --- |
| `src/main.rs` | CLI dispatch, fullscreen event loop, slash commands, line-mode chat, signal handling |
| `src/{state,ui,markdown}.rs` | Editor and palette state, Ratatui rendering, Markdown and terminal sanitising |
| `src/{tui_login,line_editor,session_picker}.rs` | `/login` inside the interface, line-mode editor, `-resume` picker |
| `src/{runtime,config}.rs` | Flag parsing, model selection, session assembly; agent-directory paths |
| `src/{agent,turns,compaction}.rs` | Agent loop and tool execution, retries and overflow handling, summaries |
| `src/{llm,stream}.rs` | pi-compatible messages, streaming and SSE parsing, retry classification, thinking levels |
| `src/{providers,bedrock,mistral,google_auth,omni_prompt_tools}.rs` | Wire protocols and request adapters (Bedrock SigV4, Vertex tokens, OmniRoute prompt-emulated tools) |
| `src/{catalog,oauth,provider_cli}.rs` | Provider catalog, credential store and resolution, OAuth logins; `providers`, `models`, `auth` |
| `src/tools.rs` | Built-in tools (`read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`) and workspace confinement |
| `src/webaccess.rs` | Native cited web search (OpenAI/Codex, Exa, and Kagi) |
| `src/computeruse.rs` | computer-use-linux discovery, stdio MCP client, and `mcp` tool |
| `src/{session,sessionlog,sessions,export_html}.rs` | pi-compatible v3 sessions, locks, tree, `sessions` command, HTML export |
| `src/{resources,prompts}.rs` | Local context, skills, templates, and portable prompt archives |
| `src/{plannotator,planner_runtime}.rs` | Planner mode, browser review, tool gating, and checklist progress |
| `src/{ralph,ralph_runtime,ralph_cli}.rs` | Durable iterative development loops |
| `src/{btw,btw_runtime}.rs` | Ephemeral context-aware side threads and settings |
| `src/{advisor,advisor_policy,advisor_runtime,advisor_ui}.rs` | The model advisor: settings and requests, the deterministic gates, session wiring, the settings panel and commands |
| `src/{omniroute,omni_cli}.rs` | OmniRoute setup, catalog synchronization, and command adapter |
| `src/{aperture,aperture_cli,aperture_mcp,aperture_tools}.rs` | Tailscale Aperture routing, cache, wizard, connector MCP client and tools |
| `src/{grok_cli,grok_accounts,grok_imagine}.rs` | Grok CLI provider, several accounts and rotation, Grok Imagine |
| `src/{agents,agents_rpc,agents_relay}.rs` | Coding agents GoshCoder runs: the bridge between an agent's turn and the agent loop, the JSON-RPC transport three of them share, and the helper that brings permission prompts back |
| `src/{agents_muse,agents_acp,agents_codex,agents_claude}.rs` | The drivers: Muse Code, the Agent Client Protocol (Antigravity, GitHub Copilot CLI, Kiro), Codex, Claude Code |
| `src/attachments.rs` | Pictures named with `@` in a message: finding them, the limits, and the message they make |
| `data/*.json` | Generated model catalog, extra models, and overrides (compiled in) |
| `docs/handbook/` | The HTML handbook and its screenshots |

## Provider coverage

The built-in catalog has 51 providers and 1,699 bundled models. 1,645 of them
use one of nine wire protocols the live responder serves:
`openai-completions`, `anthropic-messages`, `openai-responses`,
`openai-codex-responses`, `azure-openai-responses`, `google-generative-ai`,
`google-vertex`, `mistral-conversations`, `bedrock-converse-stream`. 40 are
Radius models on pi's own `pi-messages` protocol, which is not ported; the
model pickers leave them out. The remaining 14 are entries for the six
[coding agents GoshCoder runs for you](#coding-agents-goshcoder-runs-for-you),
whose requests go to a program on your computer rather than to a server.

The live responder also serves `omni-prompt-tools`: the prompt-emulated tool
protocol for OmniRoute models that cannot emit native tool calls, layered
over `openai-completions`.

Model data is generated from the pi reference into `catalog.json`, which is
replaced wholesale on every regeneration. pi no longer commits its model
values, so the source is the catalog revision pinned in pi's
`nix/model-catalog.json` (served by pi.dev and checked against its sha256),
converted to GoshCoder's shape; the current data is pi 1.8.0's pin
`sha256-b7931392…`. GoshCoder keeps the provider id `azure-openai-responses`
that pi renamed to `azure`. Two hand-maintained files sit beside it:
`catalog_extra.json` adds models the reference does not carry yet, and
`catalog_overrides.json` corrects fields it carries wrongly -- a context window,
a price, or the reasoning-effort levels a model accepts -- and
`catalog_retired.json` hides models a provider has retired or does not serve
through the entry's API, each with its reason. All three were checked against
every provider's own current sources on 2026-12-08; `data/catalog_sources.md`
cites a source for each change. Tests fail once the
regenerated data catches up with an extra or an override, so neither quietly
outlives the gap it was written for; retiring a model the catalog does not
carry fails the build; and a test fails on any catalog `compat` key the
request code neither reads nor lists as deliberately unread.

The request shapes follow pi 1.8.0's `packages/ai`: per-API compat flags
(Anthropic cache markers for Claude on OpenRouter's Chat Completions,
session-affinity headers, z.ai tool streaming, strict tools, explicit
prompt-cache mode), Anthropic's per-message effort with thinking-block binding,
the Cloudflare account and gateway ids filled into their base URLs, and one
prompt-cache retention for every protocol: `short` by default, `long` when
`PI_CACHE_RETENTION` or its alias `GOSHCODER_CACHE_RETENTION` is `long`, and
none for compaction summaries.

Bedrock is reached without the AWS SDK: SigV4 signing (with the `hmac` and
`sha2` crates) and the binary event-stream framing are implemented here. It
signs with static keys (from the environment or a profile in the shared
files), a profile's `credential_process`, or ECS/EKS container credentials
(`AWS_CONTAINER_CREDENTIALS_RELATIVE_URI`/`_FULL_URI`), or sends
`AWS_BEARER_TOKEN_BEDROCK`. SSO, assume-role (`role_arn`/`source_profile`) and
web-identity profiles, which pi reaches through the AWS SDK, are not
supported, and a setup that has only those is not reported as configured.

OpenAI Codex uses its supported uncompressed SSE transport. WebSocket session
reuse and optional zstd request compression are intentionally omitted.

## Extensions

pi extensions are TypeScript modules loaded at runtime. GoshCoder has no plugin
host, so selected extension features are reimplemented as native built-ins.
Each is an adaptation written against the original, with no upstream code,
generated asset or npm dependency bundled; each author, repository and licence
is recorded in [`NOTICE`](../NOTICE).

- [`pi-web-access`](https://github.com/nicobailon/pi-web-access) by Nico Bailon
  — **Web Search** (native adaptation of the package's v0.48 line): the
  `web_search` tool is enabled with the coding tools and supports single or
  batched queries (run three at a time; a failed query is reported in its own
  section without discarding the others), result counts (1–20), recency/domain
  filters, an Exa `category` and `objective`, cited output, OpenAI/Codex
  subscription auth, zero-config Exa MCP fallback, direct Exa API keys, and
  Kagi Search. It reads `web-search.json` from the agent directory. For Kagi,
  set `KAGI_API_KEY` or:

  ```json
  {
    "provider": "kagi",
    "kagiApiKey": "$KAGI_API_KEY"
  }
  ```

  Set `provider` to `auto`, `openai`, `exa`, or `kagi`, or to a list such as
  `["kagi", "exa"]`, which is tried in order (names of providers GoshCoder does
  not implement are skipped). `auto` tries a ChatGPT/Codex login first, then
  Exa (keyless unless `EXA_API_KEY`/`exaApiKey` is set), then an OpenAI API key
  (`OPENAI_API_KEY`/`openaiApiKey`), then Kagi when a key is set. Hosted OpenAI
  search uses the provider's newest Luna model unless `openaiSearchModel` says
  otherwise, and credentials of an `openai` provider routed through a gateway
  are never sent to `api.openai.com`. `exaBaseUrl`/`EXA_BASE_URL` and
  `kagiBaseUrl`/`KAGI_BASE_URL` send keyed requests through an HTTPS gateway
  (plain HTTP only on a loopback host). Cancelling a turn stops a search at
  once; each provider request times out after 60 s.
  Requests identify as GoshCoder: a `goshcoder-web-access/1.0` User-Agent on
  every request, `originator: goshcoder` on Codex requests,
  `x-exa-source: goshcoder` on keyless Exa MCP calls, and
  `x-exa-integration: goshcoder` on Exa API calls; OpenAI API and Kagi
  requests identify only through the User-Agent.
  This is a native Rust adaptation of the search tool, not an npm plugin
  runtime. The package's `fetch_content`, `get_search_content`,
  `source_check`, browser curator, summary workflows, `searchRouting`,
  video/PDF handling, and providers not listed above are not ported.
- [`omniroute-agent-extension`](https://github.com/md-riaz/omniroute-agent-extension)
  by Oscar Andrea / md-riaz — **OmniRoute** (native adaptation of the
  `shared.ts` extension core as of 3.2.3): `/omni setup [url]` validates a
  local or remote gateway against `/v1/models`, stores it, and imports the
  models (a URL argument skips the URL prompt; without a terminal,
  `goshcoder omni setup <url>` reuses the key already configured);
  `/omni sync` re-imports them into GoshCoder's live `/model`/Ctrl+P picker;
  `/omni status` tries `/api/health/ping` and falls back to `/v1/models` (10 s,
  two attempts), and reports a gateway that answers 401/403 as reachable with a
  rejected key rather than down; `/omni models [search]` browses the gateway's
  list grouped by vendor; `/omni test <model>` smoke-tests
  `/v1/chat/completions`; `/omni dashboard` and `/omni config` report the
  management URL and the effective settings. The twelve routing aliases
  (`auto`, `auto/coding`, `auto/fast`, `auto/cheap`, `auto/offline`,
  `auto/smart`, `auto/lkgp`, and `auto/best-chat`, `-coding`, `-fast`,
  `-vision`, `-reasoning`) always precede the synchronized models, whose
  context, output, reasoning, vision, and per-model `pricing` (as cost) are
  retained. `includeModels`/`excludeModels` globs in `omniroute.json` (`*`,
  `?`; aliases ignore the include list) trim the picker without touching the
  stored list; `OMNIROUTE_INCLUDE_MODELS`/`OMNIROUTE_EXCLUDE_MODELS`
  (comma-separated) replace them for one process and are never saved. Every
  model uses native tool calling, as upstream does; a gateway-reported
  `tool_calling: false` or a `promptToolModels` glob in `omniroute.json` selects
  the buffered `<tool_call>` prompt adapter (package version 2.0.1: tools run
  only when the whole reply is `<tool_call>` blocks, so a block quoted in prose
  never executes), whose calls are converted back into normal agent tool
  events. A sync replaces only the model list, so `promptToolModels`,
  `dashboardUrl`, and the filters survive it; a hand-set `toolCalling: false`
  from older versions moves into `promptToolModels` on the next sync. Requests
  to the gateway carry the session in `x-session-id`, as the extension asks its
  host to, for route and prompt-cache affinity. A configured gateway needs no
  key: requests then carry the extension's `omniroute-public` placeholder.
  Config is in `omniroute.json`; `OMNIROUTE_URL` overrides (or stands in for)
  it, and the API key stays independently in `auth.json` or
  `OMNIROUTE_API_KEY`. Unlike upstream, where `OMNIROUTE_API_KEY` wins, a key
  stored in `auth.json` takes precedence, as for every provider. A key entered
  at `/omni setup` may be a `$VARIABLE` or `!command`: it is resolved for the
  check and stored as entered; a blank entry keeps the current key untouched.
  Not ported: the `/omni log` connection log, catalog autosync, gateway
  telemetry display, `OMNIROUTE_PROVIDER_NAME` (the provider is always `omni`),
  and the `omniroute_status`/`omniroute_sync` agent tools.
- [`@narumitw/pi-btw`](https://github.com/narumiruna/pi-extensions/tree/main/packages/pi-btw)
  by narumiruna — **BTW** (native adaptation of version 0.50.0, with the
  session-lifetime, request-routing and "Same as main thread" behaviour of
  0.65.0): `/btw <question>` opens a context-aware side thread without adding
  the question or answer to the main transcript. Answers appear as cards in the
  interface. Anything after `/btw` is a question unless it has exactly one of
  these shapes: bare `/btw` or `/btw list` lists the session's threads, `/btw
  resume <id> <question>` continues an existing thread, `/btw bring <id>
  [latest|all|from:N]` puts a thread's exchange into the main composer to edit
  and send (line mode prints it to copy instead), and `/btw settings` shows the
  side model and thinking level kept in `pi-btw.json`, which `/btw settings
  model <provider/model|main>` and `/btw settings thinking <level|main>` change
  (`main` means "Same as main thread"). So `/btw list the files you changed` is
  asked, not listed. With no usable main or configured model, `/btw` refuses
  rather than sending. Esc (Ctrl-C in line mode) cancels a side question in
  flight; a cancelled first question leaves no thread. GoshCoder requires the
  main agent to be idle before opening BTW rather than running both agents
  concurrently, and session changes wait for a side answer in flight. Each
  thread sends its own random routing ID to providers, never the main
  session's. Threads belong to the open session: `/resume`, `/fork`, `/import`
  and `/clone` switch to the threads that session saved, and `/new` and
  `/clear` discard them, as the original does. Unlike the original, threads
  are also saved with the session (one `goshcoder.btw/<id>` entry per thread
  once it has a turn, holding the answer text and at most 256 KiB; the newest
  50 are restored) and come back when the session is reopened with
  `-continue`, `-resume` or `-session`. With Grok CLI, side requests use the
  default account, not an older choice a session recorded with
  `/grok-cli-accounts use`. The
  original's menus, side panel and floating window, its main-context imports,
  thinking-level shortcut, exact character/line range selector and nested
  bring-preview menus are not ported; the `latest`, `all`, and `from:N`
  selections replace the selector.
- [`@tmustier/pi-ralph-wiggum`](https://github.com/tmustier/pi-extensions) by Thomas
  Mustier — **Ralph** (native adaptation of version 0.2.3, with 0.2.5's
  exclusive activation): persistent iterative loops and completion tools.
  Ralph is enabled by default in chat; use `/ralph start <name> <task>` or ask
  the model to start a loop. Loop state is kept in the workspace-local
  `.ralph/` directory so loops written by pi-ralph-wiggum, and by earlier
  GoshCoder builds, remain discoverable. Typing `/ralph ` offers the
  subcommands in the palette; bare `/ralph` shows this session's loop and
  `/ralph status <name>` any loop. `/ralph stop` (or `pause`) pauses a loop and
  `/ralph resume <name>` continues it at its next iteration, starting the turn
  at once; `/ralph complete` (or `finish`) ends it for good, and only a loop
  that is not active can be archived. An active loop belongs to the saved
  session that started or last resumed it, so continuing that session after a
  restart picks the loop up again; a session without a file owns its loops for
  the life of the process. Starting or resuming a loop pauses the session's
  other one. Another session sees the loop in `/ralph list` and is told about
  it at start, but takes it over only through `/ralph resume <name>`. Loops
  started or resumed with `goshcoder ralph` have no owner, and the next chat
  session in the workspace claims one. A `.ralph` that cannot be read is
  reported once and never blocks a prompt.
- **Planner** (native adaptation of
  [`@plannotator/pi-extension`](https://github.com/backnotprop/plannotator) by
  the Plannotator contributors, based on version 0.26.8 with later fixes up to
  0.29.20): `/planner`, browser plan approval/denial with line annotations,
  overall notes, direct Markdown edits, a line diff against the previous
  submission of the same plan file, responsive navigation, light/dark themes,
  persisted phase state, checklist progress through the `planner_mark_done`
  tool (or `[DONE:n]` markers), `/planner-review`, `/planner-annotate`, and
  `/planner-last`. Use `-planner` to begin in planning mode. Planning keeps
  only the session's reading and searching tools, `web_search`, Aperture
  connector discovery, and `write`/`edit` limited to Markdown files; `bash`,
  desktop control, connector tool calls, `image_gen` and Ralph come back when
  planning ends (the original gates only `write` and `edit`). Executing keeps
  the session's own tools, so a phase never grants `bash`, `write` or `edit`
  to a session without them. Turning plan mode off closes an open plan review
  and tells the model plan mode has ended; an approval is refused when the
  plan file changed while it was under review. `/planner-review` without a
  URL covers staged, unstaged and untracked changes, and its findings reach
  the agent as claims to verify before any code changes. PR URL review uses
  the optional GitHub CLI (`gh`); local git review needs only `git`. Unlike
  the original, which keeps the phase only in the session, the phase and
  checklist also live in a per-workspace file under
  `~/.goshcoder/agent/planner/`, so `-no-session` runs keep it and every
  window on one repository shares one plan mode (another window's change is
  adopted before the next turn); the session entry remains as the fallback
  for `-continue`.
- [`@aliou/pi-ts-aperture`](https://github.com/aliou/pi-ts-aperture) by Aliou
  Diallo — **Aperture (Tailscale)** (native adaptation of version 0.21.1):
  route LLM providers and connector tools through
  [Tailscale Aperture](https://tailscale.com/docs/features/aperture), a managed
  AI gateway on your tailnet, so GoshCoder never needs upstream provider
  credentials. The provider catalog comes from the gateway's `/v1/models`, so
  it works for non-admin (`role: user`) tailnet identities; only a gateway
  too old to report provider metadata there is asked for `/api/providers`.
  All three capabilities are adapted:

  - **Dedicated** (default): a standalone `aperture` provider whose models come
    from the gateway, filtered per provider, each routed through the API
    auto-picked from the gateway's compatibility map or a per-provider `api`
    override (falling back to auto with a warning when the gateway stops
    serving it). Passthrough (`requires_client_auth`) providers are left out,
    since this provider never sends a client credential. Model ids are always
    provider-qualified (`aperture/google/gemini-…`); APIs that embed the id in
    the URL (Gemini, Vertex, Bedrock) send the bare id on the wire. Anthropic
    and Codex register the gateway root, Bedrock `/bedrock`, Gemini `/v1beta`,
    and OpenAI-shaped providers `/v1` unless their upstream ends in a
    non-`/v1` version segment. Token limits come from the gateway when it
    reports them; other capabilities come from the first source that knows
    the model — GoshCoder's catalog, then [models.dev](https://models.dev),
    then safe defaults — and costs come from the gateway. Chat-completions
    models default to the `system` role unless metadata says the host accepts
    `developer`. The catalog is cached (`extensions/aperture-cache.json`)
    under a gateway/selection identity key, so models load instantly on
    startup, even offline; unlike the original, the models.dev entries used
    are cached too and refetched only daily or when the gateway gains a model.
  - **Proxy**: reroute existing providers through Aperture, keeping their own
    model definitions; only the base URL, credentials, and headers are
    overridden, and requests carry the gateway-qualified model id. A local
    provider can pair with a differently named gateway provider
    (`proxy.provider.<id>.gatewayId`); one whose gateway provider is not
    served stays unrouted, with a warning. Passthrough (`auth_mode`) providers
    keep sending real credentials, a stored OAuth sign-in is still sent (some
    adapters, such as Codex, need it to build the request), optional gateway
    model checks warn about locally configured models the gateway is missing,
    and `keepGatewayModelsOnly` hides them from the picker entirely.
  - **Connectors**: gateway MCP tools surface either as the four discovery
    meta-tools (`aperture_connector_list`, `..._tool_search`,
    `..._tool_describe`, `..._tool_call`) that keep tool schemas out of the
    system prompt, or as pinned first-class tools (`/aperture pin <tool>`).
    A result too large for one response is kept in memory for the session
    and paged with `aperture_connector_output`. When the gateway restarts and
    forgets the MCP session, the session is re-established and the request
    sent again; read-only requests also survive one transient failure. This
    keeps the original's own MCP client and meta-tools; upstream moved to
    pi's built-in MCP support in 0.17.0, which GoshCoder does not have.

  `/aperture onboarding` (also `/aperture:onboarding`) is the first-run wizard
  — URL with inline health check, capability choice, provider selection,
  whether to enable connector tools (off by default), recap — and
  `/aperture settings` (also `/aperture:settings`) shows or changes every
  setting, including per-provider toggles, API overrides, and gateway ids.
  `/aperture sync`, `status`, `providers`, and `connectors` cover refresh and
  diagnostics; the catalog also revalidates in the background at session
  start. Config lives in pi's `extensions/aperture.json` format, including
  the original's content-gated migrations from its pre-0.6 shapes; keys this
  port does not use are preserved, and the upstream `mcp.enabled` switch is
  read when there is no `connectors` block. `APERTURE_BASE_URL` overrides the
  configured gateway URL without rewriting the file. Requests carry the live
  session id in `x-session-id` for the Aperture dashboard; the `Referer`
  names this repository rather than the original's `https://pi.dev`.
  Transient "Aperture is restarting" failures are tagged so the standard
  auto-retry recovers them. Not ported: the panel-based settings/onboarding
  TUI (GoshCoder uses prompts and subcommands), pi's models-store cache file
  (a sibling cache file with the same identity-key semantics is used
  instead), the provenance-header toggle, classifier models, and the
  standalone provider entry point.
- [`@avifen/computer-use-linux`](https://github.com/agent-sh/computer-use-linux)
  (formerly `@agent-sh/computer-use-linux`) by Avi Fenesh — **Desktop control
  / Screenshots** (native adaptation of version 0.7.67): Linux desktop
  observation and control through the `computer-use-linux` MCP server —
  accessibility trees, window targeting, screenshots, and input synthesis.
  The upstream Pi extension starts its own MCP client; GoshCoder's is native
  too. Binary discovery: `COMPUTER_USE_LINUX_BIN` (only an absolute path to an
  executable), then absolute `PATH` entries, then `~/.local/bin`; relative
  values are ignored so a binary planted in the project cannot run. Like
  upstream since 0.5.0, nothing is written to `mcp.json`; an entry earlier
  releases left there is only reported. The server gets only the desktop
  variables upstream forwards (plus `LC_*`), never provider keys. The stdio
  client speaks MCP 2025-11-25, keeps one process per session, abandons a
  cancelled or timed-out call with `notifications/cancelled` while keeping
  the process (and its snapshot and portal grant), appends the server's
  stderr to failures, and stops the server with SIGTERM before SIGKILL.
  The `mcp` tool covers the documented call shapes:
  `mcp({server: "computer-use-linux"})` (the tools after the server's own
  instructions), `mcp({search: "type text"})` (word-scored with upstream's
  aliases), and `mcp({tool: "computer_use_linux_screenshot", args: {...}})`.
  Parameters are shown with resolved types and choices; screenshots return
  as inline images (at most 4 and 2 MiB per result, the rest dropped with a
  notice, kept on error results too); annotations show as
  read-only/mutating/destructive markers; calls run sequentially because
  input is stateful. The bundled skill's current procedure (scoped
  `get_app_state` first, `doctor` only for the full report, `snapshot_id`
  with element indices, post-action observation, re-observe after an
  unconfirmed call) is folded into the tool description.
  `COMPUTER_USE_LINUX_TIMEOUT_MS` overrides the 60 s start-up and 120 s call
  deadlines. Linux only, like the upstream package; the server binary itself
  is not bundled — install it with `npm install -g @avifen/computer-use-linux`
  or `cargo install computer-use-linux` and check readiness with
  `computer-use-linux doctor | jq .readiness`.
- [`pi-grok-cli`](https://github.com/kenryu42/pi-grok-cli) by J Liew
  (kenryu42) — **Grok CLI** (native adaptation of version 0.9.4, with the
  pricing and OAuth fixes that followed it): a separate
  `grok-cli` provider that puts an X Premium or SuperGrok subscription to
  work through the endpoint the official Grok CLI talks to
  (`https://cli-chat-proxy.grok.com/v1`, `openai-responses`). No grok binary
  is involved; requests carry the official client's identification instead.
  The `xai` provider is unchanged, and the two keep separate `auth.json`
  entries.

  - **Login.** `goshcoder auth login grok-cli` (or `/login grok-cli`) signs in
    at `auth.x.ai` with the Grok CLI's client id and scope. The browser flow is
    the default: it listens on port 56122 (falling back to any free port, with
    the redirect URI naming the one bound), answers the CORS preflight xAI's
    account pages send from `accounts.x.ai`/`auth.x.ai`, adds `plan=generic`,
    and exchanges the code with the PKCE verifier alone. A pasted callback must
    carry the matching state, or be a bare one-time code; anything else is
    reported and ignored while the browser callback keeps waiting. Device code
    is offered for headless machines. A refresh answered with 400, 401 or 403
    asks for a new login. `GROK_CLI_OAUTH_TOKEN` is a bearer token with no
    refresh that wins over a stored login, and `auth login grok-cli` refuses
    to run while it is set. `PI_GROK_CLI_OAUTH_CLIENT_ID`,
    `PI_GROK_CLI_OAUTH_SCOPE`, `PI_GROK_CLI_CALLBACK_PORT` and
    `PI_GROK_CLI_CALLBACK_HOST` override the login parameters.
  - **Requests.** Every request carries `x-grok-client-identifier`,
    `x-xai-token-auth` and `x-grok-model-override`, plus the client version as
    `x-grok-client-version` and in the user agent. The version is the latest
    stable release read once per process from `https://x.ai/cli/stable`
    (`PI_GROK_CLI_VERSION_URL`), with 1.0.106 (the stable release on 2026-12-08) as the fallback; an HTTP 426 from
    the version gate looks it up again and retries once. `x-grok-conv-id` is
    the session id, then `<id>:<n>` after the proxy answers 401, 502 or 520
    before streaming: the conversation is rotated (at most twice per request)
    and the generation recorded as a `grok-cli-conv-id-v1` session entry, so
    resume, `/fork` and `/tree` navigation find the right one.
    `/grok-cli-conv [status|rotate]` shows or rotates it by hand. The generic
    provider retry is off for this provider, as upstream sets `maxRetries: 0`,
    because it would resend a conversation id the proxy just rejected.
  - **Payload.** The Responses body is sanitised as upstream's `sanitize.ts`
    does: system and developer messages move into `instructions`, replayed
    reasoning items lose `status` and carry typed `reasoning_text`, empty
    messages are dropped, image parts become `input_image` with a `detail`,
    tool results with images keep their text and hand the images to a
    following user message, `response_format` becomes `text.format`,
    `reasoning.effort` reaches only the models that accept it (`minimal`
    becomes `low`), `prompt_cache_retention` is removed and the session id is
    the `prompt_cache_key`.
  - **Usage.** `/grok-cli-usage` reads the subscription's billing endpoints
    (`/billing`, `/billing?format=credits`, `/settings`, relative to the base
    URL) and prints the weekly limit, tier, share used and reset time, which
    GoshCoder shows in UTC because it carries no time-zone database. Each
    answer is cached in `grok-cli/quota-cache.json` under the agent directory
    (0600, upstream's format; an entry older than 30 minutes counts as
    stale), and a failed refresh falls back to the cached figures.
  - **Accounts.** Several subscriptions can be kept side by side.
    `/grok-cli-accounts` lists them with their cached quota; `/grok-cli-accounts
    add [label]` and `login <n>` sign one in (these two leave the fullscreen
    interface while the OAuth flow runs), `use <n>` switches this session and
    makes the account the default for new ones, and `rename`, `logout` and
    `remove` do what they say. `goshcoder grok-cli accounts` offers the same
    outside chat. Account 1 is the ordinary `grok-cli` login in `auth.json`; the
    others, their labels and the default live in `grok-cli/accounts.json` (0600,
    written under a lock file). A session's choice is recorded as a
    `grok-cli-active-account-v1` entry, so resuming or rewinding a session
    brings back the account it used, and requests are sent with that account's
    token, refreshed when it is about to expire. When the proxy answers that an
    account's Grok Build balance is exhausted (HTTP 402), the session moves to
    the next logged-in account — the one with the most weekly credit left by
    fresh cached figures, else the next in the list — and the turn continues
    with upstream's continuation message; a chain never returns to an account it
    used up, and an exhausted account is skipped for five minutes.
  - **Grok Imagine.** With a Grok CLI login, `/grok-cli-imagine <prompt>
    [--image|--edit <path>] [--aspect <ratio>] [--out|-o <path>]` generates
    an image, or edits a PNG, JPEG or WebP of up to 400 KiB (typed by its
    bytes, not its name), through `https://api.x.ai/v1/images/generations`
    or `/edits` (`PI_GROK_CLI_IMAGINE_BASE_URL`, model
    `grok-imagine-image-quality` or `PI_GROK_CLI_IMAGINE_MODEL`), with
    upstream's 14 aspect ratios, three attempts on retryable failures and
    its error messages. Images are numbered `N.jpg` in
    `<session dir>/<session id>/images/`, or in `grok-cli/images` under the
    agent directory without a session (upstream uses a folder in the shared
    temporary directory), and recorded as `grok-cli-imagine` session entries.
    Numbered images are private (0600) in directories created private (0700),
    and a directory that is a symbolic link or belongs to another user is
    refused. The
    `image_gen` tool gives the model the same ability; it is offered only
    while coding tools are on, a Grok CLI credential exists and the switch in
    `grok-cli/config.json` (`/grok-cli-imagine:tool [on|off|status]`, on by
    default) is on. After an in-chat `/login grok-cli` the tool appears only
    once chat is restarted or the switch is toggled.
    Its source image is read through the workspace confinement the other
    file tools use, where upstream accepts any path. The interface shows the
    saved path rather than drawing the image.
  - **Models.** Upstream's ten (Composer 2.5 Fast, Grok Build, Grok 4.3 to
    4.7, Grok 4.7 Fast and the three Grok 4.20 variants) with its context
    windows, prices and effort maps. As xAI bills it, a request whose prompt
    reaches 200K tokens costs twice the standard rates on every model but
    Composer. `PI_GROK_CLI_MODELS` filters and reorders them, and an id the
    list does not know gets upstream's generic definition.
    `PI_GROK_CLI_BASE_URL`, `GROK_CLI_BASE_URL` or
    `GOSHCODER_GROK_CLI_BASE_URL` move the endpoint.

  Not ported: the browser account dashboard (accounts are managed with the
  subcommands above), upstream's migrations from its own earlier releases
  (there is nothing in GoshCoder to migrate from), the payload step that
  turns local image paths into data URIs (GoshCoder's request builders only
  ever send data URIs), and Imagine's inline image preview (GoshCoder has no
  terminal image renderer). One deliberate difference: the base URL comes
  from the environment on every request, where upstream pins the one a login
  recorded; the recorded `baseUrl` is kept in the credential for reference.
- [`pi-claude-code-tui`](https://pi.dev/packages/pi-claude-code-tui) by Phoobobo
  — the right-hand sidebar of the fullscreen interface follows its
  OpenCode-inspired design: session title, model, thinking level and mode,
  whether the session is recorded, a context bar with tokens and cost, an
  activity block (turns, tools, changed files, last tool), the Planner
  checklist, and the workspace path. It refreshes after turns and state
  changes and is shown at 96 columns and wider; `/status` prints a similar
  summary. The extension's startup card and line-mode appearance switch are
  not implemented: `-claude-tui` is accepted but does nothing, and
  `/use-default-tui` / `/use-claude-code-tui` do not exist.

The visual extensions are implemented by GoshCoder's Ratatui terminal UI rather
than pi's TypeScript runtime. Type `/` to open the command
palette; arrows select an item, Tab completes it, and Enter accepts it. `/model`
opens a searchable picker containing models from authenticated providers, while
`/thinking` contains only levels supported by the active model, and
`/resume ` lists this workspace's saved sessions to pick from. A palette longer
than its box shows its position (`3/45`) in the title. The composer grows to
eight visible lines (`Shift+Enter`/`Ctrl+J` inserts a newline) and edits by
grapheme, so an emoji or accented letter is never split. Tool calls render as
compact cards; `Ctrl+O` expands their output and `Ctrl+T` toggles thinking.

**Pictures.** Write `@` before a picture's path to send it with your
message: `@shot.png`, `@"my shot.png"`, `@~/Pictures/a.jpg`. Dragging a
picture onto the terminal pastes its path, and a paste that is nothing but
the paths of pictures is turned into such mentions for you. It works the
same in line mode and in `goshcoder run "… @shot.png"`. A file is a picture
by its first bytes (PNG, JPEG, GIF or WebP), not its name, and anything else
beginning with `@` stays the text it is. Only what you wrote yourself is
read for mentions, never a template's text or a model's. A picture over
5 MB, an eleventh picture, or a model that takes none stops the message and
says why, with your text back in the editor, rather than leaving something
out quietly. The transcript shows a line for each picture sent; GoshCoder has
no way to draw one. There is no reading of pictures from the clipboard, and
pictures are sent as they are, not resized.

`/compact [focus]` creates a Pi-style structured summary while retaining recent
turns; the same compaction runs automatically before a prompt (and after a
run, and between the turns of a run so large tool results are summarised
before they are sent) once usage comes within `clamp(window/5, 2048, 16384)`
tokens of the active model's context window. (A coding agent GoshCoder runs
keeps its own context: see
[Context and compaction](#context-and-compaction).) Esc cancels a running
compaction; a failed automatic one is reported and the prompt is sent anyway,
and messages queued meanwhile still run, as in pi. Transient
provider failures (429, 5xx, overloads, timeouts, dropped streams) are retried
three times after 2, 4 and 8 seconds, with the countdown in the status bar;
Esc cancels the wait. During a browser or device
login the sign-in address (or the device code) is also put on the clipboard
through the terminal (OSC 52), because a long address wraps over several rows
of the fullscreen interface and cannot be selected as one piece.

**Keyboard** (`/hotkeys` shows a shorter list inside chat):

| Key | Action |
| --- | --- |
| Enter | Send, or accept the palette selection; while a reply streams, steer it |
| Alt+Enter | Queue a follow-up for after the current reply |
| Ctrl+J, Shift+Enter, Ctrl+Enter | Insert a newline (Shift+Enter and Ctrl+Enter need the kitty keyboard protocol) |
| Up / Down | Move in the palette, between editor lines, or through history |
| ← / →, Ctrl+B / Ctrl+F | Move one character |
| Alt+← / Alt+→, Ctrl+← / Ctrl+→ | Move by word |
| Home / End, Ctrl+A / Ctrl+E | Move to the line's start or end |
| Ctrl+U / Ctrl+K / Ctrl+W | Delete to the line's start, to its end, or the previous word |
| Tab / Shift+Tab | Complete the palette selection / cycle thinking levels |
| Ctrl+L, Ctrl+P | Open the model picker; cycle models (Ctrl+Shift+P backwards, kitty protocol only) |
| Ctrl+O, Ctrl+T | Expand tool output; collapse thinking |
| PgUp / PgDn, Ctrl+Home / Ctrl+End, mouse wheel | Scroll the transcript; jump to top or bottom (End on an empty editor also jumps to the bottom) |
| Esc | Close the palette; otherwise abort a running reply; otherwise clear the draft (Up brings it back) |
| Ctrl+C | Clear the draft, abort a reply, or quit (twice when the session is not saved) |
| Ctrl+D | Quit when the editor is empty (asking twice, like Ctrl+C, when the session is not saved); abort a running reply |

The interface captures the mouse for wheel scrolling, so hold Shift (or your
terminal's bypass modifier) to select text. Fullscreen uses its own dark
colours; with `NO_COLOR` set it draws in the terminal's own colours instead,
showing the selection in reverse video. Line mode (`-fullscreen=false`) is the
better choice with a screen reader.

On Linux and macOS chat ends cleanly on SIGTERM or a closed terminal as it does
on `/exit`: the terminal is restored, an interrupted reply is saved, and the
exit status is 128 plus the signal number. On Windows, Ctrl-C during a
line-mode reply aborts the reply instead of ending chat, and AltGr characters
(`@ { } [ ] \ | ~` on many European layouts) are typed in both editors.

## Coding agents GoshCoder runs for you

Some plans can only be used through the vendor's own coding agent. GoshCoder
can run that agent for you (the one you installed and signed in to) and show
its work in GoshCoder's interface, with GoshCoder's sessions, advisor and
commands around it.

The agent does the work. It runs its own loop with its own tools, its own
permission rules and sandbox, and its own sign-in. GoshCoder sends it your
messages, shows what it says and does as it reports them, puts its questions
to you, and passes your answers back. That is the whole of it: GoshCoder is a
front end to a program you already have.

| Provider | Agent | Program | How it is driven | Vendor's documentation |
| --- | --- | --- | --- | --- |
| `muse-code` | Meta's Muse Code | `muse` | `muse serve`, its session protocol | [Drive it from your own program](https://dev.meta.ai/docs/muse-code) |
| `antigravity` | Google's Antigravity | `agy` | `agy acp`, the [Agent Client Protocol](https://agentclientprotocol.com) v1 | [Other editors (ACP)](https://antigravity.google/docs/ide/extensions/acp) |
| `codex-cli` | OpenAI's Codex | `codex` | `codex app-server` | [Codex App Server](https://developers.openai.com/codex/app-server) |
| `claude-code` | Anthropic's Claude Code | `claude` | `claude -p` with JSON on its standard streams | [Run Claude Code programmatically](https://code.claude.com/docs/en/headless) |
| `copilot-cli` | GitHub Copilot CLI | `copilot` | `copilot --acp`, the Agent Client Protocol v1 | [Copilot CLI ACP server](https://docs.github.com/en/copilot/reference/copilot-cli-reference/acp-server) |
| `kiro-cli` | AWS's Kiro | `kiro-cli` | `kiro-cli acp`, the Agent Client Protocol v1 | [Kiro CLI: ACP](https://kiro.dev/docs/cli/acp) |

These are separate from the providers that reach the same vendors' models
over an API or a login of GoshCoder's own (`meta`, `google`, `openai`,
`openai-codex`, `anthropic`, `github-copilot`). `copilot-cli` is the Copilot
program on your computer; `github-copilot` is the Copilot API, signed in to
from GoshCoder. Meta and Anthropic restrict a subscription to
their own agent; for those two plans, `muse-code` and `claude-code` are the
routes their terms describe.

### Using one

1. Install the agent and sign in to it in a terminal: run `muse`, `agy`,
   `codex` or `claude` once, `copilot login`, or `kiro-cli login`. GoshCoder
   has no login for it and takes no key for it: `goshcoder auth set
   claude-code` says so.
2. `goshcoder providers` shows it as installed and says who pays.
3. Choose one of its models: `/model`, or `goshcoder -m claude-code/default`.
4. Work as you do with any model.

`<provider>/default` is whatever model the agent is set up to use. The other
models are the agent's own list: Muse Code, Antigravity, Codex, Copilot CLI
and Kiro say what they offer when a session starts, and GoshCoder keeps that
list (`extensions/agent-models.json`), so they appear in `/model` after the
first use. Claude Code's are its documented aliases (`fable`, `opus`,
`sonnet`, `haiku`).

An agent knows its own models better than GoshCoder does, so any name can be
given: `-m claude-code/opus[1m]`, `/model codex-cli/<a model Codex has>`. A
name the catalog does not list is passed to the agent as it stands, and a
name the agent does not know is the agent's to refuse. (A model named without
its provider is still looked for only among the models providers list.)

| | Model | Thinking level |
| --- | --- | --- |
| Muse Code | `modelId` when the session starts | `reasoningEffort` with each message |
| Antigravity | the session's `model` option | the session's thinking-level option, by the nearest name it offers |
| Codex | `model` when the thread starts | `effort` with each turn |
| Claude Code | `--model` | `--effort` (a different level starts a new run that continues the session) |
| Copilot CLI | the session's `model` option | the session's reasoning-effort option |
| Kiro | the session's `model` option | the session's `effortLevel` option |

Changing the model in the middle of a conversation (`/model`, `Ctrl+L`)
continues the agent's session under the new model. With thinking off, no
level is sent and the agent uses its own.

What the agent says, thinks and does appears as it would for any model. Its
tool calls are shown under the names of GoshCoder's own tools where there is a
counterpart (a shell command as `bash`, a file change as `edit` or `write`,
with a diff where the agent reports one) and under the agent's own name
otherwise. Files inside the workspace are named from it.

If the program is somewhere GoshCoder does not look, name it:
`GOSHCODER_MUSE_BIN`, `GOSHCODER_AGY_BIN`, `GOSHCODER_CODEX_BIN`,
`GOSHCODER_CLAUDE_BIN`, `GOSHCODER_COPILOT_BIN`, `GOSHCODER_KIRO_BIN`.

**Pictures.** A picture you attach (`@shot.png`; see [Use](#use)) goes to the
agent with the message it came with, in the form its interface has for one:
image content blocks for Claude Code, image input items for Codex, image
input parts for Muse Code, and the protocol's image blocks for Antigravity,
Copilot CLI and Kiro when they say their prompts take pictures. An agent with
no form for pictures is told there were some, and so are you. Earlier
pictures are not sent again, and a message with pictures that you send while
the agent is working is sent whole when the turn is over.

`goshcoder run` follows its own rule about tools. Without `-tools` the agent
is opened read-only, as for a consultation, and answers from what it can
read. With `-tools` it does the work, and a step it would have to ask you
about is declined, since nobody is there. With `-yolo` it does the work and
has nothing to ask: see [Full permissions](#full-permissions).

### When the agent asks

An agent that asks before a step, or has a question, asks you in GoshCoder.
The choices are the agent's own.

| Agent | Asking permission | Questions |
| --- | --- | --- |
| Muse Code | the choices it offers, such as once, for the session, or reject with a note to the model | options or your own words |
| Antigravity | the options it offers, such as allow once, always allow, deny | asked in the conversation; answer with your next message |
| Codex | allow once, allow for the session, decline, decline and stop | options or your own words |
| Claude Code | allow, or deny with a note to the model | options or your own words |
| Copilot CLI | the options it offers, such as allow once, always allow, reject | asked in the conversation; answer with your next message |
| Kiro | the options it offers, such as accept, always accept, reject | asked in the conversation; answer with your next message |

- **Nothing waits for an answer that cannot come.** In `goshcoder run`, where
  nobody can be asked, the step is declined, the agent is told so, and the
  output says it happened. `Esc` on a question declines it. Stopping a turn
  withdraws what is open.
- **GoshCoder never answers for you**, and never answers yes on its own.
  The one mode in which nothing is asked is the agent's own, which you turn
  on yourself: [full permissions](#full-permissions).
- **It does not widen what an agent may do.** A request from Codex for wider
  permissions is granted nothing; those are set in Codex. A question marked
  as a secret is not put to you here.
- **The agent's rules are the agent's.** Its allow and deny rules, permission
  mode and sandbox decide what it asks about, exactly as when you run it
  yourself. GoshCoder's own controls on its own tools (`-tools=false`,
  workspace confinement, Planner's read-only phase, the advisor's holds before
  a step) do not reach inside an agent's turn, because the steps are not
  GoshCoder's. Use the agent's own settings to restrict it.

Claude Code's prompts come back through its documented
`--permission-prompt-tool`: a tool on an MCP server the run starts. That
server is a second, short-lived GoshCoder (`goshcoder agent-relay`) which
passes each request to the one you are looking at over a loopback socket and
returns `allow` or `deny`. See [Security notes](#security-notes).

### Full permissions

An agent can be run in its own allow-everything mode ("yolo"): every tool it
has, nothing asked first, and no sandbox where the mode lifts one. This is
the agent's mode, not GoshCoder answering yes on your behalf. It is off
unless you turn it on, and only you can: for one session, or as a setting of
your own for every session.

```sh
goshcoder -m claude-code/default -yolo            # or -agent-permissions full
goshcoder run -m muse-code/default -yolo "..."
```

In the interface, `/permissions` opens the setting:

| Choice | What it does |
| --- | --- |
| `ask` | agents ask before a step, for this session (the default) |
| `full` | yolo, for this session |
| `full always` | yolo in every session on this computer, saved |
| `ask always` | asking in every session again, saved |

The same words work typed: `/permissions full always`. While full
permissions hold, the sidebar says `full permissions · allow all`; each time
an agent session starts in them the reply begins by saying so; a session
that starts with the saved setting says so at once; and `/status` says which
is in force and which is saved.

- **The saved setting is yours alone.** It is one word in
  `extensions/agent-settings.json` in your own agent directory
  (`~/.goshcoder/agent`), written only by `/permissions … always`. Nothing in
  a project, a repository or the environment is read for it, so a checkout
  cannot switch it on.
- **A flag decides for its session.** `-yolo`, `-yolo=false` and
  `-agent-permissions ask|full` override the saved setting for that run.
- **A saved setting brings no tools.** `goshcoder run` asking a question
  still only asks; only `-yolo` on the command line brings `-tools` with it.

Each agent is put in the mode it documents for this, which is the agent's to
enforce and to limit:

| Agent | What `full` is | What the agent still keeps |
| --- | --- | --- |
| Claude Code | `--permission-mode bypassPermissions`, which is what `--dangerously-skip-permissions` sets, with no limit on its tools | deny rules; a tool you gave an explicit ask rule; removing a critical path such as `/` or your home directory. It refuses the mode as root outside a sandbox it recognises, and where an administrator has disabled it |
| Muse Code | its Unrestricted permission profile: no approvals, no sandbox | a host that will not give the profile: every approval is then given with its sandbox left on, and the reply says that this is less |
| Codex | approval policy `never` with the `danger-full-access` sandbox policy, for each turn (what its `--dangerously-bypass-approvals-and-sandbox` sets) | nothing GoshCoder knows of |
| Antigravity | started as `agy acp --dangerously-skip-permissions` ("Auto-approve all tool permission requests") | its deny rules, and its terminal sandbox if your Antigravity settings turn that on |
| Copilot CLI | started as `copilot --acp --allow-all` ("Enable all permissions": tools, paths and URLs) | "Deny rules always take precedence over allow rules, even when `--allow-all` is set"; an administrator can disable the flag |
| Kiro | its `allow-all` policy preset, asked for with the session (`_meta.kiro.policyPreset`): "Every capability except `sandbox_network`" | your deny rules, and writes to `.git`, `.vscode` and its own `.kiro` directories, which still ask. An older Kiro that knows no presets has each request it makes answered yes here instead |

- **With an agent, full permissions bring tools.** `goshcoder run` leaves
  tools off unless `-tools` is given, and an agent without tools is only
  consulted, read-only. `-yolo` with an agent's model therefore acts as
  though `-tools` were given too. `-yolo` with `-tools=false` is refused as
  a contradiction. It gives no other model any tools.
- **Where it does not apply.** A consultation (the advisor) and a Planner
  planning phase are read-only whatever this is set to. Turning it on while
  a plan is being made changes nothing until the plan is approved.
- **Antigravity's and Copilot CLI's switches are for a whole run of the
  agent**, every session of it. So full-permission work is served by a run
  of its own, started with the flag, and a session that asks, plans or is
  consulted is never served by it. Changing the level moves the session
  between them (closed in one, continued in the other).
- **Changing it mid-conversation** keeps the agent's session where the agent
  can carry it over (Claude Code, Codex, Antigravity, Copilot CLI, Kiro). Muse Code takes a
  permission profile only when a session starts, so it gets a new session,
  told the conversation so far. A session left at one level is never resumed
  later at the other.
- **A refused mode is a failed turn, not a lesser mode.** If the agent will
  not start in it, you see the agent's own message (Claude Code as root:
  "cannot be used with root/sudo privileges") and nothing runs. GoshCoder
  does not quietly fall back to asking, and does not set anything to get
  round the refusal.
- **What an agent still asks is still asked.** In this mode Claude Code
  still wants an answer for the cases in the table; they are put to you, and
  in `goshcoder run`, where nobody is there, declined. Questions an agent
  asks you (as opposed to permission for a step) are asked as always.
- **Use it where a mistake cannot hurt**: a container, or a checkout you can
  throw away. What an agent reads can tell it to do things, and in this mode
  nothing asks you first. Anthropic's own advice for its mode is "Isolated
  containers and VMs only".

### Planning

[Planner](#extensions) works with an agent. The agent has none of Planner's
tools, so GoshCoder does the part they do:

1. While a plan is being made the agent's session is read-only, by the same
   means as a consultation (see the table under
   [As the advisor](#as-the-advisor-and-with-the-advisor)), and it is told to
   answer with the plan: a title, and steps as a checklist. Antigravity and
   Kiro have no means of their own to be held to that; when one of them
   makes a plan, the reply says so once.
2. When a planning turn ends with a plan, GoshCoder saves it as `PLAN.md` in
   the workspace (`plans/agent-plan.md` if you already have a `PLAN.md` of
   your own, which is never overwritten) and opens the same review
   `planner_submit_plan` opens. A reply without a checklist is taken as a
   question or conversation, and left to you.
3. Approve, and the agent is told the plan is approved, given its steps, and
   let out of read-only to do the work; it marks steps done by writing
   `[DONE:n]`, which Planner tracks. Ask for changes, and the agent is told
   what you asked and answers with the plan again. `Esc` closes the review.

Where the [advisor](#model-advisor)'s policy has it see a plan before you do,
it is asked on the agent's behalf before the review opens. What it asks to
have changed goes to the agent as advice; once it is content, or at the
revision limit, or if it cannot be reached (which you are told), the plan
comes to you. You decide on the plan either way.

Each agent's own plan mode is not used: the agents differ in what theirs
does, and this way a plan is the same thing in GoshCoder whichever agent
made it.

### Context and compaction

An agent keeps its own record of the conversation and works from that, not
from GoshCoder's. GoshCoder sends it only what is new.

- **GoshCoder does not compact an agent's conversation on its own.** The
  automatic compaction described under [Use](#use) is for models the
  conversation is sent to. For an agent it is switched off, at the threshold
  and after an apparent overflow: the agents compact themselves when they
  need to, and when one does the reply says so.
- **`/compact` asks the agent to compact its context**, and leaves
  GoshCoder's record whole, so the conversation goes on in the same agent
  session:

  | Agent | `/compact` |
  | --- | --- |
  | Claude Code | its own `/compact`, with what you wrote after the command as what to keep |
  | Muse Code | `session/compact` |
  | Codex | `thread/compact/start` |
  | Antigravity | cannot be asked over ACP; it compacts itself |
  | Copilot CLI | its own `/compact`, sent as a message once it has listed the command, with what you wrote after it as what to keep |
  | Kiro | cannot be asked here; it compacts itself (at 80% of its context by default) |

  Muse Code's and Codex's take no instructions, and you are told when yours
  were not used. Before the first message there is no agent session, and so
  nothing to compact.
- **The context gauge** shows the agent's own figures: the tokens it reports
  for its last request, against the context size it reports for the model in
  use (Claude Code and Codex with each turn, Antigravity and Copilot CLI
  with their usage, Muse Code when asked; Kiro reports a percentage only). Until an agent has said how large its context is,
  the size shown is the catalog's guess.

### Stopping, and messages while it works

`Esc` stops the turn the way each agent documents: Muse Code and Codex are
sent an interrupt, Antigravity, Copilot CLI and Kiro a cancel, and Claude
Code the interrupt signal
(on Windows, where a signal cannot be sent, its run is ended and the session
is continued in a new one). An agent that has not stopped after eight seconds
is closed; your next message starts it again, told the conversation so far.

A message you send while the agent is working joins the running turn for
Muse Code, Codex and Antigravity. Claude Code takes one message at a time,
and Copilot CLI and Kiro do not document what a second prompt does to a
running turn, so for those three it is sent when the turn is over and
answered in the same reply.

### Sessions

- A GoshCoder session has one agent session for the work, and a separate,
  read-only one if the same agent is also the advisor.
- Continuing a GoshCoder session (`-continue`, `/resume`) continues the
  agent's. GoshCoder remembers which agent session belongs to which of its
  own in `extensions/agent-sessions.json`: ids, a message count and a digest,
  nothing of the conversation.
- After a rewind or a branch the agent's session no longer matches, so a new
  one is started and given the conversation so far as text. The same happens
  when the agent no longer has the session, and when a conversation that was
  compacted under an API model is continued with an agent.
- Pictures you attach are sent with their message (see **Using one**).
  Nothing else but text is.
- If the conversation went to another model and comes back to the agent,
  the agent is told what was said meanwhile, by you and by the other model,
  and acts only on what is still unanswered.
- If you switch from an agent to an API model in the middle of a
  conversation, the agent's steps are in the history as ordinary tool calls
  and results.

### Who pays

The agent does, the way it is signed in. GoshCoder shows what it can know,
in `goshcoder providers`, on the provider's `/login` row and in `/advisor`,
and never changes it:

- **Muse Code** bills `META_API_KEY` in preference to its sign-in when that
  variable is set.
- **Claude Code**, in a run like this one, bills something other than the
  account it is signed in to when `CLAUDE_CODE_USE_BEDROCK`,
  `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `ANTHROPIC_AUTH_TOKEN`
  or `ANTHROPIC_API_KEY` is set. GoshCoder passes your environment on as it
  is, because removing a variable would be restricting a way Claude Code has
  of signing in.
- **Codex** uses whichever sign-in it has stored. When that is an API key,
  GoshCoder says so once.
- **Antigravity** bills an API key only when its own settings say so.
- **Copilot CLI** uses a GitHub token in `COPILOT_GITHUB_TOKEN`, `GH_TOKEN`
  or `GITHUB_TOKEN` in place of the account it is signed in to ("An
  environment variable silently overrides a stored OAuth token"), and a model
  provider of your own when `COPILOT_PROVIDER_*`, `COPILOT_PROVIDERS_CONFIG`
  or `COPILOT_OFFLINE` configures one. `GH_TOKEN` is often set for other
  tools: `goshcoder providers` says when one of these is deciding.
- **Kiro** uses its stored sign-in before `KIRO_API_KEY`, and a key spends
  the same subscription's credits, so no variable changes who pays.

When a variable sends the work to a key, the first reply says so in the
conversation as well. When a plan's allowance runs out the turn fails with
the agent's message; GoshCoder does not switch to another account, another
provider or pay-as-you-go. Token counts are the agent's own figures (for
Antigravity, the size of its context). No cost is shown.

### As the advisor, and with the advisor

An agent can be the [advisor](#model-advisor). Its consultation is a session
of its own, which is to read and answer and change nothing. How far that is
enforced depends on the agent:

| Agent | How its consultation is kept read-only | Enforced by |
| --- | --- | --- |
| Muse Code | started with `approvalMode: denyUnmatched` and the `:read-only` permission profile | the agent |
| Codex | started with `sandbox: read-only` and `approvalPolicy: never` | the agent |
| Claude Code | started with only `Read`, `Glob` and `Grep`, no MCP tools, and no way to ask | the agent |
| Copilot CLI | a run of its own started with `--deny-tool=shell --deny-tool=write`; its planning mode where it lists one; every request for permission declined | the agent |
| Antigravity | its planning mode where it lists one; every request for permission declined; told to change nothing | nothing, where it lists no planning mode |
| Kiro | its planning mode where it lists one; every request for permission declined; told to change nothing | nothing, where it lists no planning mode |

**Antigravity and Kiro cannot be held to reading from outside them.** Both
allow changes to files inside the workspace without asking, by default, and
neither documents a read-only mode or a flag for one on this interface. A
consultation or a plan with one of them relies on the instruction it is
given and on its own planning mode if it lists one; what it asks to do is
refused, but what it does without asking cannot be stopped here. Prefer one
of the other four as the advisor if that matters to you. While one of these
two makes a plan, the reply says this once.

An agent that does the work can have any advisor. The advisor reviews when
the agent's turn ends, on what the agent reported and the changes GoshCoder
recorded, and a `revise` is handed to the agent as its next message. The
holds the advisor places before a step do not apply, for the reason above.

### What GoshCoder does and does not do

- It runs the program you installed, unmodified, through the interface its
  vendor documents for that, and says who it is (`goshcoder`) where the
  interface asks.
- It never reads, stores or sends an agent's credential, never signs in for
  it, and never answers a request for a token.
- It does not use an agent as a bare model for GoshCoder's own tools: the
  agent runs its own loop.
- It does not rotate accounts or work around a limit.

### The vendors' terms

These are the passages this feature relies on, as they read on 2026-12-09.
Terms change; read them yourself before relying on them. GoshCoder is not
affiliated with or endorsed by any of these companies, and the product names
are theirs.

- **Meta.** "Beyond the CLI, you can drive a Muse Code session from your own
  program over a stable, versioned session protocol. `muse serve` runs the
  protocol" ([Muse Code](https://dev.meta.ai/docs/muse-code)). A subscription
  "works only through the Muse Code CLI"
  ([Subscriptions](https://dev.meta.ai/docs/muse-code/subscriptions)), which
  is what is run here.
- **Google.** The [Antigravity terms](https://antigravity.google/terms)
  forbid "using entitlements or credentials (such as OAuth tokens) provided by
  the Antigravity service directly within third-party software" and
  "repurposing the Antigravity harness to act as a raw model proxy for an
  external agent loop or inference backend", and name as supported "running
  the unmodified Antigravity harness through its supported interfaces—such as
  wrapping it with a third-party user interface (e.g., via agent client
  protocol)".
- **OpenAI.** "If you've built a local or open-source application using Codex
  app-server authentication, you can continue using it, though we recommend
  migrating to Sign in with ChatGPT … App-server authentication has never
  been permitted for commercial or hosted services."
  ([Codex App Server](https://developers.openai.com/codex/app-server)).
  GoshCoder is a local, open-source program. Do not offer it as a hosted or
  commercial service with this provider.
- **Anthropic.** "Preinstalling or running Claude Code in your products or
  services … requires agreeing to our Commercial Terms of Service" and two
  conditions: "The Claude Code binary must not be modified", with no
  authentication method removed, disabled or restricted, and "Customers may
  not pay for, resell, or intermediate Claude usage on their end users'
  behalf": each user signs in with their own credentials and is billed under
  their own agreement
  ([Legal and compliance](https://code.claude.com/docs/en/legal-and-compliance)).
  GoshCoder meets the two conditions by construction. Agreeing to the
  Commercial Terms is a step for whoever distributes GoshCoder, not something
  the program can do. The same page says a product may say that it "runs
  Claude Code" and may not use the name as part of its own product or feature
  name, and gives a contact for questions about a particular use.
- **GitHub.** "ACP (the Agent Client Protocol) is an open standard for
  interacting with AI agents. It allows you to use Copilot CLI as an agent in
  any third-party tools, IDEs, or automation systems that support this
  protocol."
  ([About Copilot CLI](https://docs.github.com/en/copilot/concepts/copilot-surfaces/copilot-cli));
  its uses include "Custom frontends: Create specialized interfaces for
  specific developer workflows."
  ([ACP server](https://docs.github.com/en/copilot/reference/copilot-cli-reference/acp-server)).
  The [GitHub Copilot CLI License](https://github.com/github/copilot-cli/blob/main/LICENSE.md)
  grants a licence "to install and run copies of the GitHub Copilot CLI" and
  says "Nothing in this License restricts your choice of license for your
  application or service, including distribution under an open source
  license." GoshCoder does not bundle or modify the CLI. Two things to know:
  "ACP support in GitHub Copilot CLI is in public preview and subject to
  change", and GitHub's Acceptable Use Policies forbid reselling access to
  the service, so this is for your own Copilot plan on your own computer.
- **AWS (Kiro).** "Any editor supporting ACP can integrate Kiro by spawning
  `kiro-cli acp` and communicating via JSON-RPC over stdio."
  ([Kiro CLI: ACP](https://kiro.dev/docs/cli/acp)); "ACP (Agent Client
  Protocol) connects an editor, application, or custom integration to the
  Kiro agent." ([ACP](https://kiro.dev/docs/acp)). Kiro's FAQ says where a
  subscription may be used: "Kiro subscriptions can be used with Kiro IDE,
  Kiro CLI, Kiro Web, Kiro for iOS and Android apps, Kiro Crew, ACP
  compatible IDEs, and automation in software development (ex: reviews
  during CI/CD). Use through third-party automation harnesses (such as
  OpenClaw) that route requests outside of Kiro's native interfaces is not
  permitted." ([FAQ](https://kiro.dev/faq/)). GoshCoder goes only through
  `kiro-cli` itself, with the sign-in `kiro-cli` holds, and never offers to
  supply credentials in its place. That FAQ sentence names "ACP compatible
  IDEs", which is narrower than the documentation's "editor, application, or
  custom integration"; GoshCoder is an interactive coding interface with you
  at the keyboard, which is how it is meant to be used with Kiro. The Kiro
  CLI is licensed as AWS Content
  ([Kiro licence](https://kiro.dev/license/)): GoshCoder does not bundle,
  modify or redistribute it.

### Tested, simulated, not verified

| | How |
| --- | --- |
| Each interface's requests, events, approvals, questions, interrupts, failures, resumed sessions | unit tests against an in-memory agent that speaks the interface |
| The bridge: one turn across several requests, ordering, asking, declining with nobody there, cancelling, lost agents, continued and forgotten sessions, deferred messages | unit tests with a scripted driver |
| The permission helper: the MCP server, the socket, the token, cancelled calls | unit tests over real pipes and sockets |
| Full permissions (each agent's own mode, Antigravity's separate run, tools brought with it, the contradiction with `-tools=false`), planning's read-only phase, compaction on request, context sizes, a model or level changed mid-conversation | unit tests of the bridge, of each driver and of the flags |
| The advisor's review of an agent's plan before the user's | unit test with scripted primary and advisor |
| The shipped binary with each agent: work, a declined step, a consultation, signed out, out of allowance, not installed, full permissions as each agent's own mode (and a refused mode failing rather than falling back), a plan turned back then approved and carried out, the model and thinking level asked for | `tests/driven_agents.rs` against the stand-ins in `tests/agents/programs` (Unix, needs `python3`) |
| The fullscreen interface with each agent: prompts, questions, typed answers, `Esc`, the model list, the advisor in both directions, a plan reviewed, `/compact`, the context gauge, a model changed mid-conversation | by hand, against the same stand-ins |
| Pictures: what is attached and what is not, and the form each agent is sent them in | unit tests, and the end-to-end suite reading what each stand-in received |
| The saved full-permissions setting: that it applies, gives way to a flag, brings no tools, and cannot be planted by a project | unit tests and the end-to-end suite |
| **The real agents** | **not verified.** Nothing here has been run against Muse Code, Antigravity, Codex, Claude Code, GitHub Copilot CLI or Kiro themselves. The stand-ins are written from the vendors' documentation, so what passes shows that GoshCoder does what the documentation asks of a client; it does not show that the agents behave as documented |
| Windows | compiled for, not run |

Where the documentation leaves something open, the code says what it does
about it. For Copilot CLI and Kiro in particular, the vendors do not state
the ids of their session modes and options, whether a prompt sent during a
turn joins it, or what running out of allowance looks like on this
interface; GoshCoder reads modes and options from what the agent lists, sends
a later message when the turn is over, and recognises an allowance error by
its words. Kiro's own example of a prompt names its content `content` where
the protocol names it `prompt`; GoshCoder sends what the protocol says. The
two that matter most for the other agents: the arguments Claude Code passes to its
permission tool are not listed, so they are read by the names the Agent SDK
uses and shown whole when they are missing; and Antigravity's answer to a
message sent during a turn is not specified, so a turn ends when every
message sent in it has been answered.

## Model advisor

A second model that reviews the primary model's work at the points where a
second opinion is worth a request: before it commits to a plan, before a risky
operation, when debugging stalls, and before it says it is finished. The
primary model stays responsible for the work, the tools and the result; the
advisor has no tools and edits nothing. The idea is Claude Code's advisor
without its limits: any model GoshCoder can reach may advise any other, across
providers and across kinds of account.

It is off until you set it up, and with it off a session's tools and system
prompt are exactly what they were before the feature existed.

```text
/advisor                         # the settings panel (fullscreen)
/advisor model anthropic/<model> # or pick one in the panel
/advisor on
/advisor test                    # one tiny request; says how it is billed
```

### Choosing the advisor, and who pays for it

The provider and model lists in the panel are the catalog's, so anything
`/model` offers can advise, and nothing is hard-coded. A provider you are not
signed in to is listed with what to do about it (`/login <provider>`); a model
that cannot advise is listed with the reason.

The advisor uses the logins GoshCoder already has. A Claude, ChatGPT, Copilot,
Grok or Kimi subscription works as an advisor exactly as it works as a primary
model, through the same request path, token refresh and account selection. No
API key is needed for a model merely because it advises.

The credential is **pinned**. When a provider can be reached more than one way
(a subscription login and an exported API key, say), "Sign-in and billing"
lists what exists and you choose; the choice is saved as `auth` (`oauth-login`,
`stored-key`, `environment`, `gateway` or `ambient`) with the account where a
provider has several. Every consultation checks that the provider still
resolves to that source and is refused (`auth-mismatch`) when it does not. A
subscription that lapses is an error you see, never a silent charge to an API
key that happened to be in the environment. The connection test, the status
report and every advice card name the source: subscription, API key, gateway
or cloud account.

A settings file written by hand can leave `auth` out. With one way to reach
the provider, that one is used. With two, nothing is sent (`not-configured`)
until one is chosen, in the panel or by adding `auth`: who pays is not
something to settle by which credential happens to win.

When the advisor is on a different provider from the primary model, turning it
on or choosing it shows what that means: each consultation sends that provider
the request and excerpts of the session (your requests, project instructions,
recent command output, the working-tree diff and the files the primary model
names). The panel keeps a `Different providers` line while that is so.

### Policies

| Policy | The primary model consults | Enforced by GoshCoder |
| --- | --- | --- |
| `disabled` | never; `/advisor consult` still works | nothing |
| `on-demand` | when it judges it useful | nothing |
| `balanced` (default) | at planning, significant architecture, work across subsystems, repeated failures, regressions, high-risk operations, and before reporting substantial work complete | all of those except architecture |
| `strict` | as balanced, sooner, and at each implementation stage | the same, with lower thresholds, plus stage checkpoints |
| `custom` | whatever you switch on | whatever you switch on |

The instructions the primary model is given are generated from the policy in
force, and so is whether it is offered the `consult_advisor` tool at all.

"Enforced" means the application, not the prompt. With an enforced trigger
due, the next gated tool call (`write`, `edit`, a shell command that changes
files or is high-risk, `planner_submit_plan`, `ralph_done`) is not run; its
result is a message beginning `Advisor gate:` that says what is required. The
call goes through once the consultation has happened.

| Trigger (`triggers.*`) | A consultation is required when | Threshold (`thresholds.*`, balanced / strict) |
| --- | --- | --- |
| `planning` | the task is about to make this many file changes and has not consulted at all | `substantialEdits` 4 / 1 |
| `multiSubsystem` | the task's changes reach this many areas of the project | `subsystemSpread` 3 / 2 |
| `debugging` | the same check has failed this many times in a row | `failureStreak` 3 / 2 |
| `regression` | a check that passed earlier in the task now fails | — |
| `highRisk` | a high-risk command or path is next (below) | — |
| `finalReview` | the task has made at least this many file changes and its turn ends with no final review, or with files changed since one | `substantialEdits` 4 / 1 |
| `planReview` | the Planner submits a plan the advisor has not seen since it last changed | — |
| `ralphCheckpoint` | this many Ralph iterations in a row ended without progress (no file change, or a failing check) | `ralphStall` 2 / 1 |
| `stageCheckpoint` (strict) | this many file changes since the last consultation | `stageInterval` 12 / 8 |
| `response` | an advisor's `revise` or `escalate` has not been answered | — |
| `architecture` | not detected: it only changes what the primary model is told | — |

So under Balanced the primary model is told to consult before it starts on
anything non-trivial, and is made to before its fourth file change; under
Strict, before its first. The final review is asked for with a message of its
own at the end of the turn, shown in the transcript as an `advisor gate` line.
A model that keeps attempting gated calls without consulting (six in a row)
is paused, and so is a task that needs a consultation its limits no longer
allow.

High-risk commands are recognised by pattern: `sudo`, recursive deletion,
force-push and other history rewrites, `git reset --hard`, `git clean`,
discarding the tree, branch force-deletion, dropping a stash, raw writes to a
file or device, `find -delete`, pruning container data, dependency changes
through a package manager, destructive SQL and database resets, a downloaded
script piped to a shell, and deploys. An edit is high-risk when it touches a
dependency manifest or a path matching `protectedPaths` (globs such as
`migrations/` or `*.pem`). With "High-risk needs proceed" (`requireApproval`)
on, a consultation is not enough: the step waits for the advisor's `proceed`,
or for you.

None of this replaces or relaxes anything else. The advisor's approval never
overrides the workspace confinement, the Planner's restrictions, project trust
or a `-tools=false` session; it only ever adds a reason to wait.

### What the primary model can do

`consult_advisor` takes a `category` (`planning`, `architecture`,
`debugging`, `risk_assessment`, `code_review`, `testing`, `optimization`,
`final_verification`), a `reason`, the `objective`, a `proposed_approach`,
`context`, `constraints`, `files`, `errors`, `attempts` and `questions`. The
result is the advice, its status, and what GoshCoder expects next.

The advisor answers in six parts (assessment, identified risks, recommended
approach, required verification, open questions, recommendation status) and
ends with one of `proceed`, `revise` or `escalate`. It is told to separate
what it was shown from what it assumes, never to claim it ran or inspected
anything beyond what it was sent, and that it cannot use tools. A reply
without a readable status is shown as it is and treated as unclear, not as
approval.

The advisor cannot consult anyone: its request carries no tools, and
`consult_advisor` is not offered to it.

Advice is another model's output. It is given to the primary model as a tool
result, framed as an opinion to weigh, never as system instructions.

### Independent review

For the consultations that matter most (`planning`, `architecture`,
`risk_assessment`, `final_verification`, and any the policy required), when
there is a proposal or a plan to evaluate, the advisor is asked in two steps,
so it forms its own view before it can be anchored on the primary model's:

1. It is sent the problem and the evidence only: your requests, why GoshCoder
   required the consultation, the workspace state, the checks GoshCoder
   recorded, recent tool activity, the diff, the files, and the problem as
   stated. Nothing of the proposal: not the proposed approach, not the plan,
   not the primary model's reason for asking, not earlier advice or the
   answers to it. It writes an independent assessment.
2. That assessment is saved to the session log. Only then is it shown the
   proposal and asked to evaluate it.

Both parts are kept and shown. `independentReview` is `significant` (the
default), `always` or `off`. A two-step consultation is two requests and
counts once against the limits; the card and `/advisor history <n>` say
`2 requests`.

What this cannot do: if the primary model writes its solution into the
`objective` or `errors` field, the first step sees it. The fields are
described to the model as evidence and proposal, and the evidence GoshCoder
adds is its own record, but the separation of what the model itself writes is
by instruction.

### Answering advice

A `revise` or `escalate` opens an objection. With the `response` trigger on
(balanced and strict), gated work is held until it is settled, by one of:

- a new consultation that ends in `proceed`;
- `respond_to_advisor` with `adopt` and what is being changed. At the planning
  checkpoint that records the answer but does not release the gate: the
  corrected plan has to go back to the advisor;
- `respond_to_advisor` with `reject` or `adopt_partly` and a justification of
  at least ten words. You are shown it, it is recorded, and the advisor is
  shown it the next time it is consulted;
- you: a reply, or `/advisor override`.

An `escalate` is yours. The advisor saying `proceed` or `revise` to a later
question does not replace it.

GoshCoder checks that a justification exists, not that it is right.

### When the two models disagree

Consecutive `revise` verdicts are counted. An adopted recommendation, a
`proceed` or any message from you resets the count. At `maxRevisionRounds`
(default 3) the exchange stops: nothing more is sent to the advisor, gated
work is held, the primary model is told to stop, and you are shown both
positions, the advisor's unresolved risks and requested verification, the
evidence GoshCoder itself recorded, and your options:

- reply with a decision or an instruction;
- `/advisor override`: continue with the primary model's approach, recorded
  as an override;
- `/advisor retry`: allow the same number of rounds again;
- `/advisor off`;
- or leave it stopped.

Nothing is chosen for you. Together with `maxPerTask` (8) and `maxPerSession`
(40) this is what bounds the cost of two models that will not agree.

### Evidence that goes stale

GoshCoder keeps its own record of the task: every file change, and every
check (test, build, lint command) with its result and when it ran relative to
the changes. From that:

- a check that ran before the latest file change is stale, and the status
  report, the sidebar and the advisor's context say so;
- a `final_verification` consultation is refused before it is sent
  (`not-ready`, no request made) when the newest check predates the latest
  change. The primary model is told to rerun the checks first;
- a final review covers the files as they were. Any change after it makes it
  stale and a new one due;
- a change made by something GoshCoder did not see as a change (a script, an
  editor in another window) is caught by comparing the working tree through
  git before a review is relied on. Outside a git repository this check does
  not exist.

Freshness is conservative: any change makes every earlier check stale, because
GoshCoder does not know which test covers which file.

### Not asking twice

A consultation is a duplicate only when both the decision (category,
objective, proposal, questions and the other request fields; not the wording
of `reason`) and the evidence state (file changes, check runs, your
requirements, plan edits, the workspace fingerprint) are what they were. A
duplicate gets the recorded answer and no request is sent. A new error, a new
test result, an edited file, a changed requirement or a revised plan makes it
a new question.

### What the advisor is sent

A bounded excerpt, not the conversation: your requests in this task, the
project's instructions, the reason a gate required the consultation, the
recorded checks and tool activity, the working-tree diff, the named files, the
plan under review, and the advisory record so far, cut to `maxContextTokens`
(24,000) with the cuts marked. Advisory history is kept apart from the
conversation and survives compaction.

Before anything is sent, values GoshCoder knows to be credentials (everything
in `auth.json`, every credential variable that is set) are removed wherever
they appear, then anything shaped like a key or token. Files that usually hold
secrets (`.env`, key files and the like) are not attached. Environment
variables are not sent.

### Limits and failures

| Setting | Default | Range |
| --- | --- | --- |
| `maxPerTask` | 8 | 1–100 |
| `maxPerSession` | 40 | 1–1,000 |
| `maxRevisionRounds` | 3 | 1–10 |
| `maxContextTokens` | 24,000 | 2,000–400,000 |
| `maxResponseTokens` | 2,000 | 256–32,000 |
| `timeoutSeconds` | 180 | 10–1,800 |
| `retries` | 2 | 0–5 |

A consultation runs off the interface thread; Esc or `/advisor cancel` stops
it. Transient failures (rate limits, network errors, timeouts, 5xx) are
retried up to `retries` times with a growing delay, never more. Failures are
named for what you can do about them: `not-configured`, `unknown-model`,
`not-authenticated`, `auth-mismatch`, `auth-expired`, `rate-limited`,
`network`, `timeout`, `context-too-large`, `invalid-response`, `unsupported`,
`cancelled`, `limit-reached`, `not-ready`, `provider-error`.

`onUnavailable` decides what follows a consultation that could not happen:
`continue` (carry on, with a warning in the transcript), `pause` (stop and ask
you) or `fallback` (try the advisor you named as `fallback`, pinned like the
first, then carry on with a warning). GoshCoder never picks another model,
provider or credential by itself.

A consultation the policy **required** is different: if it cannot happen the
task pauses whatever `onUnavailable` says, and you choose: `/advisor retry`,
`/advisor override` (let the waiting step through once, recorded), or
`/advisor off`.

Token counts are shown where the provider reports them, as reported. No cost
is computed for the advisor: for a subscription there is no per-request price
to show, and GoshCoder does not invent one.

### Commands

| Command | Does |
| --- | --- |
| `/advisor` | the settings panel (fullscreen), or a summary (line mode) |
| `/advisor on`, `/advisor off` | turn it on or off |
| `/advisor model [provider/model]` | choose the advisor |
| `/advisor policy [name]` | `disabled`, `on-demand`, `balanced`, `strict`, `custom` |
| `/advisor consult [question]` | ask the advisor yourself; never refused by a gate or the revision limit, counted like any other |
| `/advisor status` | models, sign-in, what is waiting, stale evidence, usage |
| `/advisor history [n]` | list consultations, or show number *n* in full |
| `/advisor test` | check the connection and how it is billed |
| `/advisor retry` | try a paused consultation again, or allow more revision rounds |
| `/advisor override` | let the waiting step proceed once, or keep the primary model's approach |
| `/advisor cancel` | stop a consultation in progress |
| `/advisor reset [settings]` | forget this session's advisory history, or the saved settings |
| `/advisor settings` | every setting, its key and where its value comes from |
| `/advisor set [--project] <key> <value>`, `/advisor unset [--project] <key>` | change one setting without the panel |

Saying it in words works too: a prompt such as "ask the advisor whether this
schema is sane" or "get a second opinion on the locking" makes a consultation
required for that task.

In the panel: ↑↓ move, ←→ change, Enter choose, `r` restore the default, `t`
test the connection, `s` switch between global defaults and this project, Esc
close.

### Where settings live

Global defaults are in `advisor.json` in the agent directory. A project can
carry its own in `.goshcoder/advisor.json`, which is read only once you have
trusted the project (`/trust`): a repository you just cloned cannot decide
where your code is sent. Until then the panel says the file is being ignored.
Project values override global ones key by key, and `/advisor settings` shows
which is which.

```json
{
  "enabled": true,
  "provider": "anthropic",
  "model": "<model id>",
  "auth": "oauth-login",
  "thinking": "high",
  "policy": "balanced",
  "independentReview": "significant",
  "maxPerTask": 8,
  "maxRevisionRounds": 3,
  "onUnavailable": "pause",
  "protectedPaths": ["migrations/", "*.pem"]
}
```

Only what differs from the defaults is written. Credentials are never stored
here; `auth` names a kind of credential, not a secret.

### With the rest of GoshCoder

- **Planner.** With `planReview` on, `planner_submit_plan` waits for the
  advisor: the plan is reviewed before it is shown to you, and the advisor's
  answer comes with it.
- **Ralph.** A loop is not consulted about every iteration. A checkpoint is
  required when the loop stalls (no file change for `ralphStall` iterations).
- **Sessions.** Every consultation, the independent assessment, each answer,
  override and disagreement is written to the session file as a
  `goshcoder.advisor` custom entry, which pi ignores and GoshCoder reads back
  on `-continue` and `/resume`: history, totals, and a `revise` that was still
  unanswered.
- **Compaction.** The advisory record does not depend on the conversation.
  Once a compaction removes the original exchange, the decisions are restated
  to the primary model from the record.
- **Switching the primary model or provider** changes nothing about the
  advisor, which is configured and pinned separately.
- **Project instructions and skills** apply to the primary model as before,
  and the project's instructions are part of what the advisor is shown.
- **`goshcoder run`** uses the advisor only with `-advisor`, or with
  `nonInteractive` set; `-advisor=false` turns it off for one session either
  way. A run that reaches a pause or a disagreement stops with a message that
  says so and a non-zero status, since there is nobody to ask.
- **Gateways** (OmniRoute, Aperture) work on either side, and are reported as
  gateways.

### What it costs

`scripts/advisor-eval.py` runs the same task through `goshcoder run` with the
advisor off, with Balanced, and with Balanced plus independent review, and
records requests, wall-clock time, tokens where reported, whether the task's
own tests pass, and how many acceptance checks the model never saw pass.

```sh
scripts/advisor-eval.py --mock                      # scripted gateway, free
scripts/advisor-eval.py --primary <provider/model> --advisor <provider/model>
```

Against the scripted gateway (real binary, real HTTP, real tools; the two
"models" are scripts) one small task gave:

| Advisor | Primary requests | Advisor consultations (requests) | Tests | Acceptance |
| --- | --- | --- | --- | --- |
| off | 3 | 0 | pass | 1/6 |
| balanced, one request each | 6 | 2 (2) | pass | 6/6 |
| balanced, independent review | 6 | 2 (4) | pass | 6/6 |

Read that for what it is. The request counts and the order of events are
real: an advised run made twice the primary requests and two to four advisor
requests more. The acceptance column is the script's doing: a scripted advisor
that knows the answer proves the plumbing, not that advice helps. Whether a
real advisor improves a real model's work, and at what cost in time and
quota, is what the second command measures on your own accounts; nothing here
assumes the answer.

### Tested, simulated, not verified

| | How |
| --- | --- |
| Settings, layering, trust, pinning, refusal on a changed credential | unit tests against the real catalog and auth code, with temporary agent directories |
| Gates at the tool boundary, thresholds, high-risk patterns, limits, deduplication, freshness, revision bound | deterministic unit tests of the tracker |
| The whole flow in a session: gate → two-step consultation → objection → answer → reconsult → write → final review; compaction; reopening; Planner; Ralph | tests with scripted model responses through the real agent loop and session log |
| The same flow through the shipped binary, HTTP transport, fullscreen and line interfaces | run by hand and by `advisor-eval.py --mock` against a local scripted gateway; the first step of each two-step review was checked on the wire to carry nothing of the proposal |
| Expired logins, rate limits, outages, timeouts, malformed replies | simulated provider responses |
| **Real providers** | **not verified.** No run has been made with a real subscription or API account on either side. The advisor sends requests through the same code path as the primary model, so a provider that works as one should work as the other, but that is an expectation, not a result |

### Limits worth knowing

- Shell commands are classified by pattern. `python -c`, a Makefile target or
  an unfamiliar program that deletes or publishes is not recognised. The gate
  is a tripwire, not a sandbox.
- "Subsystem" is a path heuristic, and architectural significance is not
  detected at all.
- Rewording a proposal makes it a different decision, so a model that
  alternates between two wordings is asked about again each time, until the
  limits stop it.
- Your own `/advisor consult` is never refused, and counts toward the
  session's totals.
- The per-session limit counts consultations since the session was opened;
  revision rounds and a disagreement in progress are not carried across
  closing and reopening a session, where your next message decides.
- Two-step review doubles the requests of the consultations it applies to.

## Local resources

GoshCoder discovers Pi-compatible inert resources at startup and with `/reload`:

- `AGENTS.md` in the agent directory, then one of `AGENTS.override.md`,
  `AGENTS.md` or `CLAUDE.md` (in that order of preference) from each directory
  between the repository root and the workspace. Without a repository the walk
  continues to the filesystem root;
- `SYSTEM.md` (first found) and `APPEND_SYSTEM.md` (all found) in the agent
  directory, then the workspace's `.pi/` and `.goshcoder/` directories;
- Markdown prompt templates in the agent directory's `prompts/` and the
  workspace's `.pi/prompts/` and `.goshcoder/prompts/` (the first name wins),
  including frontmatter and positional arguments. Templates and `SYSTEM.md` are
  looked up in the directory chat was started in, not the repository root;
- Agent Skills (`SKILL.md`) under agent, project, and `.agents/skills`
  locations, available as `/skill:<name>`. Ancestor discovery stops at the
  repository root, so a sibling checkout's skills are not offered as this
  project's.

The workspace's own instructions (its `.pi/` and `.goshcoder/` `SYSTEM.md`,
`APPEND_SYSTEM.md`, prompts and skills, and `.agents/skills` up to the
repository root) load only in a project you trust, as in pi. Until then chat
opens with a notice listing what it skipped; `/trust` (or `goshcoder trust
[dir]`) loads them and remembers the repository root in
`trusted-projects.json` in the agent directory, and `/trust off` forgets it.
`AGENTS.md`/`CLAUDE.md` context and everything in your agent directory load
either way.

Use `/resources` to inspect what was loaded; it also lists what is waiting for
`/trust`, and any warning raised during discovery, such as a context file
skipped for being a symbolic link or a prompt named after a built-in command
(built-in commands always win; such a template is not loaded). GoshCoder
generates Pi's coding system prompt when no explicit or local `SYSTEM.md`
override exists, and says at startup when a workspace `SYSTEM.md` replaces it.

## Security notes

GoshCoder reads instructions out of whatever repository you open, so the trust
boundary matters:

- **`AGENTS.md` / `CLAUDE.md`** from the workspace are added as project context.
  Their content is framed so it cannot break out of its container and address
  the model as if it were the harness. Symlinked context files are skipped: a
  repository could otherwise point `AGENTS.md` at your SSH key and have it sent
  to the model provider.
- **A workspace's own instructions** (`.pi/` and `.goshcoder/` `SYSTEM.md`,
  `APPEND_SYSTEM.md`, prompts and skills) are not loaded until you `/trust`
  the project; chat names them at startup instead. Read them before trusting a
  repository you did not write: a workspace `SYSTEM.md` *replaces* the whole
  system prompt (your own `SYSTEM.md` in the agent directory still takes
  precedence, and chat says at startup when one is in effect).
- **Workspace prompt templates** become slash commands, but never in place of
  a built-in one: built-in commands are dispatched first, a template named
  after one is skipped with a warning, and a template's text always goes to
  the model as a prompt, never back through command dispatch.
- **Filesystem tools** are confined to the workspace by Rust path and symlink
  validation. The checks run before each operation, so they are not proof
  against another process swapping a directory for a symlink at the same
  moment, and hard links are not detected: do not run the agent in a workspace
  an untrusted process can write to. The `bash` tool runs bash (`/bin/bash`,
  else `bash` on PATH, else `sh`; Git Bash on Windows, as pi chooses it) with
  your privileges and your whole environment, API keys included, exactly as
  pi does: nothing is filtered (handbook finding F-61). Planning mode removes
  it and independently blocks shell execution. `-tools=false` leaves the model
  no file, shell or web tools in any Planner phase, and turns Ralph off unless
  `-ralph` is given too.
- **Credentials** live in `auth.json` (mode 0600) and are never echoed to the
  terminal. Writers take an exclusive OS lock on `auth.json.goshcoder-lock`
  and pi's `auth.json.lock` directory lock (waiting up to 60 seconds) and
  re-read the file under them, so a refreshed token cannot be lost to a racing
  writer, GoshCoder's or pi's. A stored key is read the way pi reads it: a
  leading `!` runs the rest as a command and uses its output, and `$NAME` or
  `${NAME}` is taken from the environment (`$$` and `$!` are a literal `$` and
  `!`); `auth set` and `/login` say so when a key you paste would be read that
  way. Anthropic's browser login puts the PKCE verifier in the
  sign-in address it prints and copies to the clipboard, as pi does. The 0600
  here and below is a Unix guarantee: Windows has no permission bits, so those
  files are protected by whatever ACLs they inherit from your user profile
  instead.
- **Local servers** (OAuth callback, Planner review) bind loopback only, check
  the `Host` header when one is sent, validate the state or CSRF token
  (OpenRouter's callback relies on a random path instead), and set no-store and
  CSP headers. Loopback does not keep out other users of the same machine.
- **How requests identify themselves.** Most providers see GoshCoder (or pi's
  shapes, where a provider expects them). Two integrations present another
  client's identity because their endpoints accept nothing else, exactly as
  the upstream extensions do: Grok CLI sends the official Grok CLI's client
  identifier, version and user agent; and Anthropic subscription logins use
  the Claude Code request shape that `sk-ant-oat` tokens require. Using a subscription this way is
  subject to that provider's terms, which is a decision for you. Web search
  identifies itself to Exa as `goshcoder`.
- **Session transcripts** contain every file the agent read and every command's
  output. `read` returns up to 2000 lines or 50 KiB, and `bash` the last 2000
  lines or 50 KiB, with longer output saved whole to a user-only
  `goshcoder-bash-*.log` in the temp directory, which is not cleaned up. There
  is no content filter, so `cat .env` lands in the session file verbatim. Files
  are mode 0600 under `~/.goshcoder/agent/sessions` (or `-sessions-dir`) and are
  sent nowhere unless you `/share` them (the advisor, when on, is sent
  excerpts of the live session, not the session file). A bare `/export` writes
  `goshcoder-session-<id>.html` to `exports/` in the agent directory (mode
  0700), not into the workspace where pi puts it, so `git add -A` cannot pick it
  up; a path you give is used as is. **No redaction is
  performed**: the only redaction primitive in this tree replaces a *known*
  secret string, which cannot find a key the agent read out of a file, and a
  partial filter would buy false confidence. Use `-no-session` for work that
  should not be written down, and `goshcoder sessions rm` to delete what already
  was.
- **The model advisor** (off by default) sends a second model excerpts of the
  session when it is consulted: your requests, project instructions, recent
  command output, the working-tree diff and the files the primary model
  names, cut to a budget. If that model is on another provider, that provider
  receives them; turning the advisor on says so, and the settings panel keeps
  saying so. Credentials GoshCoder knows (everything in `auth.json` and every
  credential variable that is set) are removed from what is sent wherever
  they appear, anything shaped like a key or token is removed after that, and
  files that usually hold secrets are not attached; a secret GoshCoder has no
  way to recognise, pasted into a source file, would go with the file. The
  advisor's replies are another model's output and reach the primary model as
  a tool result, never as system instructions. Its approval adds a reason to
  wait and removes none: confinement, Planner restrictions and project trust
  hold whatever it says. A project's own `.goshcoder/advisor.json` is ignored
  until you `/trust` the project, so a repository cannot choose where your
  code is sent. The credential is pinned to the one you chose and a
  consultation is refused rather than sent through another. See
  [Model advisor](#model-advisor).
- **A coding agent GoshCoder runs** ([above](#coding-agents-goshcoder-runs-for-you))
  is your own program doing what its own settings allow: GoshCoder's tool
  switches and workspace confinement do not apply to its steps, so restrict
  it in its own configuration. It inherits GoshCoder's environment, as it
  would inherit your shell's. What it writes back is shown as text and never
  acted on as an instruction. Claude Code's permission questions reach
  GoshCoder through a socket that listens on the loopback interface only and
  takes a random token before anything else; the token is handed to the
  helper in a file only you can read (in a private directory under the
  temporary directory, removed with the session), never on a command line.
  The token allows asking a question, not answering one: a process that
  learned it could put a prompt on your screen and could not approve
  anything. **Full permissions** for an agent are only ever your own choice:
  a flag, `/permissions`, or the setting you saved in
  `extensions/agent-settings.json` in your own agent directory (mode 0600).
  Nothing in a project, a repository or the environment can turn them on, an
  advisor consultation and a plan never run with them, and an agent that
  refuses the mode fails the turn rather than running in another.
- **Pictures** go to the model or agent you are talking to and nowhere else.
  Only `@` mentions in text you typed or pasted are read; a mention in a
  prompt template, a project file or a model's reply attaches nothing, so a
  repository cannot have a file of yours sent by naming it. A mention may
  point outside the workspace, as anything you type may: it is your own
  instruction. The bytes are stored in the session file with the message.
- **Prompt archives** written by `prompts backup` are read back as untrusted
  input: member names are re-derived and re-validated rather than trusted, any
  member that is not a regular file is refused, and both the entry count and the
  decompressed size are bounded. Symlinked prompts are skipped on backup rather
  than followed, so an archive you share cannot carry a file you did not choose.

**Durability.** Each finished message is appended to the session file as soon
as it completes, and the file is synced to disk at the end of every prompt's
run (and after `/name`, `/label`, `/fork`, compaction and on close). Completed
messages survive a process crash -- a kill, a panic, a closed terminal; a reply
that was still streaming does not, and a power loss can take the entries since
the last sync, because the containing directory is not fsynced. A session torn
mid-append loses only the partial entry; the rest of the file loads normally.

`make check` runs `cargo audit` when it is installed, and `.cargo/audit.toml`
ignores nothing: version 0.7.0 moved every dependency to a patched release
(rustls, quinn, url, webpki and others) and replaced the rsa 0.9 crate, whose
"Marvin" timing advisory used to be waived, with the constant-time 0.10. Rerun
the gate before every release.

## Known gaps

The gaps earlier releases listed here are closed: planner state is
workspace-scoped, BTW threads are saved with the session, and sessions export
to HTML and share as gists. What remains unported is pi's TypeScript plugin
host and package manager, custom `models.json` loading, LSP, and MCP
management; see **Deviations from pi** for the details and the reasoning.

The 2026-10-08 audit of 0.6.0 found 62 defects; they are listed, with
evidence and reproduction steps, under **Audit findings** in the
[handbook](handbook/index.html#findings), and each now ends with its
resolution: 58 were fixed in 0.7.0 and four are kept as pi does them, with
the reason. What remains worth knowing:

- pi's `pi-messages` protocol is not ported, so the catalog's Radius models
  are hidden.
- Bedrock cannot use SSO, assume-role or web-identity profiles (see
  **Provider coverage**).
- The Windows-specific code (Git Bash discovery, console Ctrl-C, AltGr input)
  builds and passes the test suite on Windows in CI, but the interactive
  parts were not tried by hand; `install.ps1` is only parse-checked.
- `/btw` side questions use the default Grok CLI account rather than the one
  the session chose.
- `/tree` still records a synthetic branch summary where pi writes one only
  on request.
- The model advisor has not been run against a real provider account on
  either side. It is tested with scripted model responses and against a
  scripted local gateway through the shipped binary; see
  [Tested, simulated, not verified](#tested-simulated-not-verified).
- The six coding agents GoshCoder runs (Muse Code, Antigravity, Codex,
  Claude Code, GitHub Copilot CLI, Kiro) have not been run for real either:
  each is tested against a stand-in written from its vendor's documentation.
  Expect the first real run of each to turn something up. Known limits
  besides that: Antigravity and Kiro cannot be held to reading from outside
  them, so a consultation or a plan with one of them rests on what it is
  told (see **As the advisor, and with the advisor**); the advisor's holds
  before a step do not apply inside an agent's turn; an agent's models
  appear in `/model` only after its first session; on Windows the code is
  compiled and not run, and stopping a Claude Code turn there ends its run
  and resumes the session.
- Pictures are attached by path only: nothing is read from the clipboard,
  nothing is resized, and a picture over 5 MB is refused.

## Deviations from pi

Documented at the top of each ported file. The notable ones:

- **Compat plumbing.** Per-API compat settings are detected from the provider
  and base URL and then overridden by the model's `compat` entry, as in pi.
  Four keys are deliberately unread: `supportsMidConvoSystemMessages`,
  `supportsMidConvoToolAdditions` and `supportsMidConvoToolChanges` (GoshCoder
  has no mid-conversation system messages, so tools and the system prompt are
  always sent up front) and `allowedFallbackModels` (Anthropic server-side
  fallback is not ported).
- **No SDKs.** Provider requests are hand-rolled blocking HTTP plus an SSE reader
  rather than the OpenAI, Anthropic, Google, and AWS SDKs.
- **OAuth.** Login and refresh are ported for Anthropic, OpenAI Codex, Kimi
  Code, xAI, Grok CLI, Meta, GitHub Copilot, and OpenRouter.
  Every one of them
  except the pure subscriptions (OpenAI Codex and Grok CLI, whose API-key
  counterparts are `openai` and `xai`) also accepts an API
  key, so a developer account never has to go through a subscription login.
  - **Browser sign-in** answers the browser only after the code exchange, as
    pi's callback server does, so the page reports a rejected code instead of
    claiming success; a provider redirect carrying `error=` ends the login
    with its reason. Anthropic falls back to a free loopback port when 53692
    is taken, and offers pi's copy-code login for a machine whose browser
    cannot reach this one.
  - **OpenRouter** uses pi's PKCE flow, which mints a permanent API key
    through a state-less callback on an ephemeral port with a random path.
  - **xAI (Grok)** uses xAI's own OIDC server at `auth.x.ai`: PKCE S256 over a
    loopback callback, or RFC 8628 device code for a headless session, against
    the public desktop client. Discovered endpoints are pinned to the issuer's
    host, so a discovery document cannot move the token exchange elsewhere.
    What this authenticates is a consumer Grok subscription, and xAI applies
    its own entitlement checks afterwards: a login can succeed and inference
    still answer 403 for an account without the plan the endpoint wants. That
    is xAI's decision, not a client bug, and `XAI_API_KEY` is unaffected. A
    subscription is what the separate **`grok-cli`** provider is for: it
    signs in the same way but sends requests to the endpoint the official
    Grok CLI uses, which accepts subscription tokens (see **Extensions**).
  - **Meta** signs in by device code at `auth.meta.com` and then mints a Model
    API key at `api.meta.ai/muse-code/key`; the key is what requests carry, and
    Meta re-mints it about once a day, which the stored expiry accounts for.
    Meta's Model API is served on the OpenAI Responses shape at
    `api.meta.ai/v1`, as in pi's catalog, and the key travels as an
    `Authorization` header. A key you paste yourself (`/login meta key`,
    `goshcoder auth set meta`, or `META_API_KEY`) is sent the same way and
    needs no Meta sign-in at all.
  - **GitHub Copilot** is pi's `github-copilot.ts`: GitHub's device-code
    login (github.com, or a GitHub Enterprise domain you name), then a
    short-lived Copilot token minted from the subscription at
    `api.<domain>/copilot_internal/v2/token` and re-minted from the stored
    GitHub token whenever it nears expiry. Requests go to the host the token
    names (`api.individual.githubcopilot.com`, or the Business and
    Enterprise plans' own hosts) with Copilot's editor headers and pi's
    `X-Initiator`/`Openai-Intent` headers, and the Claude models on Copilot
    take the token as a bearer credential. The login reads the account's
    `/models` list, so `/model` offers only what the plan allows, and turns on
    models whose policy was never set, as Copilot's own clients do. pi fails a
    refresh when that list cannot be read; GoshCoder keeps the previous list
    and the fresh token instead. As in pi, a token in `COPILOT_GITHUB_TOKEN`
    is sent as-is in place of a minted Copilot token, with no refresh and no
    per-account model filtering; the device login is the tested path.
  - **No sign-in as Muse Code.** Versions up to 1.1.0 had a `meta-muse`
    provider (from the `pi-meta-muse-auth` extension) that signed in to a Muse
    Code subscription from GoshCoder and minted a key against it. Meta says a
    subscription works only through Muse Code, so that provider is gone and
    Muse Code itself is run instead:
    [`muse-code`](#coding-agents-goshcoder-runs-for-you). A `meta-muse` entry
    left in `auth.json` is not read or used; `goshcoder auth logout
    meta-muse` removes it. An advisor or a saved default that named a
    `meta-muse` model has to be pointed at `muse-code` (or `meta`).
  - The client ids both flows use are public desktop clients with no secret --
    PKCE and the device flow replace one. `GOSHCODER_XAI_OAUTH_CLIENT_ID` and
    `GOSHCODER_META_OAUTH_CLIENT_ID` override them for an account registered
    against a different application.
- **Interface.** Interactive chat uses a Ratatui alternate-screen TUI with a
  command palette, model-aware thinking picker, live activity, fixed transcript,
  multiline editor, compact tool cards, and responsive OpenCode-style sidebar.
  When standard input or standard error is redirected, chat falls back to the
  pipeable line-oriented interface (redirecting only standard output does not).
- **Session scope.** Sessions are persisted in pi's v3 JSONL format, including
  the entry tree, resume, branching, fork/clone, labels, and JSONL/Markdown
  export and import. pi's older v1 and v2 files are read and migrated in memory;
  they are never rewritten in place, so continuing one forks it into a v3 file.
  `/export` and `sessions export` write JSONL, Markdown, or HTML by output
  extension; the HTML page is self-contained and script-free (pi's inlines
  about 165 KB of vendored JavaScript), renders Markdown, thinking, and
  collapsible tool cards, and its policy blocks every network load, so a
  transcript that quotes hostile content stays inert. `/share` (and `sessions
  share --yes`) uploads that page as a secret gist through the GitHub CLI, as
  pi does, but only after an explicit confirmation that spells out what
  leaves the machine; `GOSHCODER_SHARE_VIEWER_URL` names a viewer that renders
  a gist by id, like pi's `PI_SHARE_VIEWER_URL`. Pi's TypeScript plugin host,
  packages, custom `models.json` loading, LSP, and MCP management are not
  implemented.

  The [model advisor](#model-advisor) is GoshCoder's own and has no
  counterpart in pi. What it writes to a session is a pi custom entry
  (`type` `custom`, `customType` `goshcoder.advisor`), the shape pi's
  extensions use for state of their own, so the file stays a v3 session;
  opening one in pi itself was not tried. `advisor.json` is a GoshCoder file,
  and `auth.json` is read, never written, by the advisor.

  Two deliberate differences inside the format. GoshCoder takes an exclusive
  claim on a session file, which pi does not: two processes appending to one
  file is the realistic corruption mode for `chat -continue` run twice, and
  interleaved appends cross the parent links of two conversations. And `/clear`
  appends a reset marker rather than starting a new file, so the cleared
  messages stay in the file: `sessions export <id> copy.jsonl` keeps them all,
  and `/tree` plus `/fork` on the last message before the clear brings the
  conversation back up to that message (`sessions show --full` only lists
  one-line previews). `/new` does the same as `/clear`. pi reading such a file will
  still replay the cleared prefix, since only this build knows the marker cuts
  the context.

  Entries newer pi versions write into the same v3 format are read as pi reads
  them: a `context_edit` omits or replaces its target's content in the
  restored context, and GoshCoder writes one itself when a retry or a
  compact-and-retry abandons a reply. pi's `system` messages, which carry pi's
  own prompt and tool loadout, are skipped, because GoshCoder builds its own
  system prompt.
- **Built-in tools** follow pi 1.8's (`read`, `edit` with `edits[]`, `bash`,
  `grep`, `find`, `ls`), with four differences: a `bash` call without a
  `timeout` stops after 120 seconds (pi waits indefinitely); `edit`'s fuzzy
  matching skips pi's Unicode NFKC step, which would need a new crate; `read`
  refuses lines that are not UTF-8 rather than showing replacement characters;
  and `grep` searches files of up to 4 MiB itself instead of running ripgrep,
  naming how many larger files it skipped.

## Development

```sh
make check          # rustfmt, cargo check, Clippy, tests, hermetic tests, cargo audit (if installed)
make tools          # install cargo-audit, cargo-llvm-cov, and cargo-zigbuild
```

Individual targets: `make test`, `make test-race`, `make cover`, `make lint`,
`make vuln`. `make test-hermetic` runs the suite with deliberately wrong
`AWS_*` credentials exported, so a test that reads the developer's real AWS
environment instead of its own fixtures fails loudly rather than passing on one
machine and failing on another. `make vuln` and `make cover` print a note and
succeed when their tool is not installed.

GitHub Actions builds and tests on Linux, macOS, and Windows; rustfmt, Clippy
and `cargo audit` run on Linux. It builds every release archive the way the
release workflow does (Linux and Windows cross-compiled from Linux, the Apple
targets natively on macOS) and keeps them as downloadable artifacts,
ShellChecks `install.sh`, parse-checks `install.ps1`, and runs a round trip
that builds a release archive, serves it over HTTP and runs the real
`install.sh` against it, including a tampered copy it must refuse. Filesystem
tools use Rust workspace confinement, planning mode disables shell execution,
local callback servers bind only to loopback, and network, disk, and subprocess
inputs have explicit resource limits.

Ports are written against a local clone of the upstream source, which lives at
`reference/pi` and is gitignored — it is pi's code, not GoshCoder's, and is
never committed here:

```sh
git clone https://github.com/earendil-works/pi reference/pi
```

Read the TypeScript before porting anything, and name the file you read in a
comment at the top of the Rust file. That comment is what lets the next person
check a port against its original instead of guessing at intent.

The [handbook](handbook/index.html) has the architecture, data-flow
diagrams, module map and a way to exercise the interface without a provider
account. `docs/handbook/index.html` is generated: edit the Python modules in
`docs/handbook/src/` and run `python3 docs/handbook/src/build.py` (standard
library only), and keep it in step with this README.

## License

GoshCoder is MIT-licensed — see [`LICENSE`](../LICENSE).

It is a derivative work of [pi](https://github.com/earendil-works/pi),
Copyright (c) 2025 Mario Zechner, used under the MIT License.
[`NOTICE`](../NOTICE) reproduces that copyright and credits every other project
adapted here — `pi-web-access`, Plannotator, `pi-ralph-wiggum`,
`pi-claude-code-tui`, OmniRoute, `pi-btw`, Aperture, computer-use-linux
and `pi-grok-cli` — with its author, repository and
licence. If you redistribute GoshCoder or a build of it, carry `NOTICE` with
it: that is the condition every one of those licences attaches.
