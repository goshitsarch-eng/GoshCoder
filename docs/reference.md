# GoshCoder reference

The full reference: everything the [README](../README.md) leaves out, from the
relationship to pi and every flag and key to each extension's details,
security notes, known gaps and deviations from pi. The
[handbook](handbook/index.html) is the illustrated manual.


**GoshCoder is a derivative work, not an original one.** It is a Rust
reimplementation of [pi](https://github.com/earendil-works/pi), Mario
Zechner's TypeScript coding agent, and the design it is good at is pi's.
Its interactive interface is built with
[Ratatui](https://ratatui.rs/) and Crossterm.

[Relationship to pi](#relationship-to-pi) explains what that means in
practice. [`NOTICE`](../NOTICE) credits every project adapted here, and
[`LICENSE`](../LICENSE) covers GoshCoder itself.

## Overview

This reference describes GoshCoder 2.4.x. It is the detailed companion to the
[README](../README.md), [user guide](guide.md), and
[Auto Mode guide](auto-mode-guide.md). It records command behavior,
configuration fields, storage formats, lifecycle contracts, security
boundaries, and known gaps. Where a statement applies only to an earlier
release, the release is named.

The current configuration schema is `auto.json` version 2. The current
application version is 2.4.3, which builds on the 2.4.1 workspace-state
persistence fix and 2.4.2 background-job reconciliation fix to improve
sustained unattended Full Auto reliability (parent mission restoration after
hardening, Ralph mission lineage preservation, intelligent `<promise>BLOCKED</promise>`
triage, external-agent Git checkpoint provenance, and structured pause
diagnosis).

### Document map

| Area | Sections |
| --- | --- |
| Installation and everyday use | [Install](#install), [Use](#use), [Provider coverage](#provider-coverage), [Coding agents](#coding-agents-goshcoder-runs-for-you) |
| Implementation | [Repository structure](#repository-structure), [Build and test](#build-and-test), [Architecture](#architecture), [Data and interfaces](#data-and-interfaces), [Error handling](#error-handling) |
| Review and automation | [Model advisor](#model-advisor), [Intelligent Auto Mode](#intelligent-auto-mode-typesafe-jev), [Configuration wizard, Git, failover, and mission scope](#goshcoder-24x-configuration-wizard-git-automation-failover-and-mission-scope) |
| Operations and maintenance | [Security boundaries](#security-boundaries), [Testing and verification](#testing-and-verification), [Known gaps](#known-gaps), [Development](#development) |
| Supporting documents | [Testing guide](testing/index.md), [limitations](limitations/index.md), [evidence](evidence/index.md), [changelog](../CHANGELOG.md) |

## Repository structure

GoshCoder is a single Rust binary crate. `src/main.rs` contains command-line
entry points and the interactive runtime. Provider adapters, external-agent
drivers, configuration, lifecycle, terminal UI, and persistence are separate
modules under `src/`. The [Layout](#layout) section gives the detailed module
map.

`data/` contains the generated provider catalog and its local additions.
`tests/` contains integration suites and stand-in agents. `docs/` contains the
user documentation, technical reference, evidence, and the generated handbook
sources. `docs/handbook/index.html` is generated from Python modules in
`docs/handbook/src/`; edit those modules rather than the HTML. Installer scripts
are `install.sh` and `install.ps1`, and `Makefile` defines the local build,
test, lint, and release targets.

## Build and test

Rust 1.100 or later is required, with 1.100.1 pinned in
`rust-toolchain.toml`. The ordinary local gate is:

```sh
make fmt-check
make vet
make lint
make test
make test-hermetic
```

`make check` runs these checks and `cargo audit` when installed. `make build`
produces `bin/goshcoder`; `make dist` builds host-appropriate release archives.
The Makefile targets require a POSIX shell. Native Windows users should run the
underlying Cargo commands directly, such as
`cargo build --release --locked --bin goshcoder`; CI does this rather than
invoking the Makefile. The [testing guide](testing/index.md) explains each
suite, platform dependency, and verification limitation.

## Architecture

The terminal UI and line-mode interface share the same session and runtime
state. Provider modules implement direct HTTP protocols; external-agent modules
launch vendor CLIs and translate their protocols into a common event stream.
The runtime owns tool execution, sessions, advisors, Ralph loops, and provider
usage accounting. Auto Mode adds a policy and lifecycle layer over those
primitives. TypeSafe Jev and the summarizer are external model calls; neither
can directly mutate authoritative lifecycle state.

Persistence uses pi-compatible session JSONL and `auth.json`, plus
GoshCoder-specific `auto.json`, workspace state, live snapshots, and sidecar
files. Configuration and transitions are written atomically with backups
where recovery requires them. The [Structured handovers](#structured-handovers-handoverv1-and-transactional-switching)
section describes the transactional transition pipeline, and
[Security boundaries](#security-boundaries) describes trust and privilege
separation.

## Data and interfaces

The main data contracts are:

| Contract | Format and purpose |
| --- | --- |
| Sessions | pi v3 JSONL transcripts, including tool calls, model events, and session metadata |
| Credentials | pi-compatible `auth.json`; mode `0600` on Unix, inherited user-profile access controls on Windows |
| Configuration | `auto.json` schema version 2, with layered global and trusted-project overrides |
| Portable configuration | Versioned secret-free JSON bundles with validation and diff preview |
| Provider protocols | OpenAI-compatible, Anthropic, Google, Mistral, Bedrock, gateway, and ambient-credential adapters |
| External agents | Native Claude, Codex, and Muse protocols plus Agent Client Protocol agents |
| MCP | Model Context Protocol tools from user-configured local or remote servers |
| Auto Mode handovers | Schema-validated `HandoverV1` narratives alongside authoritative Rust state |
| Audits | Structured `goshcoder-audit-result-v1` and `goshcoder-hardening-resolution-v1` records |

These formats distinguish public compatibility contracts from internal state.
Internal workspace state files are not stable user-editing interfaces; use the
CLI or wizard instead.

## Error handling

Interactive errors are shown in the terminal with the affected provider,
profile, or operation. `goshcoder run` exits nonzero when a turn fails. Network
operations run off the UI thread, and `Esc` cancels active probes, retries,
reviews, and decision calls.

Provider failures are classified rather than flattened into one retry policy.
Authentication and validation failures stop immediately; transient rate limits
and server failures use bounded retries with `Retry-After` handling where
available. Auto Mode applies the configured failure policy after retries are
exhausted. Deterministic Hardening completion can still proceed when its
required evidence and approvals already exist.

Configuration parse failures, unsupported schema versions, invalid profile
combinations, and untrusted project files are reported explicitly. Unsupported
future configuration falls back to safe Manual defaults rather than partially
loading the file. Interrupted Auto Mode transitions use a write-ahead journal
and restart reconciliation. See [Known gaps](#known-gaps) for cases that remain
unhandled or partially verified.

## Security boundaries

GoshCoder's built-in tools operate in the selected workspace. External agents
are separate processes with their own permissions and credentials. Project
prompts, skills, configuration, and MCP servers require repository trust before
loading. Credentials are protected by filesystem permissions, not encryption.
Direct provider calls, external agents, summarizers, and decision providers
receive data under their respective protocols and terms.

Auto Mode adds lifecycle, budget, billing, and approval constraints, but these
controls do not prove that a change is safe or that an external service is
trustworthy. Git publication requires explicit authorization and never
force-pushes. The [security policy](../SECURITY.md) and
[Security notes](#security-notes) give the full boundary and reporting model.

## Testing and verification

CI builds and tests on Ubuntu, macOS, and Windows, then builds release archives
for the documented platform matrix. Local tests include unit tests, terminal
and lifecycle state-machine tests, protocol stand-ins, and compiled-binary
integration suites. Most compiled-binary integration suites are Unix-only;
Windows CI runs unit tests and cross-platform code, while Unix runners exercise
the process-level suites. `make test-hermetic` repeats the suite with
deliberately invalid AWS credentials to expose accidental use of host identity.

The [testing guide](testing/index.md) gives exact commands and suite scope. The
[evidence index](evidence/index.md) records observed checks for the
current documentation pass, while [CHANGELOG.md](../CHANGELOG.md) preserves
release-time acceptance results. Passing tests do not establish security,
accessibility, production readiness, or live behavior for every provider.

**API keys, and the coding agents you already have.** As of 2.0.0 GoshCoder
reaches a model in two ways and no others:

1. an API key (or a gateway, or ambient cloud credentials) for a provider's
   API: see [Use](#use) and [Provider coverage](#provider-coverage);
2. a coding agent you have installed and signed in to, which GoshCoder runs
   as a child process: see
   [Coding agents GoshCoder runs for you](#coding-agents-goshcoder-runs-for-you).

It does not sign in to anybody's subscription itself. A ChatGPT, GitHub
Copilot, Claude, Grok, Kimi Code or Muse Code plan is used through the
vendor's own agent. The one sign-in left is `goshcoder auth login
openrouter`, OpenRouter's own flow for third-party applications, which mints
an ordinary OpenRouter API key. What a sign-in of an earlier version left
behind, and how to move on, is under
[Use](#use) (**Sign-ins removed in 1.3.0 and 2.0.0**).

## Handbook

The full user manual, architecture guide and audit report is
[`docs/handbook/index.html`](handbook/index.html), an offline HTML page with
local screenshot assets. Open the file in any browser (double-click it, or
`xdg-open docs/handbook/index.html`, `open …` on macOS, `start …` on Windows).
It needs no server, network connection or build step to read. It has search,
filters, light and dark themes, and screenshots of the running program. It also lists
the defects found when version 0.6.0 (revision `3870a05`) was audited on
2026-10-08, with evidence, and marks which of them version 0.7.0 fixed. This
reference is the detailed text companion; the README is the short introduction.

## Relationship to pi

GoshCoder is a **fork in substance**. It is not a git fork: the two share no
source language, and every file here was written against pi's source rather
than branched from it; but the lineage is not incidental. The wire protocols,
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
[`NOTICE`](../NOTICE): see [Extensions](#extensions).

GoshCoder is not affiliated with, sponsored by, or endorsed by the pi project,
its author, or any other project named in `NOTICE`. **Bugs you find here are
GoshCoder's own; please report them on this repository, not upstream.**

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
goshcoder                        # opens the provider picker; pick one, paste its key, start coding
```

Chat opens even before any provider is authenticated. On a fresh install the
`/login` picker is already open: choose a provider and press Enter, and its
API key is asked for in the same terminal (for OpenRouter, its sign-in runs
there). The first login also selects that provider's default model, so the
next thing you type is a prompt. `/model` (or Ctrl-L) opens the model picker
whenever you want to switch. The same can be done outside chat with
`goshcoder auth set <provider>` (or an API-key environment variable, or
`goshcoder auth login openrouter`); `goshcoder providers` shows what is
configured. A coding agent you have installed and signed in to needs none of
this: choose one of its models, with `/model` or `goshcoder -m
codex-cli/default`.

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

# By API key
goshcoder auth set xai          # then select a model such as xai/grok-4.7
goshcoder auth set meta         # a Meta Model API key (or META_API_KEY)
goshcoder auth set anthropic    # an Anthropic API key (or ANTHROPIC_API_KEY)
goshcoder auth set kimi-coding  # a Kimi Code API key (or KIMI_API_KEY)

# The one sign-in: OpenRouter's own flow, which mints an OpenRouter API key
goshcoder auth login openrouter

# A subscription is used by running the vendor's own agent
goshcoder -m codex-cli/default     # a ChatGPT plan, through Codex
goshcoder -m copilot-cli/default   # a GitHub Copilot plan, through Copilot CLI
goshcoder -m claude-code/default   # or grok-build/default, kimi-cli/default, muse-code/default
```

Inside chat, `/login` opens a provider picker with one row per way in. Almost
every row is an API key ("API key · XAI_API_KEY", for example). OpenRouter
has two: its sign-in ("OpenRouter account · mints an API key") and, right
under it, its key row; `/login openrouter key` asks for the key directly. A
gateway's row names its setup command. A coding agent's row says whose plan
it is and that it is used through the agent on this computer, and choosing
it says how to sign in with the agent itself, since GoshCoder has nothing to
sign in to. Credentials are added to `auth.json` independently, so adding
one does not remove another. A session that has no model yet switches to the
new provider's default model as soon as the login finishes; otherwise use
`/model` to search models across every authenticated provider.

**`auth login` signs in to OpenRouter and to nothing else.** `goshcoder auth
login openrouter` (or the sign-in row of `/login`) runs OpenRouter's own
published flow for third-party applications: your browser opens OpenRouter's
page, and the answer comes back to a callback on the loopback interface (a
free port, a random path), or you paste the redirect address when the
browser is on another machine. The flow registers no client and sends no
client id. What it mints is an ordinary OpenRouter API key, stored in
`auth.json`, which does not expire and is billed as any OpenRouter key is
(metered API usage); `OPENROUTER_API_KEY` and `goshcoder auth set
openrouter` are the same thing by hand. For every other API provider `auth
login` answers that there is no sign-in and points at `auth set`:

```text
"xai" does not support OAuth login; use `goshcoder auth set xai` (as of 2.0.0 GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`.)
```

For a coding agent it says that the agent keeps its own sign-in and which
command signs in to it.

**Nothing renews a stored login.** There is no device-code login any more,
and no login in `auth.json` is refreshed. OpenRouter's stored key does not
expire. A login another tool stored for a provider GoshCoder cannot sign in
to (`radius`, which pi signs in to) is used until it expires, as before, and
after that the provider says so instead of falling back to a key in the
environment:

```text
the login stored for "radius" has expired or holds no token, and GoshCoder cannot renew it; sign in again with the tool that stored it, or run `goshcoder auth logout radius` and use an API key
```

For `openrouter` the same message ends "run `goshcoder auth login
openrouter`".

**Sign-ins removed in 1.3.0 and 2.0.0.** Earlier versions also signed in to
subscriptions themselves, by presenting themselves as the vendor's own
client. 1.3.0 removed three such logins: `grok-cli` (an X Premium or
SuperGrok subscription through the Grok CLI's endpoint, with its accounts,
usage report and Grok Imagine), the `anthropic` Claude Pro/Max login, and the
`meta` device login that minted a Model API key. 2.0.0 removed the rest:

- the `openai-codex` provider, whole: the ChatGPT Plus/Pro sign-in, its
  bundled models, the `openai-codex-responses` protocol and the ChatGPT route
  of web search;
- the `github-copilot` provider, whole: GitHub's device login, the Copilot
  token exchange, its bundled models and the per-account model list;
- the Grok subscription sign-in of `xai`, which stays as an API-key provider
  (`XAI_API_KEY`, billed per use);
- the Kimi Code sign-in of `kimi-coding`, which stays as an API-key provider
  (`KIMI_API_KEY`; a Kimi Code API key draws on the same membership the
  sign-in did).

Each of those plans is used by running the vendor's agent instead
([Coding agents GoshCoder runs for you](#coding-agents-goshcoder-runs-for-you)):

| You used | Use the plan now | The API instead, if you choose it |
| --- | --- | --- |
| `openai-codex/…` (a ChatGPT plan) | install Codex, run `codex` once and sign in there, then `-m codex-cli/default` | `openai` is the API-key provider for OpenAI's models |
| `github-copilot/…` (a Copilot plan) | install GitHub Copilot CLI, run `copilot login`, then `-m copilot-cli/default` | none |
| `xai`, signed in (a Grok subscription) | install Grok Build, run `grok login`, then `-m grok-build/default` | `goshcoder auth logout xai`, then `XAI_API_KEY` or `goshcoder auth set xai` (billed per use) |
| `kimi-coding`, signed in (a Kimi Code plan) | install Kimi Code CLI, run `kimi login`, then `-m kimi-cli/default` | `goshcoder auth logout kimi-coding`, then `KIMI_API_KEY` or `goshcoder auth set kimi-coding` |
| `anthropic`, signed in (Claude Pro/Max; 1.3.0) | install Claude Code, run `claude` once and sign in there, then `-m claude-code/default` | `goshcoder auth logout anthropic`, then `ANTHROPIC_API_KEY` or `goshcoder auth set anthropic` (billed per use) |
| `meta`, signed in (1.3.0) | install Muse Code, run `muse` once and sign in there, then `-m muse-code/default` | `goshcoder auth logout meta`, then `META_API_KEY` or `goshcoder auth set meta` (billed per use) |
| `grok-cli/…` (1.3.0) | Grok Build, as for `xai` | `xai` is the API-key provider |
| `meta-muse/…` (1.2.0) | Muse Code, as for `meta` | `meta` is the API-key provider |

Two rules cover what is left behind. They are the same rules for every row.

**A retired login: the provider stays, its sign-in is gone** (`anthropic` and
`meta` since 1.3.0, `xai` and `kimi-coding` since 2.0.0).

- **A subscription credential left behind is not used, and nothing takes
  its place.** A Claude, Meta, Grok or Kimi Code login still stored in
  `auth.json`, a Claude subscription token in `ANTHROPIC_OAUTH_TOKEN`, or an
  `sk-ant-oat` value given where a key goes (stored, or in
  `ANTHROPIC_AUTH_TOKEN` or `ANTHROPIC_API_KEY`) selects no credential where
  it would have been used. It does not fall through to an API key further
  down the order: an `XAI_API_KEY` or `ANTHROPIC_API_KEY` exported beside a
  stored login is not used either, because that would move you from a plan
  you pay for to per-use billing without your having asked. The provider
  reads as not configured, and the reason is given: where the credential is
  held (never its value), in which version the sign-in ended, which agent
  uses the plan now, and how to choose the API. For the two sign-ins that
  went in 2.0.0 it reads:

  ```text
  The Grok subscription login stored in auth.json is not used: as of 2.0.0 GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`. To use the xAI API instead, which is billed per use, run `goshcoder auth logout xai`, then set XAI_API_KEY or run `goshcoder auth set xai`.

  The Kimi Code login stored in auth.json is not used: as of 2.0.0 GoshCoder no longer signs in to a Kimi Code plan. To use the plan, install Kimi Code CLI and run GoshCoder with `-m kimi-cli/default`. To use a Kimi Code API key instead, run `goshcoder auth logout kimi-coding`, then set KIMI_API_KEY or run `goshcoder auth set kimi-coding`.
  ```

  It shows in `goshcoder providers`, on the provider's row of the `/login`
  picker, when a model of the provider is selected (`provider "xai" has no
  credentials GoshCoder can use.` and then the message), in the advisor's
  checks and panel, and in a notice at startup. `goshcoder auth list` marks
  the entry as ``a login GoshCoder no longer uses (`goshcoder providers`
  says why)``.
- **Moving to the API is a step you take on purpose.** For a stored login:
  `goshcoder auth logout <provider>`, then set the provider's key variable
  or run `goshcoder auth set <provider>`. For a Claude token in a variable:
  unset it, or put an API key there instead. `goshcoder auth set` and
  `/login <provider> [key]` over such a login are refused until `auth
  logout` has removed it ("auth.json holds a login for xai, which storing a
  key would replace. … Nothing was changed."), and after the logout
  GoshCoder says when a key in the environment is what the provider uses
  from then on: `XAI_API_KEY is set in your environment, so xai uses that
  key from now on, billed per use.` (for `kimi-coding` the sentence ends at
  "from now on"). Nothing is deleted for you: `auth.json` is shared with pi,
  which may still be using the entry.

**A removed provider: nothing is left but its name** (`meta-muse` since
1.2.0, `grok-cli` since 1.3.0, `openai-codex` and `github-copilot` since
2.0.0). These are unknown providers now. Wherever an old model reference,
setting or `auth.json` entry still names one, one sentence says where the
plan went:

```text
The openai-codex provider was removed in 2.0.0: GoshCoder no longer signs in to a ChatGPT plan. To use the plan, install Codex and run GoshCoder with `-m codex-cli/default`.
The github-copilot provider was removed in 2.0.0: GoshCoder no longer signs in to a GitHub Copilot plan. To use the plan, install GitHub Copilot CLI and run GoshCoder with `-m copilot-cli/default`.
The grok-cli provider was removed in 1.3.0: GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`.
The meta-muse provider was removed in 1.2.0: GoshCoder no longer signs in to a Muse Code subscription. To use the plan, install Muse Code and run GoshCoder with `-m muse-code/default`.
```

- **A model on one** is an unknown model that says so: `unknown model
  "openai-codex/gpt-6.2-sol".` and then the sentence. `goshcoder models
  openai-codex`, `auth set`, `auth login` and `/login openai-codex` answer
  `unknown provider "openai-codex".` with the same sentence.
- **A stored credential for one is neither read nor deleted.** `goshcoder
  auth list` shows it as a login "for a provider this version does not have;
  not used", with the sentence, and `goshcoder auth logout <id>` removes it
  and says the sentence once more. A `grok-cli` entry and
  `GROK_CLI_OAUTH_TOKEN` do not sign `xai` in, and a stored `openai-codex`
  login is not used for `openai`. `COPILOT_GITHUB_TOKEN` is no longer read
  as a credential by GoshCoder; it only matters to
  [`copilot-cli`](#who-pays), where it changes who pays. The extra accounts,
  quota cache and switch under `grok-cli/` in the agent directory are left
  where they are and can be deleted.
- **A session saved on one still opens**, on another model, and says so:
  `Session: this session was held on openai-codex/gpt-6.2-sol, which is not
  available here; using <model>.` and then the sentence.

**A saved default, `GOSHCODER_MODEL` or an advisor that named any of these**
is reported rather than replaced, under both rules.

- **An interactive session never moves from a plan to a key without saying
  which key and how it is paid for.** When the default model is behind a
  retired login or on a removed provider, the session opens on another model
  or on none, and a notice at startup says all of it: `Login: <model>, the
  default model, is not what this session starts on.`, then the reason as
  above, then `This session starts on <provider/model> instead, which uses:
  <how it is paid for>. /model chooses another.` With `openai-codex/gpt-5.5`
  as the default and `OPENAI_API_KEY` set, the notice ends "This session
  starts on openai/gpt-6.2-sol instead, which uses: API key from
  OPENAI_API_KEY (metered API usage). `/model` chooses another." With
  nothing else configured it ends "This session starts with no model
  selected."
- **`goshcoder run` without `-m` is refused outright**, since nobody is
  there to read a notice: `<model>, the default model, cannot be used.`,
  the reason, and `To run on another model, pass -m provider/model.`
- **An advisor** on a removed provider fails its check with `The advisor
  model openai-codex/gpt-5.5 is not in the catalog any more.`, the sentence,
  and `Open /advisor and choose another.` One pinned to a retired login
  fails with the retired-login message. Nothing is sent in either case: see
  [Choosing the advisor, and who pays for it](#choosing-the-advisor-and-who-pays-for-it).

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
| `src/{catalog,oauth,provider_cli}.rs` | Provider catalog, credential store and resolution (with the retired logins and removed providers), the one sign-in (OpenRouter's); `providers`, `models`, `auth` |
| `src/tools.rs` | Built-in tools (`read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`) and workspace confinement |
| `src/webaccess.rs` | Native cited web search (Exa, OpenAI with an API key, and Kagi) |
| `src/computeruse.rs` | computer-use-linux discovery, stdio MCP client, and `mcp` tool |
| `src/{session,sessionlog,sessions,export_html}.rs` | pi-compatible v3 sessions, locks, tree, `sessions` command, HTML export |
| `src/{resources,prompts}.rs` | Local context, skills, templates, and portable prompt archives |
| `src/{plannotator,planner_runtime}.rs` | Planner mode, browser review, tool gating, and checklist progress |
| `src/{ralph,ralph_runtime,ralph_cli}.rs` | Durable iterative development loops |
| `src/{btw,btw_runtime}.rs` | Ephemeral context-aware side threads and settings |
| `src/{advisor,advisor_policy,advisor_runtime,advisor_ui}.rs` | The model advisor and independent arbitrator: settings and requests, the deterministic gates, session wiring, the settings panel and commands |
| `src/{activity,background,provider_usage}.rs` | 25-state live activity tracking across all 8 roles, persisted 4-hour background verification job watcher, and `ProviderUsageView` resource visibility model (deduplicated subscriptions, per-model metered API spend, task budget vs. official key balance, freshness/status) |
| `src/{decision,auto_config,summarizer,auto_lifecycle,auto_runtime,auto_ui}.rs` | Intelligent Auto Mode (2.3.0-2.4.x): TypeSafe Jev structured decision client (`POST /v1/systemone` and OpenRouter `/api/alpha/decisions`), layered `auto.json` profiles, rubrics & `rateLimitRecovery`, independent tool-less `HandoverV1` context summarizer, 16-state lifecycle + 11-state `StageLifecycleState`, unified `reconcile_lifecycle` across native tools and external MCP relays, audit-specific `AdvisorAuditApproval` binding, durable `PendingStageDispatch` exactly-once recovery, anti-audit-loop scheduling & deterministic stage/hardening completion, 13-stage transactional switching, safe profile reassignment & crash recovery, 4-tab TUI panel & `/auto` commands |
| `src/{omniroute,omni_cli}.rs` | OmniRoute setup, catalog synchronization, and command adapter |
| `src/{aperture,aperture_cli,aperture_mcp,aperture_tools}.rs` | Tailscale Aperture routing, cache, wizard, connector MCP client and tools |
| `src/{agents,agents_rpc,agents_relay}.rs` | Coding agents GoshCoder runs: the bridge between an agent's turn and the agent loop (including non-secret config/runtime model identity resolution, idle rest, and background command waits), the JSON-RPC transport all but Claude Code share, and the helper that brings permission prompts back |
| `src/{agents_muse,agents_acp,agents_codex,agents_claude}.rs` | The drivers: Muse Code, the Agent Client Protocol (eight agents, one `Profile` each: Antigravity, GitHub Copilot CLI, Kiro, Kimi Code CLI, Mistral Vibe, OpenCode, Grok Build, Devin), Codex, Claude Code |
| `src/{mcp,mcp_manager,mcp_client,mcp_http,mcp_config}.rs` | Your own MCP servers: the files, the client over a program's streams and over HTTP, a session's servers, and their tools |
| `src/attachments.rs` | Pictures named with `@` in a message: finding them, the limits, and the message they make |
| `data/*.json` | Generated model catalog, extra models, and overrides (compiled in) |
| `docs/handbook/` | The HTML handbook and its screenshots |

## Provider coverage

The built-in catalog has 54 providers and 1,657 bundled generative models:
42 model API/gateway providers reached with an API key, through a gateway or
with cloud credentials, `typesafe` for the Jev structured decision engine, and
eleven [coding agents GoshCoder runs for you](#coding-agents-goshcoder-runs-for-you).
1,598 of the models use one of eight wire protocols the live responder
serves: `openai-completions`, `anthropic-messages`, `openai-responses`,
`azure-openai-responses`, `google-generative-ai`, `google-vertex`,
`mistral-conversations`, `bedrock-converse-stream`. 40 are Radius models on
pi's own `pi-messages` protocol, which is not ported; the model pickers leave
them out. The remaining 19 are entries for the eleven coding agents, whose
requests go to a program on your computer rather than to a server.
(1.2.0 had 51 providers and 1,699 models: 1.3.0 took out `grok-cli` with its
ten models and added five agents with one entry each, which made 55 and
1,694. 2.0.0 took out `openai-codex` with its 8 models and `github-copilot`
with its 29, and with the first the `openai-codex-responses` protocol, which
nothing else spoke.)

The live responder also serves `omni-prompt-tools`: the prompt-emulated tool
protocol for OmniRoute models that cannot emit native tool calls, layered
over `openai-completions`.

Model data is generated from the pi reference into `catalog.json`, which is
replaced wholesale on every regeneration. pi no longer commits its model
values, so the source is the catalog revision pinned in pi's
`nix/model-catalog.json` (served by pi.dev and checked against its sha256),
converted to GoshCoder's shape; the current data is pi 1.8.0's pin
`sha256-b7931392…`. GoshCoder keeps the provider id `azure-openai-responses`
that pi renamed to `azure`. pi's catalog still lists `openai-codex` and
`github-copilot`, so `catalog.json` still contains them, untouched: their
models are dropped by provider id when the catalog is loaded, so that
regenerating the file cannot bring them back, and an extra, an override or a
retirement that names a removed provider fails loading. Two hand-maintained
files sit beside it:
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

The `openai-codex-responses` protocol (the ChatGPT sign-in's request shape)
went in 2.0.0 with the `openai-codex` provider, and with it deferred tool
loading, which only that request builder used: tools are always declared in
full at the top of the request.

## Extensions

pi extensions are TypeScript modules loaded at runtime. GoshCoder has no plugin
host, so selected extension features are reimplemented as native built-ins.
Each is an adaptation written against the original, with no upstream code,
generated asset or npm dependency bundled; each author, repository and licence
is recorded in [`NOTICE`](../NOTICE).

- [`pi-web-access`](https://github.com/nicobailon/pi-web-access) by Nico Bailon
  - **Web Search** (native adaptation of the package's v0.48 line): the
  `web_search` tool is enabled with the coding tools and supports single or
  batched queries (run three at a time; a failed query is reported in its own
  section without discarding the others), result counts (1-20), recency/domain
  filters, an Exa `category` and `objective`, cited output, zero-config Exa
  (its keyless MCP endpoint), direct Exa API keys, OpenAI's hosted search
  with an OpenAI API key, and Kagi Search. It reads `web-search.json` from
  the agent directory. For Kagi, set `KAGI_API_KEY` or:

  ```json
  {
    "provider": "kagi",
    "kagiApiKey": "$KAGI_API_KEY"
  }
  ```

  Set `provider` to `auto`, `openai`, `exa`, or `kagi`, or to a list such as
  `["kagi", "exa"]`, which is tried in order (names of providers GoshCoder does
  not implement are skipped). `auto` tries Exa first (keyless unless
  `EXA_API_KEY`/`exaApiKey` is set), then OpenAI with an API key (the
  `openai` provider's key, `OPENAI_API_KEY` or `openaiApiKey`), then Kagi
  when a key is set. The ChatGPT-plan route that used to come first went in
  2.0.0 with the `openai-codex` provider: OpenAI search uses an OpenAI API
  key and nothing else. Hosted OpenAI search uses the provider's newest Luna
  model unless `openaiSearchModel` says otherwise, and credentials of an
  `openai` provider routed through a gateway are never sent to
  `api.openai.com`. `exaBaseUrl`/`EXA_BASE_URL` and
  `kagiBaseUrl`/`KAGI_BASE_URL` send keyed requests through an HTTPS gateway
  (plain HTTP only on a loopback host). Cancelling a turn stops a search at
  once; each provider request times out after 60 s.
  Requests identify as GoshCoder: a `goshcoder-web-access/1.0` User-Agent on
  every request, `x-exa-source: goshcoder` on keyless Exa MCP calls, and
  `x-exa-integration: goshcoder` on Exa API calls; OpenAI API and Kagi
  requests identify only through the User-Agent.
  This is a native Rust adaptation of the search tool, not an npm plugin
  runtime. The package's `fetch_content`, `get_search_content`,
  `source_check`, browser curator, summary workflows, `searchRouting`,
  video/PDF handling, and providers not listed above are not ported.
- [`omniroute-agent-extension`](https://github.com/md-riaz/omniroute-agent-extension)
  by Oscar Andrea / md-riaz: **OmniRoute** (native adaptation of the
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
  by narumiruna: **BTW** (native adaptation of version 0.50.0, with the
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
  `-continue`, `-resume` or `-session`. The
  original's menus, side panel and floating window, its main-context imports,
  thinking-level shortcut, exact character/line range selector and nested
  bring-preview menus are not ported; the `latest`, `all`, and `from:N`
  selections replace the selector.
- [`@tmustier/pi-ralph-wiggum`](https://github.com/tmustier/pi-extensions) by Thomas
  Mustier: **Ralph** (native adaptation of version 0.2.3, with 0.2.5's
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

  A model that calls GoshCoder's tools ends an iteration with `ralph_done`,
  which starts the next. A loop ends when a reply contains
  `<promise>COMPLETE</promise>`, or at its iteration limit (50 unless
  `--max-iterations` says otherwise; since 2.3.1, `--max-iterations N` strictly
  executes at most `N` completed iterations and closes at `iteration == N`, with
  `0` meaning unlimited). Since 2.1.0 the completion marker
  closes a loop only when nothing the session requires is owed. With the
  [advisor](#model-advisor) on, a loop said to be complete while a final
  review is due, a `revise` is unanswered, another consultation the policy
  requires is waiting or the advisor is paused stays open at the same
  iteration. The claim is kept. While the primary can still settle what is
  owed (ask for the review, rerun its checks) the run goes on; when only
  you can, you are told:

  ```text
  loop "x" is not closed yet: the work was said to be complete, and something the session requires is still owed. It stays at iteration N; once that is settled, the loop is closed.
  ```

  When what was owed has been settled the loop is closed (`loop "x"
  completed at iteration N`). That holds for every primary model, the ones
  that call `ralph_done` included. Before 2.1.0 the marker closed the loop
  whatever was owed. A coding agent GoshCoder runs has no `ralph_done` to
  call, and until 2.1.0 a loop on one stopped after its first turn; how
  such a loop goes on now is under
  [Ralph loops on an agent](#ralph-loops-on-an-agent).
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
  desktop control, connector tool calls and Ralph come back when planning
  ends (the original gates only `write` and `edit`). Executing keeps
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
  Diallo: **Aperture (Tailscale)** (native adaptation of version 0.21.1):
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
    registers the gateway root, Bedrock `/bedrock`, Gemini `/v1beta`,
    and OpenAI-shaped providers `/v1` unless their upstream ends in a
    non-`/v1` version segment. Token limits come from the gateway when it
    reports them; other capabilities come from the first source that knows
    the model: GoshCoder's catalog, then [models.dev](https://models.dev),
    then safe defaults. Costs come from the gateway. Chat-completions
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
    keep sending real credentials, a login stored in `auth.json` is still
    sent, as upstream does (one left by a sign-in GoshCoder no longer
    performs is not sent, and the gateway's account does not take its place
    until `auth logout` removes it), optional gateway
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
    pi's built-in MCP support in 0.17.0. GoshCoder's own support for
    [MCP servers](#mcp-servers) is separate from this and for servers you
    set up yourself.

  `/aperture onboarding` (also `/aperture:onboarding`) is the first-run wizard:
  - URL with inline health check, capability choice, provider selection,
    whether to enable connector tools (off by default), and recap;
  - `/aperture settings` (also `/aperture:settings`) shows or changes every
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
  (formerly `@agent-sh/computer-use-linux`) by Avi Fenesh: **Desktop control
  / Screenshots** (native adaptation of version 0.7.67): Linux desktop
  observation and control through the `computer-use-linux` MCP server:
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
  is not bundled: install it with `npm install -g @avifen/computer-use-linux`
  or `cargo install computer-use-linux` and check readiness with
  `computer-use-linux doctor | jq .readiness`.
- [`pi-claude-code-tui`](https://pi.dev/packages/pi-claude-code-tui) by Phoobobo
  - the right-hand sidebar of the fullscreen interface follows its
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
Esc cancels the wait. During OpenRouter's browser sign-in the sign-in
address is also put on the clipboard through the terminal (OSC 52), because
a long address wraps over several rows of the fullscreen interface and
cannot be selected as one piece. There is no device-code login any more, so
a notice sets only addresses apart, never a code.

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

**Long conversations.** Since 1.3.0 a frame costs what changed since the
last one, not the length of the conversation. Before, every redraw copied
the whole conversation out of the agent, rebuilt what is drawn, counted its
tokens, summed its cost and compared every message with the row cache, on
each key press and up to sixty times a second while a reply streamed; on a
3.5 MB session that was about 9 ms of CPU a frame. Now only the messages
added since the last frame are copied and rendered, and the context figure,
the title and the sidebar's activity summary are kept for the messages they
were worked out from. Measured on that one session, on one machine: a key
press went from 8.9 ms of CPU to 0.7 ms, and a long reply streaming from
4.6 s of CPU to 1.2 s. A streaming reply is drawn about 30 times a second,
20 on Windows, where each frame also passes through the console host.

On Linux and macOS chat ends cleanly on SIGTERM or a closed terminal as it does
on `/exit`: the terminal is restored, an interrupted reply is saved, and the
exit status is 128 plus the signal number. On Windows, Ctrl-C during a
line-mode reply aborts the reply instead of ending chat, and AltGr characters
(`@ { } [ ] \ | ~` on many European layouts) are typed in both editors.

## Coding agents GoshCoder runs for you

A subscription is used through the vendor's own coding agent; some plans can
be used no other way, and since 2.0.0 GoshCoder signs in to none itself. It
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
| `kimi-cli` | Moonshot AI's Kimi Code CLI | `kimi` | `kimi acp`, the Agent Client Protocol v1 | [`kimi acp`](https://moonshotai.github.io/kimi-code/en/reference/kimi-acp) |
| `mistral-vibe` | Mistral Vibe | `vibe-acp` | `vibe-acp`, the Agent Client Protocol | [Vibe in other clients](https://docs.mistral.ai/vibe/code/use-vibe-in-other-ides) |
| `opencode-cli` | OpenCode | `opencode` | `opencode acp`, the Agent Client Protocol v1 | [ACP](https://opencode.ai/docs/cli/acp/) |
| `grok-build` | xAI's Grok Build | `grok` | `grok agent stdio`, the Agent Client Protocol | [Headless scripting](https://docs.grok.com/build/cli/headless-scripting) |
| `devin-cli` | Cognition's Devin (the Devin CLI) | `devin` | `devin acp`, the Agent Client Protocol | [CLI commands](https://docs.devin.ai/cli/reference/commands.md) |

The last five came with 1.3.0. GoshCoder speaks version 1 of the protocol to
all eight agents that use it. The table gives a version where the vendor's
page was seen to name one; Cognition's names none for Devin.

These are separate from the providers that reach the same vendors' models
over an API, with a key (`meta`, `google`, `openai`, `anthropic`,
`kimi-coding`, `mistral`, `opencode` and `opencode-go`, `xai`). `codex-cli`
is the Codex program on your computer, which is how a ChatGPT plan is used;
`openai` is the OpenAI API, with a key. `copilot-cli` is the Copilot program
on your computer, which is how a Copilot plan is used; there is no Copilot
API provider. (`openai-codex` and `github-copilot`, which signed in to those
two plans from GoshCoder, were removed in 2.0.0.) `kimi-cli` is the `kimi`
program; `kimi-coding` is the Kimi Code API, with a key. Meta and Anthropic
restrict a subscription to their own agent; for those two plans, `muse-code`
and `claude-code` are the routes their terms describe. A SuperGrok or X
Premium+ plan is used through `grok-build`: the `grok-cli` provider that
signed in as the Grok CLI was removed in 1.3.0, and the sign-in of `xai` in
2.0.0 (see [Use](#use)).

**Two that were looked at and not added.**

- **ZCode** (Z.ai) is a desktop application. Its documentation describes no
  command-line, protocol or headless interface that another program could
  drive ([install](https://zcode.z.ai/en/docs/install)), so there is nothing
  for GoshCoder to run. Z.ai's GLM Coding Plan "may only be used within
  officially supported tools and products"
  ([usage policy](https://docs.z.ai/devpack/usage-policy.md)), and
  [the tools it lists](https://docs.z.ai/devpack/tool/others.md) include
  Claude Code and OpenCode. So that plan can be used here by running Claude
  Code or OpenCode configured for it, as `claude-code` or `opencode-cli`.
  Not every Z.ai plan can: "The Start Plan can only be used in the official
  ZCode app".
- **Cursor's command-line agent.** Its documentation now redirects to Grok
  Build's: "The new Grok Build CLI combines the best of the two CLIs, the
  Grok CLI and the Cursor CLI"
  ([What's new](https://docs.grok.com/build/whats-new)), and Grok Build is
  here as `grok-build`. The older `cursor-agent acp` is still published in
  the protocol's registry, but its flow asks the client to call
  `authenticate`, which GoshCoder never does for any agent, and its
  documentation could only be read second-hand.

### Using one

1. Install the agent and sign in to it in a terminal: run `muse`, `agy`,
   `codex` or `claude` once, or `copilot login`, `kiro-cli login`,
   `kimi login`, `vibe --setup`, `opencode auth login`, `grok login` or
   `devin auth login`. GoshCoder has no login for it and takes no key for
   it: `goshcoder auth set claude-code` says so.
2. `goshcoder providers` shows it as installed and says who pays.
3. Choose one of its models: `/model`, or `goshcoder -m claude-code/default`.
4. Work as you do with any model.

`<provider>/default` is whatever model the agent is set up to use. The other
models are the agent's own list: Muse Code, Codex and the eight protocol
agents say what they offer when a session starts, and GoshCoder keeps that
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
| Kimi Code CLI | the session's `model` option | the session's `thinking` option, where the model has levels (`low` to `max`) |
| Mistral Vibe | the session's `model` option | the session's `thinking` option |
| OpenCode | the session's `model` option (its values are `provider/model`) | the session's `effort` option |
| Grok Build | the session's `model` option | the session's `reasoning_effort` option (`minimal` to `xhigh`) |
| Devin | the option it lists for the model | the option it lists for thinking effort |

The eight protocol agents are read the same way: the option the agent marks
as its model or its thinking level, or else one with an id GoshCoder knows
(`model`; `thought_level`, `effortLevel`, `effort`, `reasoning_effort`,
`thinking`), and within it the value whose id or name is the level asked
for. Cognition says "ACP clients can select Devin models, thinking effort,
and speed through session configuration controls" and does not give their
ids, so with Devin a level that cannot be placed is left as the agent has
it, and asking for a model when it lists no model option fails with a
message that says so.

Changing the model in the middle of a conversation (`/model`, `Ctrl+L`)
continues the agent's session under the new model. With thinking off, no
level is sent and the agent uses its own.

What the agent says, thinks and does appears as it would for any model. Its
tool calls are shown under the names of GoshCoder's own tools where there is a
counterpart (a shell command as `bash`, a file change as `edit` or `write`,
with a diff where the agent reports one) and under the agent's own name
otherwise. Files inside the workspace are named from it. Calls an agent
makes together are recorded one after the other, in the order the agent
made them. Until 2.1.0 they were recorded in whichever order their results
arrived, so "ran the tests, then edited" could be recorded as "edited, then
ran the tests", and stale evidence read as fresh.

If the program is somewhere GoshCoder does not look, name it:
`GOSHCODER_MUSE_BIN`, `GOSHCODER_AGY_BIN`, `GOSHCODER_CODEX_BIN`,
`GOSHCODER_CLAUDE_BIN`, `GOSHCODER_COPILOT_BIN`, `GOSHCODER_KIRO_BIN`,
`GOSHCODER_KIMI_BIN`, `GOSHCODER_VIBE_BIN`, `GOSHCODER_OPENCODE_BIN`,
`GOSHCODER_GROK_BIN`, `GOSHCODER_DEVIN_BIN`. A protocol agent's program is
looked for on `PATH`, then in `~/.local/bin`, then where its installer is
known to put it (`~/.opencode/bin` for OpenCode, `~/.grok/bin` for Grok
Build). Whether an agent is installed is looked up at most every thirty
seconds, so one you have just installed can take that long to appear.

**Pictures.** A picture you attach (`@shot.png`; see [Use](#use)) goes to the
agent with the message it came with, in the form its interface has for one:
image content blocks for Claude Code, image input items for Codex, image
input parts for Muse Code, and the protocol's image blocks for the eight
protocol agents when they say their prompts take pictures. Kimi Code CLI,
Mistral Vibe and OpenCode document that theirs do. Grok Build does not say
so over this interface, so it is sent none. For Devin it is whatever the
agent says when it starts; its documentation does not state it for this
interface. An agent with no form for pictures is told there were some, and
so are you. Earlier pictures are not sent again, and a message with pictures
that you send while the agent is working is sent whole when the turn is
over.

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
| Kimi Code CLI | the options it offers: allow once, always allow, reject | asked in the conversation; answer with your next message |
| Mistral Vibe | the options it offers | asked in the conversation; answer with your next message |
| OpenCode | the options it offers, when your OpenCode permissions make it ask at all | asked in the conversation; answer with your next message |
| Grok Build | the options it offers | asked in the conversation; answer with your next message |
| Devin | the options it offers | asked in the conversation; answer with your next message |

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
- **"Ask" is the agent as it ordinarily runs, which is not the same for
  each.** As its vendor documents it: Kimi Code CLI reads without asking and
  asks before edits and commands; Mistral Vibe starts in its `accept-edits`
  policy ("Auto-approves file edits. Still asks for shell commands and other
  sensitive tools."); Grok Build runs only "Read-only tools and built-in
  read-only shell commands" unprompted; Devin's "read-only operations are
  auto-approved while writes and shell commands require your explicit
  approval". **OpenCode allows everything by default**: its base policy is
  `{ "action": "*", "resource": "*", "effect": "allow" }`, with reading
  `*.env` files the one thing it asks about
  ([permissions](https://opencode.ai/docs/permissions/)). GoshCoder's `ask`
  level leaves OpenCode as your own OpenCode configuration has it and cannot
  make it ask: with the defaults, it edits files and runs commands without a
  prompt reaching you. Set its permissions in OpenCode if you want to be
  asked.

Claude Code's prompts come back through its documented
`--permission-prompt-tool`: a tool on an MCP server the run starts. That
server is a second, short-lived GoshCoder (`goshcoder agent-relay`) which
passes each request to the one you are looking at over a loopback socket and
returns `allow` or `deny`. The same helper is how an agent consults the
[advisor](#as-the-advisor-and-with-the-advisor). See
[Security notes](#security-notes).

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
| Kimi Code CLI | the session's `auto` mode: "Never Ask mode: everything runs and is decided automatically; only plans in Plan mode wait for your review". Its `yolo` mode is not the one: for all its name it is "Ask When Needed mode", in which "risky actions, questions, and plans still ask" | nothing GoshCoder knows of. A session that does not offer `auto` fails the turn |
| Mistral Vibe | the session's `auto-approve` mode: "Skips approval prompts for every tool, including shell commands." | an administrator can turn the mode off (`enable_auto_approve=false`); the session then does not offer it, and the turn fails |
| OpenCode | nothing to switch: it already allows everything unless your own OpenCode permissions say otherwise (see **When the agent asks**). What those permissions make it ask is answered yes here | what your OpenCode permissions deny |
| Grok Build | started as `grok agent --always-approve stdio` ("Run without interactive tool-permission prompts. Alias: --yolo") | "deny rules and hooks still apply" |
| Devin | the session's Bypass Permissions mode, found by its name among the modes the session lists, since Cognition does not document their ids | nothing GoshCoder knows of. A session that does not offer the mode fails the turn |

- **With an agent, full permissions bring tools.** `goshcoder run` leaves
  tools off unless `-tools` is given, and an agent without tools is only
  consulted, read-only. `-yolo` with an agent's model therefore acts as
  though `-tools` were given too. `-yolo` with `-tools=false` is refused as
  a contradiction. It gives no other model any tools.
- **Where it does not apply.** A consultation (the advisor) and a Planner
  planning phase are read-only whatever this is set to. Turning it on while
  a plan is being made changes nothing until the plan is approved.
- **Antigravity's, Copilot CLI's and Grok Build's switches are for a whole
  run of the agent**, every session of it. So full-permission work is served
  by a run of its own, started with the flag, and a session that asks, plans
  or is consulted is never served by it. Changing the level moves the
  session between them (closed in one, continued in the other).
- **Kimi Code CLI's, Mistral Vibe's and Devin's are a mode of the
  session**, set when the work starts and put back to the mode the session
  began in when you return to `ask`. Devin also has a flag for it
  (`--permission-mode dangerous`: "All permission prompts are
  auto-approved."); GoshCoder does not pass it, because whether `devin acp`
  honours it is not documented.
- **Changing it mid-conversation** keeps the agent's session where the agent
  can carry it over (Claude Code, Codex and the eight protocol agents). Muse
  Code takes a permission profile only when a session starts, so it gets a
  new session, told the conversation so far. A session left at one level is
  never resumed later at the other.
- **A refused mode is a failed turn, not a lesser mode.** If the agent will
  not start in it, you see the agent's own message (Claude Code as root:
  "cannot be used with root/sudo privileges") and nothing runs. If a session
  of Kimi Code CLI, Mistral Vibe or Devin does not offer the mode, the turn
  fails saying that the agent "did not offer its mode for allowing
  everything" and that the work was not started with anything less, and no
  message is sent to the agent. GoshCoder does not quietly fall back to
  asking, and does not set anything to get round the refusal.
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
   answer with the plan: a title, and steps as a checklist. Antigravity,
   Kiro and OpenCode cannot be held to that from outside them. When an agent
   offers no mode for reading at all and does not ask before it changes
   things, the reply says so once while the plan is made. OpenCode does
   offer one (`plan`), so no such line appears for it, although that mode
   leaves the shell to your OpenCode permissions.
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

Each agent's own plan mode is used only to keep it from changing things
where the table says so, never for its planning workflow: the agents differ
in what theirs does, and this way a plan is the same thing in GoshCoder
whichever agent made it.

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
  | Kimi Code CLI | its own `/compact [instructions]`, sent as a message once it has listed the command |
  | Mistral Vibe | its own `/compact [instructions]`, sent the same way |
  | OpenCode | its own `/compact` ("/compact runs compaction"), sent the same way |
  | Grok Build | its own `/compact [context]`, sent the same way; it also compacts itself |
  | Devin | its own `/compact` ("Force conversation compaction"), sent the same way; it also compacts itself |

  Muse Code's and Codex's take no instructions, and you are told when yours
  were not used. What you write after `/compact` is sent to OpenCode and
  Devin with the command as it is to the others, but neither documents that
  its command reads it. An agent that takes its commands as messages is sent
  one only after it has listed it; until then, and for an agent with no such
  request, you are told that it cannot be asked. Before the first message
  there is no agent session, and so nothing to compact; the same is said of
  a session that has been put to rest (see **Sessions**) until your next
  message takes it up.
- **The context gauge** shows **active context occupancy** as reported by the
  agent against its effective context window: kept strictly separate from
  cumulative **session tokens** and from **subscription allowance**:
  - **Muse Code** pushes live active context occupancy and effective context
    window via `session/contextUsage` notifications (refreshed after both
    automatic agent-side compaction and GoshCoder-initiated `/compact`, which
    are reported distinctly by origin), falling back to `model/list`'s
    `contextLimit` before the first update. Cumulative session tokens come
    separately from `session/tokenUsage.cumulative`.
  - **Codex** reports per-turn active input context (`last`) separately from
    cumulative session tokens (`total`); an automatic or manual
    `contextCompaction` event invalidates the gauge (`UnknownAfterCompaction`)
    until the next turn reports fresh occupancy.
  - **Claude Code** reports live turn context from assistant turn usage
    separately from cumulative session tokens (`result.modelUsage`); a
    `compact_boundary` system frame invalidates the gauge until the next turn
    reports fresh post-compaction occupancy.
  - **ACP agents** (Antigravity, Copilot CLI, Kimi Code CLI, Mistral Vibe,
    OpenCode) report active context via `usage_update` notifications and
    cumulative session tokens separately via `PromptResponse.usage` (where
    reported); `/compact` invalidates cached occupancy until the next update.
    Kiro reports a percentage only. Grok Build and Devin do not expose context
    occupancy in a form GoshCoder reads. Until an agent reports its own window
    size, the denominator is the catalog's estimate.

### Stopping, and messages while it works

`Esc` stops the turn the way each agent documents: Muse Code and Codex are
sent an interrupt, the eight protocol agents a cancel, and Claude Code the
interrupt signal
(on Windows, where a signal cannot be sent, its run is ended and the session
is continued in a new one). An agent that has not stopped after eight seconds
is closed; your next message starts it again, told the conversation so far.
A message that arrives while the agent is still ending a turn it was told
to stop waits for that, within the same eight seconds: a turn that is
ending at that moment is not treated as one that refused to stop, and the
session is not closed over it.

A message you send while the agent is working joins the running turn for
Muse Code, Codex and Antigravity. For every other agent it is sent when the
turn is over and answered in the same reply: Claude Code takes one message
at a time; Kimi Code CLI, Mistral Vibe and OpenCode refuse a second prompt
while a turn runs; and for Copilot CLI, Kiro, Grok Build and Devin the
documentation read does not say what a second prompt does to a running
turn.

### Commands an agent leaves running

An agent can move a command to the background and end its turn ("the tests
are running, I will report"). Until 2.1.0 three things went wrong with
that. The call was recorded as finished the moment it was moved, and so as
a check that had passed. How the command really ended was thrown away. And
the agent's last words were taken as the end of its work, so a review was
asked for, and a Ralph loop moved on, with the tests still running. Now a
command left running is recorded as started, and what happens next depends
on whether the agent reports how it ends.

**Muse Code reports it, and GoshCoder follows it.** Muse Code marks the call
as running in the background (`background: true` on the call's item) and
reports its end either on the call's own item or as a
`backgroundTerminalCompletion` item that names the call; either is followed,
once. When Muse Code's turn ends with such a command still running, the run
does not end. GoshCoder waits, and the reply says so:

```text
> Muse Code ended its turn with `sh guest-tests.sh` still running in the background. Waiting for its result before going on; what it said above is a report on the way, not the end of the work.
```

- The command's end is recorded as a call of its own, under the name of the
  call that started it, with the argument `background_of` naming that call.
- Muse Code is then told the result in a turn GoshCoder starts for it. The
  message says who it is from:

  ```text
  This is Muse Code's front end, not the user. What you left running in the background when your last turn ended has been waited for:

  `sh guest-tests.sh` ended without error. Its output ended:
  guest tests: 3 passed

  Go on from there: deal with what it shows, then finish the work or say what is left.
  ```

- `Esc` stops the wait, as it stops a turn. The agent's session is kept and
  the command goes on running in it; if its end is reported later, it is
  recorded at the start of the agent's next turn. A message you send ends
  the wait too, and is then sent to the agent.
- The wait is given up after 30 minutes, since a command may be a server
  that never ends. A command given up on is **unconfirmed**: it is recorded
  as neither a pass nor a failure (`background_confirmed: false` on its
  record), the agent is told it `was still running after 30 minutes; nobody
  waited longer, and how it ends is not known here.`, the advisor is shown
  it as `started and left running; how it ended was never reported, so it
  is neither a pass nor a failure`, and it is not waited for again. If its
  end is reported after that, the report is not picked up: the command
  stays unconfirmed until it is run again to its end.
- A check's result is for the files as they were when the check started. A
  file changed while it ran makes the result stale, and the review that
  follows is refused until the check has been run again (see
  [At the end of a turn](#at-the-end-of-a-turn)).
- A session that left a command running is not put to rest for sitting
  unused (see **Sessions**).

**The other ten agents** do not report such ends through the interfaces
GoshCoder drives them by, or not in a form these drivers read. For them
GoshCoder reads the agent's own argument for running a command in the
background (`run_in_background`, as Claude Code's shell tool has it) and
records such a call as started, not as passed. Nothing waits for it. If a
final review comes due while it has no result, the agent is told once,
through the message that sends it back for evidence, to wait for it:

```text
`npm test` was started and is still running, so it has no result yet. Wait for it to finish and see how it ended.
```

After that the command no longer stands in the way of the review, and the
advisor is shown it as `started and still running; it has no result yet`.
What the agent then says about how it ended is the agent's word, and
reaches the advisor as that. The same command run again to its end
replaces the one left running.

One more sign is read from the command itself, for any primary, a model
that uses GoshCoder's own shell tool included: a command put in the
background with `&` (`cargo build &`, `nohup ./run-tests.sh > /tmp/log 2>&1
&`). The line returns at once, and nothing it returns says how the command
ended, so it is not recorded as a pass. It is shown to the advisor as
`started and left running; how it ended was never reported, so it is
neither a pass nor a failure`, and nothing waits for it. A line that also
runs something to its end (`npm run dev & sleep 3; npm run e2e`) is
followed for that: the server started behind it is not the check. Anything
else that leaves a process behind (a tool of the agent's own that detaches,
a script that forks) is not recognised.

One thing Muse Code may do is not handled: starting a turn by itself
when a background command ends (a "wake turn"). Its items would arrive
with no turn of GoshCoder's open, and only the command's end is read from
them.

How Muse Code reports the end of a background command is taken from the
type declarations in the SDK Meta publishes (`background`,
`backgroundTerminalCompletion`); the tests for it drive a stand-in written
from those.

A command started so that nothing can follow it is another matter:
`Start-Process` without `-Wait`, `Start-Job`, `cmd`'s `start`, or a trailing
`&`. The line that started it comes back at once, and nothing GoshCoder is
told says how it ended. Since 2.1.1 it is recorded as started, "neither a
pass nor a failure", and is never counted as a pass (until then
`Start-Process` was recorded as a check that had passed). See
[Evidence that goes stale](#evidence-that-goes-stale).

### Ralph loops on an agent

A [Ralph](#extensions) loop moves on when the model calls `ralph_done`. An
agent runs its own tools and cannot call it, so until 2.1.0 a loop on an
agent stopped after one turn. Now the end of the agent's turn is what moves
the loop on.

- **The next iteration is started for the agent.** When its turn ends,
  GoshCoder asks on the agent's behalf what the advisor's policy would ask
  before `ralph_done`, advances the loop and sends the next iteration's
  prompt. `/ralph start` and `/ralph resume` word the prompt for an agent.
  Instead of being told to call a tool it does not have, it reads:

  ```text
  Otherwise, end your turn when this iteration's work is done: the next iteration is started for you (you have no ralph_done tool to call). If you cannot go on without the user, say why and end with: <promise>BLOCKED</promise>
  ```

- **Each iteration's work is reviewed before the loop moves on, where the
  policy requires a review of work about to be reported**, as at the end of
  any turn of an agent: under Strict, every iteration that changed the
  code; under Balanced, once the loop has made four file changes, every
  iteration that changed the code since the last review. An iteration is
  not over while its review is owed. A review refused on stale evidence
  sends the agent back as described under
  [At the end of a turn](#at-the-end-of-a-turn), and a command the agent
  left running is waited for first (above). Two defects held a loop here
  that should have gone on, and 2.1.1 fixes both: an advisor that read the
  project before it answered was discarded
  ([As the advisor](#as-the-advisor-and-with-the-advisor)), and a test
  still running and writing its output kept the evidence "stale" for as
  long as it ran ([Evidence that goes stale](#evidence-that-goes-stale)).
- **A loop left to run is one task for the consultation limits**
  (`maxPerTask` 8 and `maxPerSession` 40 by default). Under Strict a long
  loop therefore reaches the limit, and stops for you when it does. You are
  told why, by the pause notice and by the loop:

  ```text
  The advisor is paused: A final review is required, but the limit of 8 advisor consultations for one task has been reached. Nothing more is asked of it until you decide: /advisor retry asks again, /advisor override allows what is waiting once, and the limits are set in /advisor.
  loop "x" is held at iteration N: something the session requires is owed before it goes on.
  ```

  The limits are settings. Raise them in `/advisor` (or with `/advisor set
  maxPerTask 30`) for a loop you mean to leave running, or choose a policy
  that reviews less often.
- **`<promise>BLOCKED</promise>`** in the agent's last reply pauses a manual
  Ralph loop (`paused x at iteration N: the agent says it cannot go on without
  you. /ralph resume x continues it.`). In Full Auto (2.4.3+), GoshCoder first
  triages the blocker against deterministic human authorization boundaries,
  authorized local Git checkpoint settings, and persisted mission scope before
  pausing, bounded by a two-attempt workspace-state anti-loop guard.
- **Two turns in a row in which the agent ran nothing** pause it as well:
  `paused x at iteration N: the agent ended 2 turns in a row without doing
  anything. /ralph resume x continues it.`
- **The iteration limit** stops it: `loop "x" stopped: max iterations (N)
  reached`.
- **`<promise>COMPLETE</promise>`** closes the loop once nothing is owed, as
  for every primary (see **Ralph** under [Extensions](#extensions)): the
  last iteration's work is reviewed first where the policy requires it.
- **A run you stop** is not reported as held by anything. The loop stays at
  its iteration.

With the advisor off, or under a policy that requires nothing at these
points, the loop simply moves on at the end of each turn, and the pauses and
the iteration limit are what stop it.

### Sessions

- A GoshCoder session has one agent session for the work, and a separate,
  read-only one if the same agent is also the advisor.
- Continuing a GoshCoder session (`-continue`, `/resume`) continues the
  agent's. GoshCoder remembers which agent session belongs to which of its
  own in `extensions/agent-sessions.json`: ids, a message count and a digest,
  nothing of the conversation.
- **An agent nothing is using is stopped.** An agent's program is often
  hundreds of megabytes, and until 1.3.0 it ran from its first turn until
  you left GoshCoder, even after you had moved to another model. Now a
  session that nothing has used for ten minutes, that has no turn in hand
  and (since 2.1.0) that left no command running in the background, is put
  to rest: closed, with what GoshCoder knows of it kept. Each
  program that no session is using any more is then stopped. Your next
  message to that agent starts it again and continues the agent's own
  session, sent only what is new, provided the conversation and the
  permission level are what they were; otherwise it starts a session as
  described below. The fullscreen interface looks once a minute; line mode
  and `goshcoder run` look when a request reaches an agent. A consultation's
  session that was put to rest is not taken up again: the next consultation
  opens its own.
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
- **Kimi Code CLI** uses a model of your own naming, with its key, in place
  of the account it is signed in to when `KIMI_MODEL_API_KEY` is set (with
  `KIMI_MODEL_NAME`), and whatever serves the address in `KIMI_CODE_BASE_URL`
  in place of Kimi Code's own service. GoshCoder says so for either. A plain
  `KIMI_API_KEY` is "not read automatically" by the CLI, so it changes
  nothing here; it is the `kimi-coding` provider's variable.
- **Mistral Vibe** uses a `MISTRAL_API_KEY` in the environment before the
  key it was set up with, and GoshCoder says so when that variable is set.
  It is also the `mistral` provider's variable, so it is often set for that.
  Separately, Mistral may count this use against a different allowance of
  the same account: see **The vendors' terms**.
- **OpenCode** pays through whichever provider you connected in it, and "A
  saved account takes precedence over an environment connection", so there
  is no one variable to show. Its `/login` row says "whatever OpenCode is
  connected to".
- **Grok Build** uses `XAI_API_KEY` only when it is not signed in. Its
  documented order, first to last, is `model.api_key`, `model.env_key`, the
  active session token, `XAI_API_KEY`
  ([enterprise](https://docs.grok.com/build/enterprise)). So the variable
  being set does not say who pays, and GoshCoder shows none. A key written
  into Grok Build's own model settings comes before its sign-in, and
  GoshCoder cannot see that.
- **Devin**'s protocol server uses the account of the key in
  `WINDSURF_API_KEY`, when that is set, before the one you signed in to with
  `devin auth login`. GoshCoder says so.

When a variable sends the work to a key, the first reply says so in the
conversation as well. When a plan's allowance runs out the turn fails with
the agent's message; GoshCoder does not switch to another account, another
provider or pay-as-you-go. Token counts are the agent's own figures; no
fabricated cost (`$0.0000 spent`) is shown on subscription or agent-login
sessions.

### Usage, allowance, Provider Usage and model identity reporting

Since 2.2.0 (and expanded with the compact **`PROVIDER USAGE`** section and
model-first coding-agent identity resolution in **2.3.4**), GoshCoder separates
distinct operational measurements in the sidebar and `/status` and never
conflates them:

- **Context occupancy:** active tokens currently occupying the model's context
  window versus its effective limit.
- **Session token consumption:** cumulative input, output, reasoning and cached
  tokens consumed during the current session (where reported).
- **Subscription allowance:** officially reported percentage consumed/remaining
  and live locally calculated reset countdowns across one or more plan windows
  (`window`, `weekly`, `5h`, `7d`). Models sharing the same verified
  `(provider, auth_scope)` account (for example Ember and Wonder Full on one
  Muse subscription, or Opus as Executor and Advisor on one Claude
  subscription) are deduplicated into one subscription account entry; distinct
  accounts and provider-reported model-specific quota buckets remain strictly
  separated.
- **Rate limits vs. exhaustion:** official request/token rate-limit windows or
  HTTP `429` `retry-after` windows reported by a provider. Temporary HTTP `429`
  rate limits are displayed separately and are **never** interpreted as proof
  that a subscription allowance is exhausted.
- **Metered API expenditure, task budget & official key balance (`2.3.4`):**
  per-model metered dollar spend aggregated across Executor, Advisor,
  Arbitrator, Summarizer, and Decision Engine without double-counting across
  role changes, context rotation, or session recovery. GoshCoder explicitly
  distinguishes: (1) configured **GoshCoder task budget** (e.g. `$100` task
  cap), (2) **known task expenditure**, (3) **current session expenditure**,
  (4) **unknown/unpriced costs** (explicitly flagged rather than misrepresented
  as a complete financial total), and (5) optional official **provider account
  / key balance** (such as OpenRouter `GET /api/v1/key`, refreshed off-thread
  on a bounded 5-minute TTL with 10-minute error backoff and never conflated
  with the configured task budget). Dollar spend is never fabricated on
  subscription/agent-login sessions.
- **Coding-agent model identity resolution (`2.3.4`):** coding-agent role cards
  display the actual resolved AI model prominently (for example `Astra 6.3`
  with delivery subtitle `Codex CLI · ChatGPT subscription` when
  `codex-cli/default` resolves to `gpt-6.3-astra`), distinguishing **verified
  runtime identity** from **configured identity** and explicitly reporting when
  runtime model identity cannot be verified. Discovery reads only official
  non-secret agent configs (`$CODEX_HOME/config.toml`, `~/.claude/settings.json`,
  `ANTHROPIC_MODEL`) and official live protocol metadata (`thread/start`,
  `turn/start`, `account/read`, Claude `system/init` / `result.modelUsage`,
  Muse `session/new` / `session/modelChanged`, ACP `session/new` /
  `current_model_update`) with zero hardcoded versions, zero credential reads,
  and zero extra billable inference calls.

GoshCoder only reads official protocol frames, documented RPC status calls, and
standard HTTP response headers. It never queries undocumented provider
endpoints, extracts stored agent credentials, scrapes account pages, or
invents remaining percentages or reset times. Missing quota values are shown as
`Allowance unavailable`, never as `0% remaining`.

| Agent / Provider | Subscription allowance / rate limits / balance | Official interface | Polling & refresh behavior | Unavailable fields |
| --- | --- | --- | --- | --- |
| **Muse Code** (`muse-code`) | Reported (`window` & `weekly` % remaining, reset time, tier, quota exhaustion) | `usage/read` RPC, `usage/changed` notification, `quota` error | Event-driven during turns; throttled (≥60 s) idle refresh only while session is open | Dollar spend (subscription) |
| **Codex** (`codex-cli`) | Reported (`5h` & `7d` windows, model-specific buckets, % remaining, reset time, plan type / ChatGPT billing) | `account/rateLimits/read` RPC, `account/rateLimits/updated` notification, `account/read` | Event-driven during turns; throttled (≥60 s) idle refresh only while session is open | Dollar spend (subscription) |
| **Claude Code** (`claude-code`) | Reported when emitted (`five_hour` / `seven_day` or active window utilization, reset time, status) | `rate_limit_event` stream-json event | Purely passive from turn output; **never** spawns background `claude -p` calls to poll | Pre-turn allowance before first event; dollar spend on subscription |
| **GitHub Copilot CLI** (`copilot-cli`) | Optional (`agentCapabilities.quota`: `quota/status` & `quota/status_update`); otherwise `Allowance unavailable` | ACP (`copilot --acp`) | Zero polling unless server advertises `agentCapabilities.quota` | Universal subscription quota (not in core ACP) |
| **Kimi Code CLI** (`kimi-cli`) | Optional (`agentCapabilities.quota`); otherwise `Allowance unavailable` | ACP (`kimi acp`) | Zero polling unless advertised | Universal subscription quota |
| **Mistral Vibe** (`mistral-vibe`) | Optional (`agentCapabilities.quota`); otherwise `Allowance unavailable` | ACP (`vibe-acp`) | Zero polling unless advertised | Universal subscription quota |
| **Grok Build** (`grok-build`) | Optional (`agentCapabilities.quota`); otherwise `Allowance unavailable` | ACP (`grok agent stdio`) | Zero polling unless advertised | Universal subscription quota; context occupancy |
| **Devin** (`devin-cli`) | Optional (`agentCapabilities.quota`); otherwise `Allowance unavailable` | ACP (`devin acp`) | Zero polling unless advertised | Universal subscription quota; context occupancy |
| **Antigravity** (`antigravity`) | Optional (`agentCapabilities.quota`); otherwise `Allowance unavailable` | ACP (`agy acp`) | Zero polling unless advertised | Universal subscription quota |
| **Kiro** (`kiro-cli`) | Optional (`agentCapabilities.quota`); otherwise `Allowance unavailable` | ACP (`kiro-cli acp`) | Zero polling unless advertised | Universal subscription quota; absolute token counts (% context only) |
| **OpenCode** (`opencode-cli`) | Optional (`agentCapabilities.quota`); otherwise `Allowance unavailable` | ACP (`opencode acp`) | Zero polling unless advertised | Universal subscription quota |
| **OpenRouter** (`openrouter`) | Per-model metered spend, rate-limit headers, and optional key limit/remaining via `GET /api/v1/key` | Standard HTTP response headers + official `GET /api/v1/key` | Off-thread bounded refresh (5-min TTL, 10-min error backoff, single in-flight guard, max 16 cached scopes); never blocks the TUI thread | Account-wide credit when a key has `limit: null` (reported honestly without inventing a cap) |
| **Other Native HTTP APIs** (`anthropic`, `openai`, `xai`, `mistral`, gateways, etc.) | Rate-limit headers when sent (`anthropic-ratelimit-unified-5h/7d-*`, `anthropic-ratelimit-*`, `x-ratelimit-*`, `retry-after`) | Standard HTTP response headers on success & error responses | Zero extra requests; cached per `(provider, auth_scope)` using a non-secret SHA-256 credential tag and cleared on `/login` / `/logout` | Plan/subscription allowance (API-key billing) |

Freshness is tracked explicitly: `current` (fresh snapshot), `cached` (within
TTL), `stale` (older than 5 minutes for subscription allowances or 10 minutes
for key balance, displayed with age), `unavailable`, temporary `rate-limited`
(with countdown), `exhausted` subscription allowance, and `exhausted`
configured task budget. In compact sidebar mode, `PROVIDER USAGE` uses only
spare vertical space below Lifecycle and collapses or yields to `F2` Expanded /
`F4` Narrow Overlay before any Engineering Team role is ever hidden. Usage
refresh errors never interrupt active coding turns, and cached data is strictly
isolated per provider and authentication scope so different accounts are never
combined.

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
| Kimi Code CLI | its `plan` mode ("Read-only planning; no tool execution."); every request for permission declined; told to change nothing | the agent's asking before edits and commands, each request declined here. Its `plan` mode is described more softly elsewhere in its documentation (it "will prioritize read-only tools", and Bash is "handled under the regular allow rules"), so the mode alone is not relied on |
| Mistral Vibe | its `ask` policy ("Asks before running any tool."), in which each request to read or to search is allowed once and every other is declined; told to change nothing | the agent's asking, answered here. Vibe has no planning mode, and says "Turning off edit and write_file isn't a read-only boundary" |
| OpenCode | its `plan` mode, which "denies edits except files under ~/.opencode/plan"; every request for permission declined; told to change nothing | nothing for the shell: in that mode "shell commands remain permission-controlled", and OpenCode's permissions allow them by default |
| Grok Build | its ask or plan mode where it lists one; otherwise its own asking before changes, with every request declined; told to change nothing | the agent's asking, if it asks over this interface as documented. It lists no modes when a session starts |
| Devin | its Plan mode ("Read-only tool access ensures no code is modified"); every request for permission declined; told to change nothing | the agent: the mode, and outside it the asking before writes and commands |

**Antigravity, Kiro and OpenCode cannot be held to reading from outside
them.** Antigravity and Kiro allow changes to files inside the workspace
without asking, by default, and neither documents a read-only mode or a flag
for one on this interface. OpenCode's `plan` mode stops edits and leaves the
shell to permissions that allow everything unless you changed them. A
consultation or a plan with one of the three relies on the instruction it is
given and on its own planning mode if it lists one; what it asks to do is
refused, but what it does without asking cannot be stopped here. While one
of the three makes a plan, the reply says this once. Prefer one of the
other eight as the advisor if that matters to you.

Of those eight, Muse Code, Codex, Claude Code and Copilot CLI are held by a
switch of their own that GoshCoder sets. Kimi Code CLI, Mistral Vibe, Grok
Build and Devin are held by their own asking, which GoshCoder answers no
(for Mistral Vibe: yes once to a read or a search, no to everything else).
That holds as far as those agents ask as their vendors document; Grok
Build's documented plan mode "gates edit tools, not the shell; bash can still
write via redirection", and its ask mode, in which "File edits, deletes, and
shell commands are refused", is not documented as something a client can
choose.

**Reading is what a consultation may do, and an agent that reads is heard.**
A consulting agent reads with tools of its own: Claude Code is started with
`Read`, `Glob` and `Grep` for exactly that. The bridge reports each call an
agent makes as a call already made, and until 2.1.1 the advisor took any
reply that carried one for "the advisor tried to call a tool": the advice
was discarded as `invalid-response`, and where the consultation was required
the session paused and a Ralph loop was held:

```text
Advisor: unavailable (invalid-response): The advisor tried to call a tool instead of giving advice; its reply was discarded. Gated work is paused until you decide.
```

That was GoshCoder refusing what the consultation permits. It was found with
Claude Code (Opus) advising Muse Code; the reply was thrown away unrecorded,
so which of the three tools it had used cannot be said afterwards. Mistral
Vibe as the advisor, which reads by asking, would have failed this way every
time.

Now the advisor follows the agent's turn through its reading to its answer,
and what the agent wrote is the advice. What counts as reading is decided
from each call as the bridge recorded it:

| The agent | Reading? |
| --- | --- |
| reads a file of the project | yes, unless the file holds credentials (`.env`, a key, anything under `.ssh`, `.aws` or `.gnupg`) or lies outside the project |
| searches (`Glob`, `Grep` and their like) | yes |
| runs a shell command | only when every command on its line is one known to only read (`cat`, `ls`, `head`, `grep`, `rg`, `wc`, `git diff`, `git log`, `git status`, `git show`, `find` without an action, `Get-Content`, `Get-ChildItem`, `Select-String`, `Get-FileHash` and their like), nothing is written and nothing is started |
| writes or edits a file, runs a build, a test, a script, the project's own code, anything that reaches another machine (`curl`), a `git` command that changes the repository or sends it somewhere, or a program GoshCoder does not know | no |
| uses a tool with no counterpart here | no |

When a reply comes with something that is not reading, the agent's turn is
stopped and the reply is not taken. The advisor is asked **once** more, and
told why:

```text
Advisor correction: your last reply was discarded, because you used a tool for more than reading the project (`edit` of src/lib.rs). In this consultation you may read the project's files and nothing else: nothing is to be changed or run, and files that hold credentials or lie outside the project are not yours to open. Do not use any tool now. Give your advice from the evidence already supplied to you above, and nothing else, in the format asked for.
```

If it then answers, the advice is passed on. If it does the same kind of
thing again, the consultation fails as `invalid-response`, as it did before
("…Both replies were discarded and no advice was taken."), and a required
consultation pauses the session, as it did before. The correction is made
once and is not one of the `retries` for transient failures. Nothing is
approved by a reply that was discarded. An agent that goes on reading
without answering is stopped after 40 calls and asked, once, to answer from
the evidence. A model that is the advisor is offered no tools at all;
if it writes a tool call it is corrected once in the same way.

You are told what happened, with the advice, and it is kept with the
consultation's record:

| Notice | When |
| --- | --- |
| `The advisor looked at the project itself while it answered, with its own reading tools: read notes.txt.` | the agent read before it answered |
| `The advisor's first reply was discarded: it used a tool of its own for more than reading the project (<what>). It was asked again and answered without tools.` | it did more than read, was corrected, and answered |
| `… That call was carried out before it could be refused (<what>): a consultation is not to change or run anything, so look at what it did.` | the same, where the agent could not be held to reading from outside and had already done it |

The last is the case of Antigravity, Kiro and OpenCode above, and it is why
it is said in so many words: GoshCoder can discard the advice and say what
was done; it cannot undo it. Nothing about how a consultation is started
changed in 2.1.1: the same switches, every request for permission declined,
no MCP servers.

The advice handed to the working model used to end "it was given without
access to the files or the ability to run anything". From an agent it now
ends "it was given by a coding agent in a session that is only for reading:
it may have read files in the project itself, and it was not to change or
run anything."

An agent that does the work can have any advisor, and the advisor is
reached two ways:

- **The agent asks it.** An agent runs its own tools and cannot call one of
  GoshCoder's, so with the advisor on it is given a tool of its own to
  consult with: `consult_advisor`, on the `goshcoder` MCP server that goes
  with its work (the helper described under
  [When the agent asks](#when-the-agent-asks)). The agent is told once, in
  the first message that goes with it, that the tool is there and what it
  is for. A consultation made this way is the same one any primary model
  makes, under the same limits per task and per session, and shows in the
  sidebar while it runs. Every agent is given it: the helper goes with the
  agent's work as one of its [MCP servers](#mcp-servers), and Claude Code's
  helper for permission questions offers the advisor too and may be called
  without asking. Whether an agent uses a tool it has is the agent's
  choice, and whether it asks you before calling it is the agent's rule.
- **GoshCoder asks for it.** When the agent's turn ends and the policy
  calls for a review (under Balanced, a turn that changed four or more
  files with no final review), GoshCoder consults the advisor on what the
  agent reported and the changes it recorded, and a `revise` is handed to
  the agent as its next message. A review that cannot rest on the evidence
  yet (the agent's checks ran before its last change, or one is still
  running) is not made and costs nothing. Since 2.1.0 the agent is then
  sent back to run its checks again, and the review is asked for again when
  it finishes, at most three times: see
  [At the end of a turn](#at-the-end-of-a-turn). Before, the refusal was
  shown as a notice and the run ended there. In a
  [Ralph loop](#ralph-loops-on-an-agent) the same review is made of each
  iteration's work before the loop moves on. With a small change under
  Balanced nothing is reviewed, which is the policy and not a fault;
  `/advisor` asks for a consultation at any time.

The holds the advisor places before a step do not apply, for the reason
above: nothing of the agent's passes through GoshCoder before it runs.

### What GoshCoder does and does not do

- It runs the program you installed, unmodified, through the interface its
  vendor documents for that, and says who it is (`goshcoder`) where the
  interface asks.
- It never reads, stores or sends an agent's credential, never signs in for
  it, never calls the protocol's `authenticate`, and never answers a request
  for a token.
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
  the unmodified Antigravity harness through its supported interfaces, such as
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
- **Moonshot AI (Kimi Code CLI).** `kimi acp` "communicates with an ACP
  client … via JSON-RPC over stdin/stdout"
  ([`kimi acp`](https://moonshotai.github.io/kimi-code/en/reference/kimi-acp)).
  The project's README says "Drive a Kimi Code CLI session straight from
  Zed, JetBrains, or any Agent Client Protocol client with `kimi acp`.", and
  its page on other agents lists, for the case "Embed Kimi Code into another
  client such as an IDE or custom client", "ACP via `kimi acp`"
  ([other agents](https://moonshotai.github.io/kimi-code/en/customization/other-agents)).
  The CLI is [MIT-licensed](https://github.com/MoonshotAI/kimi-code/blob/main/LICENSE).
  The subscription has rules of its own
  ([community guidelines](https://www.kimi.com/code/docs/en/kimi-code/community-guidelines.html)):
  "Kimi Code subscriptions are for interactive use only. We're compatible
  with mainstream coding tools and agent frameworks (Kimi CLI, VS Code,
  Claude Code, OpenCode, OpenClaw, etc.)"; "Don't spoof or alter client
  identity information"; and "Don't use Kimi Code for non-interactive
  automation … such as scripted batch execution or data annotation
  pipelines". GoshCoder runs the `kimi` program itself, with the sign-in it
  holds, and says it is `goshcoder`. Two things follow for you. Use
  `kimi-cli` with yourself at the keyboard: `goshcoder run` in a script or a
  scheduled job with a Kimi Code subscription is the non-interactive
  automation those rules exclude. And GoshCoder is not one of the tools the
  list names; "etc." is as far as the text goes.
- **Mistral (Mistral Vibe).** "Vibe implements the Agent Client Protocol
  (ACP) and is published in the ACP registry. This means you can run Vibe in
  ACP-compatible clients outside the CLI, the VS Code extension, and Vibe
  Code Web."
  ([Vibe in other clients](https://docs.mistral.ai/vibe/code/use-vibe-in-other-ides)).
  Vibe is Apache-2.0 licensed. Two open points. First, how it is counted:
  "Usage made through non-Mistral products, such as third-party coding tools
  and harnesses, counts toward the API monthly usage."
  ([Subscriptions](https://docs.mistral.ai/admin/billing-usage/subscriptions)),
  and `vibe-acp` forwards the name the client gives for itself, here
  `goshcoder`, to Mistral's backend. So work done through GoshCoder may be
  counted as API usage of your plan and not as Vibe usage, and "Free mode
  includes only Vibe usage." Whether Mistral counts it that way was not
  tried. Second, Mistral's consumer terms say not to "Integrate or combine
  the Mistral AI Products with any products you may offer or make available
  to third parties … without our prior written authorization"
  ([terms](https://legal.mistral.ai/terms/eu-consumers-terms-of-service)).
  Whether that reaches a program that starts the open-source CLI on the
  user's own computer is unclear from the text; it is a question for whoever
  distributes GoshCoder.
- **OpenCode.** `opencode acp` speaks "newline-delimited JSON-RPC messages
  over stdin and stdout, using ACP protocol version 1", and the same page
  says "Other ACP clients use the same command and `acp` argument" and "This
  section is for ACP client authors."
  ([ACP](https://opencode.ai/docs/cli/acp/)). OpenCode is
  [MIT-licensed](https://github.com/anomalyco/opencode/blob/dev/LICENSE),
  and its [terms of service](https://opencode.ai/legal/terms-of-service)
  (dated 25 November 2026) leave the program under that licence and forbid
  reselling accounts, keys or credits of its hosted services. Of those
  services: "OpenCode Go is designed for OpenCode and other coding agents
  that produce similar types of requests."
  ([OpenCode Go](https://opencode.ai/docs/console/go/)), and "Free-tier chat
  models are only available from within OpenCode." Here they are used from
  within OpenCode, which is the program that runs. What OpenCode is
  connected to otherwise (an Anthropic, OpenAI or other account) has that
  provider's terms.
- **xAI (Grok Build).** `grok agent stdio` "runs Grok as an ACP agent over
  JSON-RPC on stdin/stdout."
  ([Headless scripting](https://docs.grok.com/build/cli/headless-scripting));
  "Run grok agent stdio as an ACP server for any ACP client"
  ([JetBrains](https://docs.grok.com/build/agents-window/integrations/jetbrains)),
  and xAI's documentation says "ACP usage is billed like any other agent
  usage on your Grok Build plan."
  "Use it interactively, headlessly in scripts or bots, or through the Agent
  Client Protocol (ACP) in other apps"
  ([overview](https://docs.grok.com/build/overview.md)), and "Grok Build
  also provides full ACP support to build your own bots and agent
  orchestration apps"
  ([announcement](https://grok.com/news/grok-build-cli)). What could not be
  settled: **xAI's legal pages could not be read** when this was written
  (they answered 403), so nothing here is checked against xAI's terms of
  service. The protocol's registry lists Grok Build as proprietary, under
  Cursor's and xAI's terms; a source tree is public under Apache-2.0 at
  `github.com/xai-org/grok-build`, and whether it matches the shipped
  program is unclear. The page on usage limits speaks of "eligible
  first-party usage only across supported Grok and Cursor surfaces"
  ([usage limits](https://docs.grok.com/x-subscription/usage-limits.md));
  how that sits with the sentence about ACP billing above is xAI's to say.
  GoshCoder runs the `grok` program itself and does not bundle or modify it.
- **Cognition (Devin).** The Devin CLI is "a local coding agent that runs
  directly in your terminal"
  ([Devin CLI](https://docs.devin.ai/cli/index.md)), and `devin acp` "speaks
  JSON-RPC over stdin/stdout and is not meant to be run interactively"
  ([commands](https://docs.devin.ai/cli/reference/commands.md)).
  Cognition's documentation says the CLI "can be launched as an Agent Client
  Protocol server by ACP-aware editors", and its changelog records "Improved
  authentication in third-party ACP clients, including JetBrains and Zed"
  ([changelog](https://docs.devin.ai/cli/changelog/stable.md)). The CLI is
  proprietary. The
  [Platform Terms of Service](https://cognition.com/legal/platform-terms-of-service)
  (16 November 2026) have no clause limiting which client may be used; they
  forbid reverse engineering, building competing products and sharing access
  with people who are not authorised users, and they anticipate use with
  "IDEs, IDE Plugins not provided by Licensor, GitHub, Web Search, MCP
  Servers, APIs". GoshCoder does not bundle or modify the CLI. **One open
  point on sign-in.** Cognition's documentation says "The ACP server reads
  credentials from `WINDSURF_API_KEY` if set, otherwise from the credentials
  stored by `devin auth login`. It can also accept credentials at runtime
  via the ACP `authenticate` request." GoshCoder relies on the stored
  sign-in and never
  calls `authenticate`. But a changelog entry of April 2026 reads "Fixed ACP
  sessions to require host-provided credentials instead of silently falling
  back to local CLI credentials". If that describes the current program, a
  session GoshCoder opens may be refused as not signed in although `devin
  auth login` succeeded. Which of the two holds has not been tried.

### How the agents are tested

| | How |
| --- | --- |
| Each interface's requests, events, approvals, questions, interrupts, failures, resumed sessions | unit tests against an in-memory agent that speaks the interface |
| The bridge: one turn across several requests, ordering, asking, declining with nobody there, cancelling, lost agents, continued and forgotten sessions, deferred messages, a session put to rest and taken up again | unit tests with a scripted driver |
| The permission helper: the MCP server, the socket, the token, cancelled calls | unit tests over real pipes and sockets |
| Full permissions (each agent's own mode, the separate run of an agent that takes a flag, tools brought with it, the contradiction with `-tools=false`), planning's read-only phase, compaction on request, context sizes, a model or level changed mid-conversation | unit tests of the bridge, of each driver and of the flags |
| The advisor's review of an agent's plan before the user's | unit test with scripted primary and advisor |
| The shipped binary with each of the eleven agents: work, a declined step, a consultation, signed out, out of allowance, not installed, full permissions as each agent's own mode (and a mode that is refused, or that the session does not offer, failing rather than falling back), a consultation held to reading by an agent's own asking, a plan turned back then approved and carried out, the model and thinking level asked for | `tests/driven_agents.rs` against the eleven stand-ins in `tests/agents/programs` (Unix, needs `python3`) |
| The fullscreen interface with an agent: prompts, questions, typed answers, `Esc`, the model list, the advisor in both directions, a plan reviewed, `/compact`, the context gauge, a model changed mid-conversation | by hand, against the stand-ins of the six agents 1.2.0 had. The five added in 1.3.0 go through the same driver as three of those six and are covered by the end-to-end suite above |
| Pictures: what is attached and what is not, and the form each agent is sent them in | unit tests, and the end-to-end suite reading what each stand-in received |
| The saved full-permissions setting: that it applies, gives way to a flag, brings no tools, and cannot be planted by a project | unit tests and the end-to-end suite |
| A command left running: the wait for its end (the result handed on to the agent, also when the wait ends while the next request is already asking; the wait stopped; the wait given up; an agent that reports no ends); Muse Code's call followed to its end, reported either way; an agent's calls recorded in the order it made them | unit tests of the bridge with a scripted driver (`src/agents.rs`), of the Muse Code driver against its in-memory agent (`src/agents_muse.rs`) and of the agent loop (`src/agent.rs`) |
| A Ralph loop under Strict on a coding agent, unattended: tests left running, the wait, the review refused on stale evidence, the agent sent back, the review made, the next iteration started, the loop closed | `a_loop_under_strict_goes_from_background_tests_to_its_next_iteration_unattended` in `tests/driven_agents.rs`, with the `muse` stand-in doing the work and the `claude` stand-in advising. The other end-of-turn and loop tests are listed under the [advisor](#how-the-advisor-is-tested) |
| The same for every agent: under Strict in a Ralph loop, the review refused on stale evidence, the agent sent back, the tests run again, the review made, the loop moved on and closed, unattended | `every_agent_is_sent_back_for_fresh_evidence_reviewed_and_its_loop_moved_on` in `tests/driven_agents.rs`, through each of the eleven stand-ins in turn with another agent advising. What a turn's end does is decided above the bridges; only the wait for a command left running is Muse Code's |
| A consulting agent that reads the project with its own tools before it answers, each of the eleven in turn as the advisor; and one that changes a file in a consultation, corrected once, its first reply discarded and the user told | `every_agent_as_the_advisor_may_read_the_project_before_it_answers` and `an_advisor_that_changes_a_file_is_corrected_and_the_user_is_told` in `tests/driven_agents.rs`; the rule for what is reading, the single correction and its bound in unit tests (`src/advisor.rs`) |
| A Ralph loop under Strict on Windows-style commands while a test goes on writing build output: PowerShell lines with `\` paths, the real tests logged under ignored `build\`, the evidence copied into `docs\` and hashed, the agent's own four requests for the review refused at no cost, one send-back, the review, the loop closed | `a_loop_goes_on_while_a_running_test_keeps_writing_ignored_build_output` in `tests/driven_agents.rs`: the `muse` stand-in does the work in a git repository that ignores `build/`, the `claude` stand-in advises, and a real process writes under `build/` every 20 ms until after the run has ended |
| **In real use** | Muse Code doing the work with Claude Code (Opus) advising through its own sign-in, on Windows in PowerShell, with full permissions, under the Strict policy in a Ralph loop, on a real project. The two defects fixed in 2.1.1 were found there and nowhere else. The automated rows above drive stand-ins written from each vendor's documentation, through the shipped binary |
| Windows | built in CI, where the unit tests run, among them the ones that read Windows command lines and paths. The suite through the shipped binary is for Linux and macOS (`#![cfg(unix)]`) and does not run there. In real use as above |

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

For the five added in 1.3.0, written from the documentation of Kimi Code
2.9.1, Mistral Vibe 3.2.2 and OpenCode 2.5.0, and of Grok Build and the
Devin CLI as published on 2026-12-09:

- **Devin** documents neither the ids of its modes and options nor the
  protocol version it speaks, and its changelog leaves open whether a
  session opens on the stored sign-in (see **The vendors' terms**).
  GoshCoder finds its modes by name.
- **Grok Build** lists no modes when a session starts and does not say its
  prompts take pictures; how it asks for permission over this interface
  without `--always-approve` is described for its own interface, not for
  this one.
- **OpenCode** asks about almost nothing unless you configure it to, so the
  `ask` level and the read-only phases rest on your OpenCode permissions.
- **Mistral Vibe** has no mode that cannot change anything; reading is held
  by its asking before every tool. Mistral may count the use as API usage.
- **Kimi Code CLI**'s subscription is "for interactive use only".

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
`/model` offers can advise, and nothing is hard-coded. A provider that has no
credentials yet is listed with what to do about it (`/login <provider>`); a
model that cannot advise is listed with the reason.

The advisor uses the credentials GoshCoder already has. A provider reached
with an API key, through a gateway or with cloud credentials advises exactly
as it works as a primary model, through the same request path, and needs no
key of its own merely because it advises. A subscription advises through its
own agent (`codex-cli`, `copilot-cli`, `claude-code`, `grok-build`,
`kimi-cli`, `muse-code` and the rest), read-only: see
[As the advisor, and with the advisor](#as-the-advisor-and-with-the-advisor).

An advisor that an earlier version set up on a sign-in GoshCoder no longer
performs is not moved to an API key. The old settings still load, and the
check fails in plain words until you choose again:

- on a provider that is gone (`openai-codex`, `github-copilot`, `grok-cli`,
  `meta-muse`): `The advisor model openai-codex/gpt-5.5 is not in the
  catalog any more.`, then where the plan went (the sentence under
  [Use](#use)), then `Open /advisor and choose another.`;
- pinned to the sign-in (`"auth": "oauth-login"`) of `xai`, `kimi-coding`,
  `anthropic` or `meta`, with the login still in `auth.json`: `The advisor's
  provider xai has no credentials GoshCoder can use.`, the retired-login
  message, and `Or choose another advisor in /advisor.`;
- the same settings after `goshcoder auth logout`, with a key in the
  environment: the provider now resolves to the key, which is not what the
  advisor was set to use, so the consultation is refused (`auth-mismatch`)
  and nothing is sent until you choose the key by name in `/advisor`.

The credential is **pinned**. When a provider can be reached more than one way
(OpenRouter's stored login beside an `OPENROUTER_API_KEY` in the
environment, say), "Sign-in and billing" lists what exists and you choose;
the choice is saved as `auth`
(`oauth-login` for a login stored in `auth.json`, `stored-key`,
`environment`, `gateway` or `ambient`, and `agent-login` for a coding agent
GoshCoder runs). Every consultation checks that the provider still resolves
to that source and is refused (`auth-mismatch`) when it does not. A
credential that goes away is an error you see, never a silent charge to a key
that happened to be in the environment. The connection test, the status
report and every advice card name the source: API key, gateway, cloud
account or a coding agent's own sign-in. OpenRouter's stored login is named
for what it is, `stored login that issues an API key (metered API usage)`. A
login another tool stored, which GoshCoder cannot make itself (`radius`), is
`login stored in auth.json (the plan of the account it signed in to)`.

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
call goes through once the consultation has happened. A `write` or `edit`
is held as a file change only when it changes the project's code: one to a
temporary file, to a tool's own bookkeeping (`.ralph/task.md`) or to ignored
build output is not, though a risk its path carries still counts (see
[What counts as a change to the code](#what-counts-as-a-change-to-the-code)).

| Trigger (`triggers.*`) | A consultation is required when | Threshold (`thresholds.*`, balanced / strict) |
| --- | --- | --- |
| `planning` | the task is about to make this many file changes and has not consulted at all | `substantialEdits` 4 / 1 |
| `multiSubsystem` | the task's changes reach this many areas of the project | `subsystemSpread` 3 / 2 |
| `debugging` | the same check has failed this many times in a row | `failureStreak` 3 / 2 |
| `regression` | a check that passed earlier in the task now fails | - |
| `highRisk` | a high-risk command or path is next (below) | - |
| `finalReview` | the task has made at least this many file changes and its turn ends with no final review, or with files changed since one | `substantialEdits` 4 / 1 |
| `planReview` | the Planner submits a plan the advisor has not seen since it last changed | - |
| `ralphCheckpoint` | this many Ralph iterations in a row ended without progress (no file change, or a failing check) | `ralphStall` 2 / 1 |
| `stageCheckpoint` (strict) | this many file changes since the last consultation | `stageInterval` 12 / 8 |
| `response` | an advisor's `revise` or `escalate` has not been answered | - |
| `architecture` | not detected: it only changes what the primary model is told | - |

So under Balanced the primary model is told to consult before it starts on
anything non-trivial, and is made to before its fourth file change; under
Strict, before its first. The final review is asked for with a message of its
own at the end of the turn, shown in the transcript as an `advisor gate` line;
what happens when that review cannot be made yet is under
[At the end of a turn](#at-the-end-of-a-turn).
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

Consecutive `revise` verdicts do not automatically mean a deadlock. Since
2.2.0, GoshCoder inspects recorded evidence and actual workspace progress
before advancing the standoff counter:

- **Not counted as a deadlock:** an executor that adopted advice and made
  corrective file edits or ran new checks, an executor awaiting background test
  results, or an advisor raising a genuinely new defect after earlier changes.
  An overall safety cap (`3 × maxRevisionRounds`) still bounds runaway revision
  loops without stalling productive corrective work.
- **Counted toward a genuine deadlock:** repeated `revise` verdicts with no
  meaningful file/check progress, explicit rejection of advisory guidance
  (`reject` / `adopt_partly`), or repeated conflicting technical positions.

An adopted recommendation, a `proceed`, or any message from you resets the
count. At `maxRevisionRounds` (default 3):

- **When the Independent Arbitrator is off (the default):** the exchange stops
  as before: nothing more is sent to the advisor, gated work is held, the
  primary model is told to stop, and you are shown both positions, the
  advisor's unresolved risks and requested verification, the evidence GoshCoder
  itself recorded, and your options:
  - reply with a decision or an instruction;
  - `/advisor override`: continue with the primary model's approach, recorded
    as an override;
  - `/advisor retry`: allow the same number of rounds again;
  - `/advisor off`;
  - or leave it stopped.
- **When the Independent Arbitrator is on:** GoshCoder evaluates arbitration
  eligibility and, if the deadlock is a routine technical dispute within
  authorized scope, invokes the configured read-only arbitrator (below).

### Independent arbitrator

Since 2.2.0, GoshCoder supports an optional third model role: **Independent
Arbitrator**, designed so extended autonomous sessions (such as overnight
8-12 hour Ralph loops) do not halt on routine technical disagreements between
the primary executor and the advisor.

#### Three-role architecture

| Role | Responsibility | Active during normal work? |
| --- | --- | --- |
| **Primary executor** | Implementation, tool execution, testing, debugging, documentation, delivery | Yes |
| **Advisor** | Plan review, architectural guidance, risk checks, debugging help, final verification | At policy checkpoints |
| **Independent arbitrator** | Exclusively resolves genuine unresolved technical deadlocks between executor and advisor | **No; strictly dormant** |

The arbitrator is never a continuously running coding agent. It does not edit
files, execute arbitrary shell commands, or expand project scope. It reuses
GoshCoder's catalog, provider protocols, external agent bridges, credential
redactor, and auth/billing pinning; supporting native API models, gateways,
and read-only-enforced coding agents across any provider family without
hardcoded model names.

#### Arbitration versus advisor fallback

Arbitration and advisor fallback are strictly separate mechanisms:

- **Arbitration** resolves a genuine technical disagreement between the
  primary executor and the advisor.
- **Advisor fallback** (`onUnavailable: fallback`) handles an unavailable
  advisor (exhausted quota, expired auth, provider outage, persistent network
  failure, repeated timeout, invalid response).

GoshCoder never silently substitutes the arbitrator as a fallback advisor,
never rotates accounts, and never silently switches from subscription usage to
metered API billing.

#### Evidence package and two-step review

When arbitration triggers, GoshCoder constructs a bounded, redacted evidence
package containing:

- Original user requirements and authorized workspace/trust scope.
- Relevant architectural constraints and project instructions.
- The executor's position (proposed approach, alternatives, recorded responses).
- The advisor's position and outstanding objections/gates.
- Relevant working-tree diff, workspace state, and named file excerpts.
- Objective evidence clearly separated from model assertions: confirmed checks,
  failed or pending checks, and evidence freshness status.
- Prior attempts to resolve the dispute and applicable safety constraints.

All values in `auth.json`, credential environment variables, and key-shaped
strings are stripped by `Redactor`, and secret files (`.env`, private keys,
etc.) are never attached. When `independentReview` is enabled (`significant` or
`always`), the arbitrator runs in two steps: first writing an independent
assessment from the objective evidence alone, then seeing both models'
positions to render its verdict.

#### Structured verdicts and applying decisions

The arbitrator must return either the strict 8-section structured format or a
strict JSON object with the same fields, choosing one of six outcomes:

| Outcome | Effect when valid and within safety boundaries |
| --- | --- |
| `uphold_advisor` | Lifts standoff pause, keeps `Gate::FinalReview` and fresh verification required, queues corrective actions to executor |
| `uphold_executor` | Records justification; proceeds **only** if no failed, stale, or unverified checks and no additional verification are pending; otherwise preserves mandatory verification |
| `require_corrective_work` | Lifts standoff pause, sends concrete corrective actions and required verification to executor, requires fresh review before completion |
| `recommend_alternative` | Lifts standoff pause, sends bounded alternative approach and required verification to executor, requires fresh review |
| `require_additional_evidence` | Lifts standoff pause, sends required tests/evidence collection to executor, requires fresh review |
| `escalate_to_user` | Keeps standoff paused for the user's decision |

Every verdict requires technical reasoning, supporting evidence, outstanding
risks, required corrective actions (for corrective/alternative outcomes),
required verification, `may_continue`, and `needs_human_authorization`.
Arbitrator output is treated as **untrusted model-generated advice**, never
privileged system instructions. Malformed, partial, unsupported, or
contradictory verdicts (such as `escalate_to_user` with `may_continue=yes`)
always **fail closed** to pausing for the user and are never treated as
approval.

Decisions are bound to `(dispute_key, evidence_stamp)`. A materially changed
implementation or new test failure can be reconsidered, but an identical
unchanged dispute will not repeatedly consume arbitration requests.

#### Hard safety boundaries

The arbitrator can resolve ordinary engineering trade-offs inside authorized
scope, and can **never** override:

- User approval requirements (`requireApproval` on high-risk operations) or an
  advisor `escalate` verdict.
- Workspace confinement, agent permission modes, or `/trust` project trust.
- Provider security restrictions, subscription usage limits, or pinned
  authentication/billing sources.
- Credential protection and secret redaction.
- Mandatory verification: an arbitrator **cannot** turn a failed test into a
  passed test, waive stale checks, or declare unverified code changes verified.
- Explicit user instructions, destructive approvals, or external/hardware
  authorizations.

**Read-only agent enforcement:** external coding agents that cannot guarantee
read-only behavior through supported interfaces (`antigravity`, `kiro-cli`,
`opencode-cli`) are **refused** as arbitrators both in configuration and at
session start (`holds_to_reading()` check). Muse Code (`denyUnmatched` +
`:read-only`, enforced even on resume fallback), Codex (`sandbox: read-only`),
Claude Code (`Read`/`Glob`/`Grep` only), Copilot CLI (`--deny-tool=shell
--deny-tool=write`), and asking-enforced agents (`kimi-cli`, `mistral-vibe`,
`grok-build`, `devin-cli`) are permitted subject to their documented read-only
guards.

#### Ralph integration, durability and cancellation

- A Ralph iteration never completes while arbitration, corrective work,
  mandatory verification, or advisory objections remain unresolved.
- When the Arbitrator's verdict permits work to continue, GoshCoder
  automatically continues the active Ralph iteration, runs fresh verification,
  and advances to the next iteration once the advisor confirms the fresh
  evidence.
- Loop identity, iteration number, held `<promise>COMPLETE</promise>` claim
  (`claimedIteration`), pending objections, consultation and arbitration
  budgets, standoff state, and arbitration history persist across context
  compaction, session continuation (`-continue` / `/resume`), application
  restart, and external agent restarts. Reopening a session never resets
  budgets or unresolved dispute state.
- Pressing `Esc`, `Ctrl+C`, `/advisor cancel`, or leaving chat cancels any
  in-flight arbitration immediately and prevents any post-cancel follow-up turn.

#### Arbitrator settings and defaults

| Setting (`arbitrator.*`) | Default | Range / Values |
| --- | --- | --- |
| `enabled` | `false` | `true` / `false` (off until explicitly enabled) |
| `provider` | `""` | Any catalog provider (excluding non-read-only agents) |
| `model` | `""` | Any model on `provider` (discovered from catalog) |
| `auth` | pinned | `oauth-login`, `stored-key`, `environment`, `gateway`, `ambient`, `agent-login` |
| `thinking` | unset | Model-supported reasoning effort |
| `maxPerTask` | `5` | `1–50` |
| `maxPerSession` | `10` | `1–100` |
| `maxAttemptsPerDispute` | `1` | `1–3` |
| `timeoutSeconds` | `180` | `10–1,800` |
| `onUnavailable` | `pause` | `pause` (pause for user) or `escalate` (escalate directly to user) |

### Evidence that goes stale

GoshCoder keeps its own record of the task: every change to the project's
code, and every check (test, build, lint command) with its result and when it
ran relative to the changes. From that:

- a check that ran before the latest change is stale, and the status
  report, the sidebar and the advisor's context say so;
- a `final_verification` consultation is refused before it is sent
  (`not-ready`, no request made, nothing counted against the limits) when
  the newest check predates the latest change, or when a check was started
  and is still running and the primary has not yet been told to wait for
  it. The primary model is then sent back to put the evidence right: see
  [At the end of a turn](#at-the-end-of-a-turn);
- a final review covers the files as they were. Any change after it makes it
  stale and a new one due;
- a check an agent started and left running (see
  [Commands an agent leaves running](#commands-an-agent-leaves-running))
  counts as started when it starts, and as a result only when its end is
  confirmed. The result is then for the files as they were when the check
  started: a file changed while it ran makes it stale like any other;
- a change made by something GoshCoder did not see as a change (a script, an
  editor in another window) is caught by comparing the working tree through
  git before a review is relied on. Outside a git repository this check does
  not exist.

Freshness is conservative: any change to the code makes every earlier check
stale, because GoshCoder does not know which test covers which file. It is
not complete: a command that changes files in a way the patterns do not
recognise is seen only through git, and outside a repository not at all.

**What a check is.** GoshCoder reads each command line by pattern, without
running anything and without being told which shell it is for: a POSIX
shell's, PowerShell's and `cmd`'s are all read. A command it does not know
is followed as a check, which is what lets `./run-guest-tests.sh` or
`.\run-guest-tests.ps1` count. Some things are never checks, however they
end (2.1.1; until then all of these were recorded as checks, and a zero
exit as a pass):

- managing files: `cp`, `mv`, `rm`, `mkdir`, `chmod`, `copy`, `move`, `del`,
  `Copy-Item`, `Move-Item`, `Remove-Item`, `New-Item` and their like;
- hashing them: `sha256sum`, `md5sum`, `shasum`, `certutil`, `Get-FileHash`.
  A hash says a file is what it is, and nothing about whether the code
  works;
- looking things up and saying them: `cat`, `ls`, `grep`, `dir`, `type`,
  `where`, and PowerShell's `Get-`, `Select-`, `Where-`, `Sort-`,
  `Measure-`, `Format-`, `Write-`, `Out-`, `ConvertTo-` commands and
  `Test-Path`;
- version control: `git`, whatever it is asked to do.

PowerShell statements are read as what they are: `$out = python -m unittest`
runs the tests; a value on its own (`"python exit=$LASTEXITCODE"`,
`$LASTEXITCODE`), the head of a loop and a brace run nothing. `wsl …`,
`cmd /c …`, `powershell -Command …` and `bash -c …` are read as the command
they run.

**Whose exit status it is.** A line's exit status is its last command's.
A check followed by other commands that run whatever it did (`;`, a new
line, `||`, a pipe) has not reported its own, unless the line hands it on:
`&&` to the end of the line, `set -e` at its head, `; exit $?`,
`|| exit 1`, or PowerShell's `if ($LASTEXITCODE -ne 0) { exit … }`. Until
2.1.1 only a pipe was treated so, and `cargo test; echo done` passed on the
strength of `echo`. Where the status is not the check's own, its result is
read from its output: the failure lines of the common tools, and a status
the line printed for itself (`exit=1`, `python exit=1`, `rc=2`,
`exit code: 1`). When nothing there says it failed, the advisor is told
exactly that and no more:

```text
`python -m unittest`: no failure seen in its output (its own exit status was not reported: it was piped on, or other commands ran after it) on its last run; current: no file has changed since
```

**Started and not waited for.** `Start-Process` without `-Wait`,
`Start-Job`, `cmd`'s `start` and a trailing `&` come back at once. What they
started is recorded as "started and left running; how it ended was never
reported, so it is neither a pass nor a failure".

**The state of the files.** The comparison through git is of a fingerprint:
the commit, the whole of the tracked changes, and the name, size and
modification time of each new file git does not track. Files git ignores
are in none of it. Since 2.1.1 a new file that is output and not the
project's (the next section says which) is left out too: a test still
running goes on writing its log and its results, and until then each look
at the files found them "changed" and made the checks stale again, for as
long as the test ran.

### What counts as a change to the code

Until 2.1.0 every write counted. A script written to `/tmp`, a Ralph loop's
task file or a log under `target/` made tests that had just passed stale, and
counted toward the changes that make a review due. Now only a change to the
project's code does either. Not counted:

- **A temporary file outside the workspace**: a path under `/tmp`,
  `/var/tmp`, `/private/tmp`, `/var/folders`, `/dev/shm`, a Windows
  `…\AppData\Local\Temp`, or the system's own temporary directory.
- **Bookkeeping of the tools at work**, at the top of the workspace: `.git`,
  `.ralph`, `.goshcoder`, `.pi`, and the coding agents' own directories
  (`.muse`, `.claude`, `.codex`, `.gemini`, `.antigravity`, `.agy`, `.kiro`,
  `.kimi`, `.vibe`, `.opencode`, `.grok`, `.devin`, `.copilot`). `.github`
  is not bookkeeping. The same paths are left out of the git comparison
  that catches changes nobody recorded.
- **Build and test output that is not the project's to keep**: a path that
  reads as output (under `target`, `node_modules`, `dist`, `build`, `out`,
  `obj`, `coverage`, `__pycache__`, `.pytest_cache`, `logs` and the like,
  or ending `.log`, `.pyc`, `.o`, `.class` and a few more) **and** of which
  git says one of three things:

  | Git says | Example |
  | --- | --- |
  | the project ignores it (`git check-ignore`) | `build/out/run.log` with `build/` in `.gitignore` |
  | it lies in a directory of that kind in which the project tracks no file at all (`git ls-files`) | `build/out/result.json` where nothing under `build/` was ever committed |
  | it is a file of that kind which the project does not track | `asan.4242.log` at the top of the workspace |

  2.1.0 had the first only. Both halves are required: `.env` is ignored and
  is still code; a file the project tracks is the project's wherever it
  lies; and a new file in a directory called `build` where the project
  keeps other files is one of the project's. Outside a git repository
  nothing can be asked, and everything is the project's.
- **A shell command that writes only such files.** The files a command
  writes are read off its line: where its output is redirected, and what
  it copies to, creates, moves or removes (`tee`, `mkdir`, `touch`, `rm`,
  `mv`, `cp`, `ln`, `install`, `chmod`; `Copy-Item`, `Move-Item`,
  `Remove-Item`, `New-Item`, `Set-Content`, `Add-Content`, `Out-File`,
  `Tee-Object`, `copy`, `move`, `del`, and what `Start-Process` redirects
  to). Each is then judged as a `write` of that file would be: temporary,
  bookkeeping, output, or the project's. Until 2.1.1 the rule for output
  was not applied to commands at all, so a test run with its output sent
  to a log (`cargo test > build/test.log`) was a change to the files, and
  was reported as "rewrites files; not a verification". Output sent
  nowhere (`/dev/null`, `$null`, `NUL`) writes nothing. For a command,
  temporary also means a path written with `$TMPDIR`, `$env:TEMP`,
  `$env:TMP` or `%TEMP%`. A command that changes files it does not name
  (a formatter, `sed -i`, `git checkout`, an archive unpacked, `cp -t`) is
  a change, as before.

**A path by any of its names.** A file is the same file however a command
names it. For a project on a Windows drive these are one file:
`build\out\run.log`, `C:\Users\me\proj\build\out\run.log`,
`c:\users\me\PROJ\build\out\run.log` (Windows does not tell the cases
apart), `/mnt/c/Users/me/proj/build/out/run.log` (as WSL names it),
`/c/Users/me/proj/…` (Git Bash) and `/cygdrive/c/Users/me/proj/…`. A project
kept inside WSL is the same under `\\wsl.localhost\<name>\…`, `\\wsl$\<name>\…`
and its own Linux path. Until 2.1.1 a backslash in a command was read as a
POSIX shell reads it, as an escape, and dropped: `build\out\run.log` became
`buildoutrun.log`, which was nothing GoshCoder knew. Temporary directories
are recognised under their Windows and WSL names as well
(`…\AppData\Local\Temp\…`, `C:\Windows\Temp\…`,
`\\wsl.localhost\<name>\tmp\…`).

The rule is conservative: whatever cannot be told apart from code is code.
A risk a path carries is a risk whatever kind of file it is, so a protected
path or a dependency manifest is high-risk even where writing it is not
counted as a change. `git commit` still counts as a change, on purpose: a
hook may rewrite files, and the git comparison moves with `HEAD`. Tests run
before a commit are therefore stale after it. So does copying a result into
the project's documentation after the tests ran (`Copy-Item build\out.json
docs\evidence\out.json`): `docs` is the project's, the copy is a change,
and the tests are asked for again. That is the rule, and 2.1.1 did not
change it.

This holds for every primary, a model that uses GoshCoder's own tools
included: under Strict a `write` to `.ralph/task.md` or `/tmp/x.sh` is no
longer held at the gate as a file-changing call.

### At the end of a turn

When the primary's turn ends with nothing more to do, the run is about to
finish. If the policy still requires a consultation (a final review that is
due, a `revise` that has not been answered, your own request for the
advisor), the run is kept going for it.

- **A model with GoshCoder's tools** is sent a message beginning `Advisor
  gate:` that says what is required: for a final review, to call
  `consult_advisor` with the category `final_verification`. When the review
  is refused on the evidence, the refusal is the tool's result, as it was
  before:

  ```text
  Advisor gate: no request was sent. A final review needs current evidence, and the last check, `cargo test`, ran before the latest change to the files, so its result (pass) says nothing about the code as it is. Run it again. Then request the review again.
  ```

  Since 2.1.0 a model that then reruns its checks and stops without asking
  again is kept going for the review, within the bounds below. Before, the
  review was asked for once per task and never again.
- **A coding agent** has no advisor tool to be told to call, so GoshCoder
  asks on its behalf: the advisor is given your request, what the agent
  reported and the evidence GoshCoder recorded, and a `revise` is handed to
  the agent as its next message. Until 2.1.0 a review refused on the
  evidence was shown as a notice and the session went back to Ready:
  nothing was sent to the agent, and nothing asked again. Now the agent is
  sent back with a message from GoshCoder:

  ```text
  Advisor gate: this work was about to be reviewed before it is reported complete, and the review was not made, because the evidence it would rest on is not current: the last check, `cargo test`, ran before the latest change to the files, so its result (pass) says nothing about the code as it is. Run it again.

  Do that now, together with any other test or build that covers what changed since, and report the results as they are. Change nothing else unless a check fails. The review is asked for again when you finish.
  ```

  You are told `The review was not made yet: <the problem> The primary
  model has been asked to put that right; the review is asked for again
  when it has.`, and the review is asked for again when the agent's next
  turn ends.

**Bounds.** A refusal on the evidence sends nothing to the advisor and
counts against no limit, however often the primary asks. What is bounded is
how often GoshCoder sends the primary back for it: at most three times for
one review, and only while the evidence changes in between: a primary that
was sent back and comes back with no file changed, no check run and nothing
new from you is not asked the same thing a second time. The count starts
again when a review is made or when you say something.

Until 2.1.1 the three were counted at each refusal, whoever had asked. An
agent that asked for the review itself three times in the middle of its
turn, on evidence that was not ready, had used them up without being sent
back once; so had one refused only because a check was still running. Now:

| What happened | Counted against the three |
| --- | --- |
| the primary asked for the review and was refused | no |
| its turn ended with the review owed and the evidence stale, and GoshCoder sent it back | yes |
| it was told to wait for a check that is still running | no: that is counted apart, three times at most, after which a running check no longer stands in the way and is reported as having no result |

A primary refused when it asked, whose turn then ends with the evidence as
it was, has not been sent back yet, and is, then.

**When it stops** with the review still owed, you are told what is owed and
why. For example, after an agent came back without rerunning its check:

```text
A final review is still required for this task, and it was not made: the last check, `cargo test`, ran before the latest change to the files, so its result (pass) says nothing about the code as it is. Run it again. The primary model was sent back once to bring the evidence up to date. Your next message goes on with this task; once the evidence is current, the review is asked for again, or run /advisor consult to ask for it yourself.
```

Where it was refused when it asked and never sent back, the middle sentence
reads `The primary model was told so when the review was asked for, and
ended its turn with the evidence as it was.` instead. In place of `(pass)`
the result may read `(failure)` or `(no failure seen)`: see
[Evidence that goes stale](#evidence-that-goes-stale).

A task that owes a review asked for on an agent's behalf, or one refused on
the evidence, goes on with your next message. It is the same task, with the
same change counts and the same checks, and its end asks for the review
again. A model that was to ask for its own review and never tried is
reported as before (`The policy required a final review, and the primary
model finished without one. Run /advisor consult to get it yourself.`), and
its next request is a new task, as before.

**Notices about an agent.** The notices for a model that did not consult say
"the primary model finished without" or "did not consult", which is not
true of an agent that has no way to consult. When the primary is a coding
agent they read:

| Situation | Notice |
| --- | --- |
| a final review is due and has not been made | `The policy requires a final review of this work, and it has not been made. Your next message goes on with this task, or run /advisor consult to ask for the review yourself.` |
| you asked for the advisor and it was not consulted | `You asked for the advisor in this task, and it has not been consulted. Run /advisor consult to ask it directly.` |
| the same, where the consultation was refused on the evidence | `You asked for the advisor in this task, and the consultation was not made: <why> Run /advisor consult to ask it directly.` |
| the advisor was paused at the end of the agent's turn | `The advisor is paused: <reason> Nothing more is asked of it until you decide: /advisor retry asks again, /advisor override allows what is waiting once, and the limits are set in /advisor.` |

GoshCoder says the last one itself because an agent is not told to tell
you; until 2.1.0 a pause that began at the end of an agent's turn was told
to nobody. A run that begins with one of GoshCoder's own messages (one left
queued when a run was stopped) continues the task and is never read as you
asking for the advisor.

**Stopping.** `Esc`, or `Ctrl+C` in the interface, stops a review that is
being made on an agent's behalf at once. Nothing is recorded as an advisor
failure, nothing is paused, and no message is queued for the agent
afterwards.

### When you are needed

A run stops for you, and says so, only for:

- the advisor paused, or unreachable where a consultation is required;
- the revision limit, when the two models disagree;
- an `escalate`;
- the consultation limit (`maxPerTask`, `maxPerSession`);
- evidence still out of date after the primary was sent back three times,
  or after it came back with nothing changed;
- in a Ralph loop on a coding agent, an agent that says it is blocked or
  that does nothing two turns running;
- a run you stopped;
- a coding agent's own requests for permission and its questions, as
  before.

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
| `maxPerTask` | 8 | 1-100 |
| `maxPerSession` | 40 | 1-1,000 |
| `maxRevisionRounds` | 3 | 1-10 |
| `maxContextTokens` | 24,000 | 2,000-400,000 |
| `maxResponseTokens` | 2,000 | 256-32,000 |
| `timeoutSeconds` | 180 | 10-1,800 |
| `retries` | 2 | 0-5 |

A consultation runs off the interface thread; Esc or `/advisor cancel` stops
it. Transient failures (rate limits, network errors, timeouts, 5xx) are
retried up to `retries` times with a growing delay, never more. Failures are
named for what you can do about them: `not-configured`, `unknown-model`,
`not-authenticated`, `auth-mismatch`, `auth-expired`, `rate-limited`,
`network`, `timeout`, `context-too-large`, `invalid-response`, `unsupported`,
`cancelled`, `limit-reached`, `not-ready`, `provider-error`.

`invalid-response` is a reply that is not advice. One kind of it is given a
second chance (2.1.1): an advisor that used a tool for something a
consultation may not do, or wrote a tool call where it has no tools, is
told why its reply was discarded and asked once more to answer from the
evidence without tools. A second such reply fails the consultation. This is
one corrective request, not one of the `retries`, and it is not repeated.
A coding agent that is the advisor and reads the project with its own
reading tools has done nothing wrong and is not corrected: see
[As the advisor, and with the advisor](#as-the-advisor-and-with-the-advisor).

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
| `/advisor on`, `/advisor off` | turn the advisor on or off |
| `/advisor model [provider/model]` | choose the advisor |
| `/advisor policy [name]` | `disabled`, `on-demand`, `balanced`, `strict`, `custom` |
| `/advisor consult [question]` | ask the advisor yourself; never refused by a gate or the revision limit, counted like any other |
| `/advisor status` | models, sign-in, allowance (where reported), what is waiting, stale evidence, usage, arbitrator status |
| `/advisor history [n]` | list consultations, or show number *n* in full |
| `/advisor test` | check the advisor connection and how it is billed |
| `/advisor retry` | try a paused consultation again, or allow more revision rounds |
| `/advisor override` | let the waiting step proceed once, or keep the primary model's approach |
| `/advisor cancel` | stop a consultation or arbitration in progress |
| `/advisor reset [settings]` | forget this session's advisory/arbitration history, or the saved settings |
| `/advisor settings` | every setting, its key and where its value comes from |
| `/advisor set [--project] <key> <value>`, `/advisor unset [--project] <key>` | change one setting without the panel (`arbitrator.*` keys supported) |
| `/advisor arbitrator on \| off` | enable or disable the independent arbitrator |
| `/advisor arbitrator model [provider/model]` | choose the arbitrator model (refuses non-read-only external agents) |
| `/advisor arbitrator test` | send a one-word connection test to the arbitrator and report billing |
| `/advisor arbitrator status` | show arbitrator model, pinned auth, standby/active state, budgets, allowance |
| `/advisor arbitrator history [n]` | list arbitrations, or show arbitration *n* with reasoning, evidence, corrective actions and independent assessment |
| `/advisor arbitrator set [--project] <key> <value>`, `unset` | shorthand for `arbitrator.<key>` settings |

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

Example for an unattended overnight Ralph session (such as extended OS or
systems development with Muse Code primary, Claude Code Opus strict advisor,
and Codex read-only independent arbitrator):

```json
{
  "enabled": true,
  "provider": "claude-code",
  "model": "opus",
  "auth": "agent-login",
  "thinking": "high",
  "policy": "strict",
  "independentReview": "significant",
  "maxPerTask": 80,
  "maxPerSession": 200,
  "maxRevisionRounds": 3,
  "onUnavailable": "pause",
  "protectedPaths": ["migrations/", "*.pem"],
  "arbitrator": {
    "enabled": true,
    "provider": "codex-cli",
    "model": "default",
    "auth": "agent-login",
    "maxPerTask": 5,
    "maxPerSession": 10,
    "maxAttemptsPerDispute": 1,
    "timeoutSeconds": 180,
    "onUnavailable": "pause"
  }
}
```

Only what differs from the defaults is written. Credentials are never stored
here; `auth` names a kind of credential, not a secret.

### With the rest of GoshCoder

- **Planner.** With `planReview` on, `planner_submit_plan` waits for the
  advisor: the plan is reviewed before it is shown to you, and the advisor's
  answer comes with it.
- **Ralph.** A loop run by a model that calls `ralph_done` is not consulted
  about every iteration. A checkpoint is required when the loop stalls (no
  file change for `ralphStall` iterations). A loop on a coding agent has
  each iteration's work reviewed where the policy requires a final review,
  since the end of the agent's turn is all there is to hold: see
  [Ralph loops on an agent](#ralph-loops-on-an-agent). For either, the
  completion marker closes a loop only when nothing the policy requires is
  owed: including any unresolved arbitration, arbitrator-ordered corrective
  work, or required verification, and a held completion claim
  (`claimedIteration`) persists across application restart.
- **Sessions.** Every consultation, the independent assessment, each answer,
  override, disagreement/standoff, arbitration first step, arbitration verdict,
  and arbitration failure is written to the session file as a
  `goshcoder.advisor` custom entry, which pi ignores and GoshCoder reads back
  on `-continue` and `/resume`: history, totals, task/session consultation and
  arbitration budgets, unresolved standoff state, and unanswered objections all
  survive restart.
- **Compaction.** The advisory and arbitration record does not depend on the
  conversation. Once a compaction removes the original exchange, decisions and
  outstanding requirements are restated to the primary model from the record.
- **Switching the primary model or provider** changes nothing about the
  advisor or arbitrator, which are configured and pinned separately.
- **Project instructions and skills** apply to the primary model as before,
  and the project's instructions are part of what the advisor and arbitrator
  are shown.
- **`goshcoder run`** uses the advisor (and arbitrator, if enabled) only with
  `-advisor`, or with `nonInteractive` set; `-advisor=false` turns it off for
  one session either way. A run that reaches an unresolved pause or user
  escalation stops with a message that says so and a non-zero status, since
  there is nobody to ask.
- **Gateways** (OmniRoute, Aperture) work for primary, advisor, and arbitrator,
  and are reported as gateways.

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

### How the advisor is tested

| | How |
| --- | --- |
| Settings, layering, trust, pinning, refusal on a changed credential | unit tests against the real catalog and auth code, with temporary agent directories |
| Gates at the tool boundary, thresholds, high-risk patterns, limits, deduplication, freshness, revision bound | deterministic unit tests of the tracker |
| The whole flow in a session: gate → two-step consultation → objection → answer → reconsult → write → final review; compaction; reopening; Planner; Ralph | tests with scripted model responses through the real agent loop and session log |
| What is not a change to the code, checks left running, the bound on sending a primary back and the rule that the evidence must have changed, the notices that are true of an agent | deterministic unit tests of the tracker (`src/advisor_policy.rs`) |
| A final review refused on stale evidence: the primary sent back and then reviewed, for a coding agent and for a model with tools; the bound; a primary that does not rerun its checks; stopping the run during the review; a run that begins with one of GoshCoder's own messages; a command left running whose end is never reported | tests with scripted primary and advisor through the real agent loop (`src/advisor_runtime.rs`) |
| A Ralph loop on a coding agent: going on across turns, closing only after the review, pausing when the agent does nothing, stopping at the consultation limit | the same |
| The sequence in which the defect was seen: tests started in the background, the turn ending while they run, the wait, the review refused, the agent sent back, the tests rerun, the review made, the loop moved on; and the run stopped by the user while the tests are waited for, while the agent reruns them, and while the advisor reviews | two tests through the real bridge, agent loop, advisor and loop with a scripted driver (`src/advisor_runtime.rs`), and one through the shipped binary with the `muse` and `claude` stand-ins (`tests/driven_agents.rs`) |
| The same flow through the shipped binary, HTTP transport, fullscreen and line interfaces | run by hand and by `advisor-eval.py --mock` against a local scripted gateway; the first step of each two-step review was checked on the wire to carry nothing of the proposal |
| Expired logins, rate limits, outages, timeouts, malformed replies | simulated provider responses |
| What a command line is (2.1.1): Windows path separators, the files a command writes, what is never a check, PowerShell statements, whose exit status a line's is, things started and not waited for, a path by its Windows and WSL names, what is called reading | deterministic unit tests of the tracker and its reader (`src/advisor_policy.rs`), on the PowerShell lines of the session in which the defect was seen |
| What is counted (2.1.1): a refusal is not being sent back; waiting for a check still running uses none of the three | the same |
| What is the project's (2.1.1): a test run logged under ignored output, under output where nothing is tracked, to an untracked log; under a directory where the project keeps files; to a tracked log; the fingerprint while output keeps changing | tests in a real git repository (`git_says_whether_what_a_command_wrote_is_the_projects`, `output_a_running_test_keeps_writing_does_not_move_the_fingerprint`, `a_review_rests_on_the_tests_not_on_a_listing_of_hashes` in `src/advisor_runtime.rs`) |
| An advisor that uses a tool (2.1.1): an agent that reads and is heard, one that does more and is corrected once, one that does it twice, a model that writes a tool call | unit tests with a scripted agent through the real bridge (`src/advisor.rs`), and through a session (`src/advisor_runtime.rs`) |
| Independent arbitration (2.2.0): genuine disagreement vs productive corrective work, all six verdict outcomes, strict 8-section & JSON fail-closed parsing, security boundaries (failed/stale/unverified checks, high-risk approval, advisor `escalate`, unsafe read-only agent refusal), timeouts/auth/quota/budget/duplicate handling, cancellation, session-restart budget & claim persistence, disabled-arbitration parity | unit & integration tests across `src/advisor.rs`, `src/advisor_policy.rs`, `src/advisor_runtime.rs`, `src/advisor_ui.rs`, `src/agents.rs` |
| Usage, allowance & context accounting (2.2.0): Muse Code `usage/read` + `usage/changed` + `:read-only` resume fallback, Codex `account/rateLimits/read` + `contextCompaction` + `last` vs `total`, Claude `rate_limit_event` + `compact_boundary` + zero polling, ACP `usage_update` vs `PromptResponse.usage` + optional `agentCapabilities.quota`, native HTTP rate-limit headers & account isolation, sidebar rendering across terminal sizes (`80×24`..`160×45`) | unit & bridge tests in `src/agents*.rs`, `src/providers.rs`, `src/advisor_ui.rs` |
| Combined GoshDOS end-to-end & native HTTP arbitration scenarios (2.2.0): 16-step plan review, background tests, genuine deadlock, read-only arbitration, corrective implementation, auto compaction, live allowance reporting, Ralph iteration 2 completion, and `-continue` restart durability | two full-binary end-to-end tests in `tests/driven_agents.rs` (`goshdos_end_to_end_arbitration_ralph_compaction_and_resume` and `native_models_end_to_end_arbitration_and_ralph_completion`) |
| Extended overnight stress & real-time soak (2.2.0): 105+ Ralph iterations, 250+ consultations, 21 arbitrations, 1,050+ tool calls, bounded memory assertions, repeated parallel concurrency stress, and a 60+ minute real-time soak of the compiled `2.2.0` binary against stand-in agents | `extended_overnight_stress_100_ralph_iterations_arbitrations_compaction_and_restart` (`src/advisor_runtime.rs`) and real-time soak harness |
| **In real use** | Claude Code (Opus) as the advisor through its own sign-in, to Muse Code, under Strict in a Ralph loop on Windows: see the table under [How the agents are tested](#how-the-agents-are-tested). The 2.2.0 arbitration and usage-reporting suites use deterministic protocol stand-ins and local mock HTTP servers; live real-account arbitration and allowance polling have not been run in CI without authorized provider accounts |

### Limits worth knowing

- Shell commands are classified by pattern. `python -c`, a Makefile target or
  an unfamiliar program that deletes or publishes is not recognised. The gate
  is a tripwire, not a sandbox.
- "Subsystem" is a path heuristic, and architectural significance is not
  detected at all.
- What is a change to the code is told from the path and, for build output,
  from what git ignores and tracks. Code that a project keeps under an
  ignored directory with a build-output name (`build/`, `out/`) is not
  counted as code, and neither is a new file under such a directory in
  which the project has committed nothing yet. Not every stale situation is
  detected: see [Evidence that goes stale](#evidence-that-goes-stale).
- A program GoshCoder does not know is followed as a check, so a command
  that is not a test can still be the newest "check". The advisor is shown
  every check by name with whether it is current, and judges. The list of
  what is never a check is a list.
- The gate for risky commands knows `rm -rf` and its like; it does not know
  PowerShell's `Remove-Item -Recurse`.
- A check an agent left running counts only once its end is confirmed, and
  only Muse Code's are followed to their end. For the other agents the
  advisor is shown such a check as started, with no result, and is left
  with the agent's word for how it ended.
- A Ralph loop on a coding agent is one task for `maxPerTask` while it runs
  on, so under a policy that reviews every iteration it stops for you when
  that limit is reached unless you raise `maxPerTask` (e.g., 80 for overnight
  runs).
- Rewording a proposal makes it a different decision, so a model that
  alternates between two wordings is asked about again each time, until the
  limits stop it.
- Your own `/advisor consult` is never refused, and counts toward the
  session's totals.
- Since 2.2.0, session consultation/arbitration budgets, unresolved standoff
  state, unanswered objections, arbitration history, and Ralph held completion
  claims persist across closing and reopening a session (`-continue` /
  `/resume`).
- Two-step review doubles the requests of the consultations and arbitrations
  it applies to.
- External coding agents that cannot enforce read-only execution from outside
  (`antigravity`, `kiro-cli`, `opencode-cli`) are refused as arbitrators.

## Intelligent Auto Mode (TypeSafe Jev)

**GoshCoder Auto Mode** (added in `2.3.0`, audited in `2.3.1`, hardened in
`2.3.2`, upgraded for non-blocking live observability, autonomous hardening
continuation, deterministic completion, and complete advisor feedback in
`2.3.3`, enhanced in `2.3.4` with compact **Provider Usage** visibility,
model-first coding-agent identity resolution, safe in-mission profile
reassignment, anti-audit-loop scheduling, and configurable rate-limit recovery,
and hardened in **`2.3.5`** with **deterministic lifecycle progression**,
unified external MCP relay reconciliation, audit-specific advisor approval
association, durable exactly-once stage dispatch, and non-repeating resume
recovery; disabled by default) is an optional engineering lifecycle orchestration
system backed by the actual **TypeSafe Jev** structured decision model
(`src/decision.rs`, `src/auto_config.rs`, `src/summarizer.rs`,
`src/auto_lifecycle.rs`, `src/auto_runtime.rs`, `src/auto_ui.rs`,
`src/activity.rs`, `src/background.rs`, `src/provider_usage.rs`). For a
step-by-step setup walkthrough, safe evaluation, configuration examples,
recovery procedures, and historical migration notes, see
[docs/auto-mode-guide.md](auto-mode-guide.md).

### Responsibilities and boundaries

- **Jev classifies and recommends:** Jev receives compact, redacted structured
  engineering state (including authoritative open/blocking audit finding counts
  and summaries) and batched questions (`choice`, `score`, `noul`). It returns
  discrete selections, scores, probabilities, and confidence metrics; never
  prose, never free-form context summaries, and never `typesafe/jev-router`.
- **Rust enforces policy:** `auto_lifecycle.rs` validates every Jev answer
  against allowed lifecycle state transitions (16-state strict matrix),
  validated structured audit results, configured profiles, rubric rules, live
  catalog model & reasoning capabilities, auth/billing pins, eight independent
  role budgets plus per-profile budgets, unresolved advisory objections, fresh
  verification gates, and active background checks. Malformed, invented, low-confidence,
  or unauthorized decisions are rejected safely and distinguished explicitly by
  `DecisionAuthority` (`jev-validated`, `deterministic-policy`, `deterministic-fallback`,
  `user-override`). Missing Jev confidence is recorded as `None` (`unavailable`),
  never fabricated as `0%`.
- **Mandatory audit-result contract, autonomous hardening continuation & deterministic completion (`2.3.2` / `2.3.3`):**
  Every independent audit must submit a validated structured result via the
  `submit_audit_result` tool (exposed natively and over the coding-agent MCP
  relay) or a fenced ```` ```goshcoder-audit-result-v1 ```` JSON block. The
  runtime distinguishes all 9 `AuditCompletionStatus` states (`in-progress`,
  `incomplete`, `interrupted`, `result-unavailable`, `result-malformed`,
  `completed-with-confirmed-findings`, `completed-clean`,
  `completed-with-suspected-findings`, `awaiting-review`). Empty findings never
  imply a clean audit; prose-only or malformed replies trigger up to 2 bounded
  clarification attempts and then pause safely preserving the raw narrative.
  Mandatory audit-phase advisor review runs before exiting `audit`, delivers the
  **complete actionable advisor feedback** (never truncated at 240 bytes) with
  stable consultation ID and submission revision linkage, and enforces
  `maxRevisionRounds` consistently across executor-initiated and mandatory
  reviews. Unresolved blocking confirmed findings deterministically force
  `Hardening` regardless of Jev confidence. While Ralph stays intentionally
  suspended during audit/hardening, bounded phase continuation
  (`plan_phase_continuation`, `maxHardeningContinuationTurns` default `32`,
  pausing after `3` consecutive no-progress turns) continues unfinished work
  after low-confidence retained checkpoints (`57%/70%`) or waits on active
  background jobs. Once every mandatory hardening criterion is satisfied (zero
  open blocking confirmed findings, structured `resolve_audit_findings`
  resolution recorded, fresh reliable passing verification checks, zero
  active/unconfirmed background jobs, required advisor `proceed`, and a valid
  authorized in-budget `returnProfile`), `Hardening -> Implementation` completes
  deterministically (`DecisionAuthority::DeterministicPolicy`) even if Jev
  returns low confidence (`52%/85%`), malformed output, timeout, or `503`.
- **Non-blocking TUI, 25-state activity taxonomy & Engineering Team sidebar (`2.3.3`):**
  Auto Mode pre-turn/post-turn/audit/test/shadow/approve/resume calls run on
  cancellable background worker threads (`AutoJob`) off the Ratatui event loop.
  `src/activity.rs` tracks 25 explicit `ActivityState` values across all 8
  `RoleId` roles (`Executor`, `Advisor`, `Arbitrator`, `DecisionEngine`,
  `Summarizer`, `MissionManager`, `Lifecycle`, `BackgroundJobs`), driving the
  persistent `GOSHCODER — ENGINEERING TEAM` sidebar (`F2`/`Alt+E` Expanded
  details with pinned roster, `F3`/`Alt+S` focus/scroll/fold, `F4`/`Alt+T`
  narrow `<96`-col full-width overlay, `/sidebar`).
- **Authoritative background verification jobs (`2.3.3`):** `src/background.rs`
  persists `BackgroundJobRecord` entries in `state-*.json` with a 4-hour
  (`14,400 s`, `backgroundMaxWaitSeconds`) default wait ceiling for Muse Code and
  native `bash`, monitors Unix PGID (`kill(-pgid, 0)`) and Windows Win32 handles
  (`OpenProcess`/`GetExitCodeProcess`) without killing unowned processes, wakes
  active phases upon completion after turn end, reconciles dead PIDs to
  `Lost`/`Unconfirmed` on restart without duplicating jobs, and explicitly marks
  external CLIs without child PID/exit telemetry (e.g., Claude Code
  `run_in_background`) as `UnmonitoredExternal`.
- **Truthful live-vs-persisted CLI status & separated accounting (`2.3.3`):**
  Active sessions write atomic `~/.goshcoder/agent/auto/live-<workspace-hash>.json`
  snapshots verified via PID liveness so external `goshcoder auto status` labels
  `Status source: LIVE session` vs `PERSISTED workspace state` + global default.
  `Agent::assistant_usage_since` sums every multi-tool round and cache token;
  metered USD spend is separated across session, executor, advisor, arbitrator,
  Jev, summarizer, total known metered task, and subscription/unreported scopes;
  decision counters display `decisions task X/Y · sess A/B`.
- **Independent inexpensive summarizer:** `summarizer.rs` generates
  schema-validated `HandoverV1` narratives using a separately configurable
  generative model with **zero tools** (`tools: []`), zero shell/MCP access,
  128 KiB raw response cap, secret redaction on both inputs and outputs, handover
  tag breakout neutralization, strict 12-key JSON schema validation, and
  contradiction checking against Rust's verbatim `AuthoritativeState`.
- **Existing subsystems reused:** Auto Mode configures and drives the existing
  native providers, all 11 official coding-agent bridges, Advisor (including
  opt-in timeout retries, explicit fallback advisors, and opt-in
  arbitrator-as-substitute-advisor recovery with strict self-arbitration ban
  `NonArbitrableReason::SubstituteAdvisorConflict`), Independent Arbitrator,
  and Ralph loop runtimes (suspending/resuming the single authorized mission
  loop without resetting iterations or creating duplicates).
- **Human authority:** Default mode is `manual` (zero Jev calls, no Auto Mode
  sidebar rows, no active orchestration loop). `/auto off`, `/auto pause`,
  `/auto resume`, `/auto override`, `/auto audit recover|submit`, and `Esc`
  take immediate precedence over automation.

### Verified TypeSafe Jev API interfaces

Auto Mode integrates with the documented structured decision surfaces and
rejects `typesafe/jev-router` (the LLM proxy router) both in configuration
validation and at request construction:

| Provider | Endpoint | Model IDs | Headers / Notes |
| --- | --- | --- | --- |
| **TypeSafe Direct** (`"typesafe"`) | `POST https://api.typesafe.ai/v1/systemone` (models list: `GET /v1/models`) | `jev-latest`, `jev-1.14.0`, `jev-1.14.0-2026-04-06`, etc. | `Authorization: Bearer <TYPESAFE_API_KEY>`, optional `TypeSafe-Danger-Zone-Long-Context: true` (`>= 128k` up to `512k` token beta, requires explicit opt-in `decision.longContext`) |
| **OpenRouter Decisions** (`"openrouter"`, `openrouterSurface: "decisions"`) | `POST https://openrouter.ai/api/alpha/decisions` | `~typesafe/jev-latest` (or `~typesafe/jev-*`) | `Authorization: Bearer <OPENROUTER_API_KEY>`; note the `~` prefix for OpenRouter Decisions |
| **OpenRouter System One Compat** (`"openrouter"`, `openrouterSurface: "system-one"`) | `POST https://openrouter.ai/api/v1/systemone` | `~typesafe/jev-latest` | TypeSafe SDK compatibility surface on OpenRouter |

Supported structured decision primitives:
- **`choice`:** Closed key-to-description map (`options`, max `255`), returning selected key, normalized option `probabilities`, and `confidence` (when absent, derived via TypeSafe's documented top-1 minus top-2 margin / calibrated formula; probability/choice consistency enforced).
- **`score`:** Ordered scale of `2..=10` criteria descriptions (`0..N-1` or `1..N`), returning numeric `score`, per-level `probabilities`, optional `legend`, and `confidence`.
- **`noul`:** Yes/No probability in `[0.0, 1.0]` with optional positive/negative criteria.

Unsupported primitives (`box`, free-form generation, tool calling) are never
requested and are rejected if returned. HTTP `200` responses must carry JSON
`Content-Type`, are bounded to `MAX_RESPONSE_BYTES` (`4 MiB`), reject duplicate
JSON keys and unexpected decision IDs, and reject HTTP redirects (`3xx`,
`RedirectRefused` is non-retryable to prevent bearer token leakage). Transient
HTTP `429` (honoring `Retry-After`), `529`, and `5xx` responses retry boundedly
up to `decision.maxRetries` (capped at `5`); `401`/`403` authentication
failures, `402` billing/quota errors, and `400`/`422` validation errors fail
immediately without retry.

### Configuration files and trust boundary

- **Global configuration:** `~/.goshcoder/agent/auto.json` (`0o600` file, `0o700` directory, atomic write, max `512 KiB`, pre-mutation validation, safe fallback to `Manual` on unsupported future `version > 2`).
- **Project override:** `<workspace>/.goshcoder/auto.json`, loaded **only after `/trust`** and deep-merged over global settings without losing nested fields. Untrusted project overrides are ignored completely (identical to `.goshcoder/advisor.json` and `.mcp.json`).
- **Workspace lifecycle state & live snapshot:** `~/.goshcoder/agent/auto/state-<workspace-hash>.json` (`0o600`, atomic write, bounded decision history `MAX_HISTORY_ENTRIES = 200`, bounded archive index `MAX_ARCHIVED_SESSIONS = 200`, bounded audit findings `MAX_AUDIT_FINDINGS = 100`, persisted `backgroundJobs`, explicit 11-state `stageState`, `auditStage1Result`, `activeContextProfile`, explicit `UserProfileOverrideState` (`pending` / `validated` / `applied` / `rejected`), durable `pendingStageDispatch` + `lastDispatchedTransitionId`, bounded `processedEventIds` for idempotent event deduplication, `advisorApproval` / `hardeningAdvisorApproval` bindings, active/last `AuditResultRecord`, automatic detection of legacy `2.3.1` unvalidated audits, `2.3.2` `paused-low-confidence` verified hardening recovery, `2.3.4` completed Stage 1 / Stage 2 recovery, `2.3.5` Hardening/`audit` profile mismatch recovery, and `2.4.1` large-state migration recovery) plus `~/.goshcoder/agent/auto/live-<workspace-hash>.json` (atomic PID-checked live runtime snapshot with `stageState`, `unmetPrerequisite`, and `ralphStatus` for truthful external `goshcoder auto status`).
- **Workspace state size (`2.4.1`):** `STATE_PREFERRED_MAX_BYTES = 64 KiB` is a lossless compaction target, not a write refusal. `MAX_STATE_FILE_BYTES = 4 MiB` is the mandatory load/write safety limit. Above the preferred target, GoshCoder externalizes billing digests to the integrity-verified `billing-digests-<hex>.jsonl` sidecar ledger, externalizes configuration recovery payloads and snapshots to SHA-256-verified `cfg-blobs/` files, compacts only ledger-covered caches, and switches from pretty to compact JSON. It does not run the removed 2.4.0 destructive 64 KiB trimming pass. The ordinary collection caps remain in force: history and archived-session indexes are bounded at 200 entries, audit findings at 100. Git provenance can overflow into its dedicated sidecar above 4 MiB; state above the mandatory limit is refused rather than silently truncated.
- **Portable import/export:** `/auto profiles export [path]` and `/auto profiles import <path>` (`goshcoder auto profiles export|import`) export/import profiles, rubric, rotation, audit, and escalation policies with pinned auth stripped and strict embedded-secret rejection (never exports API keys or credentials; imports remain isolated to their target scope).

### Key `auto.json` configuration blocks

- **`mode`:** `"manual"` (default), `"assisted"`, or `"full"`.
- **`defaultProfile`:** Optional default profile name when a task starts and no specific rubric rule matches.
- **`nonInteractive`:** `bool` (default `false`). `goshcoder run` only activates Auto Mode when `-auto=...` is explicitly passed or `nonInteractive: true`, preventing unexpected orchestration in unattended scripts. Non-interactive `goshcoder run` exits non-zero when Auto Mode stops in `Paused` or `Blocked`.
- **`maxHardeningContinuationTurns`:** `u32` (default `32`, bounded `1..=200`). Maximum autonomous continuation turns in `Hardening` while Ralph stays suspended; pauses explicitly after `3` consecutive turns with no observable progress.
- **`backgroundMaxWaitSeconds`:** `u64` (default `14400` / 4 hours, bounded `10..=86400`). Maximum tracked wait window for long-running background verification jobs.
- **`decision`:** `provider` (`"typesafe"` | `"openrouter"`), `openrouterSurface` (`"decisions"` | `"system-one"`), `model`, optional `auth`, optional custom `endpoint`, `longContext` (`false`), `timeoutSeconds` (2-120, default 15), `maxRetries` (0-5, default 2), `confidenceThreshold` (default 0.65; strict `<` rejected, `>=` accepted), `highImpactConfidenceThreshold` (default 0.80; enforced on discretionary high-impact transitions; never vetoes fully validated deterministic hardening completion), `noulYesThreshold` (0.70), `noulNoThreshold` (0.30), `maxDecisionsPerTask` (0-500, default 24; explicit `0` blocks all calls), `maxDecisionsPerSession` (0-2000, default 120), `maxDecisionSpendUsd`, `minIntervalSeconds` (0-3600, default 5), `maxInputBytes` (4096-524288, default 28672), `onFailure` (`"retain-current"` | `"conservative-fallback"` | `"pause"`), `conservativeFallbackProfile`, `cacheEnabled` (`true`; bounded LRU `MAX_DECISION_CACHE_ENTRIES = 64` with generation-epoch race protection), `allowShadowExternal` (`false`; required before `/auto shadow` sends historical session turns to non-loopback endpoints).
- **`summarizer`:** `enabled` (`false`), `provider`, `model`, optional `auth`, `thinking` (default `"off"`), `maxInputBytes` (8 KiB-2 MiB, default 256 KiB), `targetSummaryTokens` (300-8000, default 1500), `timeoutSeconds` (10-300, default 90), `maxRetries` (0-5, default 2), `maxCallsPerTask` (0-200, default 12), `maxCallsPerSession` (0-1000, default 60), `maxSpendUsd`, `allowAgentBridge` (`false`), `onFailure` (`"pause"` | `"abort-transition"` | `"authoritative-state-only"`). Rejects Jev models (`typesafe` / `jev-*`) and unsupported external coding-agent bridges that cannot enforce tool-less summarization.
- **`profiles`:** Named reusable `EngineeringProfile` map (max `64` profiles). Each profile configures `name`, `description`, `role` (`simple`, `sustained`, `architecture`, `specialist`, `audit`, `hardening`, `custom`), `categories` (15 task categories), `minComplexity`/`maxComplexity` (1-5), `executor` (`RoleTarget`; rejects Jev models; provider-validated `thinking`), `advisorEnabled`/`advisor` (independent `thinking`)/`advisorPolicy`/`advisorMaxPerTask`/`advisorFallback` (independent `thinking`)/`advisorTimeoutSeconds`/`advisorRetries`/`advisorRetryOnTimeout` (default `false`)/`allowArbitratorAsSubstituteAdvisor` (default `false`), `arbitratorEnabled`/`arbitrator` (independent `thinking`)/`arbitratorMaxPerTask`, `ralphEnabled`/`ralphMaxIterations` (default 50, `0` = unlimited, exact ceiling enforced)/`ralphReflectEvery` (5)/`ralphItemsPerIteration` (1), `contextPolicy` (`continue` | `compact` | `fresh_session`), `verificationRequired` (`true`), `auditEligible` (`true`), `completionPolicy` (`standard` | `verified-evidence` | `audit-required`), `budget` (`RoleBudget`), `fallbackProfiles` (DFS-checked against cycles), and `allowBillingChangeOnFallback` (`false`). Only reasoning levels actually supported by the resolved catalog model or bridge are permitted; requested vs. effective effort is reported explicitly whenever clamped.
- **`rubric`:** Customizable descriptions for all 15 `TaskCategory` values, L1-L5 `ComplexityRubricLevel` entries, 4 `RiskLevel` entries (`low`, `moderate`, `high`, `critical`), and ordered `RubricRule` rows (max `128`) matching category, complexity range, risk range, and project types (`rust`, `web`, `os`, `cli`, etc.) with optional `requireAdvisor`, `requireRalph`, `contextStrategy`, `requireAudit`, and `escalationProfile` overrides.
- **`rotation`:** `enabled` (`true`), `compactAtPercent` (30-95, default 70), `freshSessionAtPercent` (default 85), `hysteresisPercent` (2-30, default 10), `cooldownTurns` (1-100, default 3), `cooldownSeconds` (default 120), `maxRotationsPerTask` (1-200, default 8), `rotateOnPhaseChange` (`true`), `rotateOnProfileChange` (`false`), `staleDebuggingTurns` (2-100, default 6). Driven by **active context occupancy**; never triggered solely by high cumulative processed tokens.
- **`audit`:** `enabled` (`true`), `auditProfile`, `hardeningProfile`, `returnProfile`, `everyNRalphIterations` (default 10; user configurations such as 15 are preserved), `everyNMinutes` (default 0; user configurations such as 180 are preserved), `minVerifiedChangedFiles` (default 6), `minDevelopmentTurnsBetweenAudits` (default `4`, `0`-`500`), `minDevelopmentMinutesBetweenAudits` (default `30`, `0`-`1440`), `onMajorMilestone` (`true`), `onReleaseReadiness` (`true`), `twoStageIndependent` (`true`), `suspendFeatureDevelopment` (`true`), `maxAuditsPerTask` (0-50, default 5), `maxHardeningCycles` (0-20, default 3). Enforces `IndependentAuditStage1` (prior narrative withheld) -> `IndependentAuditStage2` (prior handover restored + validated structured `submit_audit_result` / `goshcoder-audit-result-v1`, also accepted directly in Stage 1 when `twoStageIndependent: false`) -> mandatory audit-phase advisor review (complete actionable feedback, bounded revisions) -> deterministic `Hardening` with autonomous continuation -> deterministic verified return to `returnProfile` resuming/activating the single Ralph mission loop. On **both** clean audit completion and hardening completion, GoshCoder resets periodic timers (`lastAuditCompletedAtMs`), Ralph iteration checkpoints (`lastAuditCompletedRalphIteration`), development turn counters (`developmentTurnsSinceLastAudit`), and baseline Git commit (`lastAuditGitCommit`), counts unique audit cycles (`auditsInTask`) separately from attempts/restarts (`auditAttemptsInTask`, `auditRestartsInTask`), deduplicates milestone/release triggers by commit/key, ignores docs-only/routine commits, and exposes `NextAuditSchedule` (next scheduled audit, trigger conditions, previous audit reason).
- **`rateLimitRecovery` (`2.3.4`):** Configurable bounded recovery policy for temporary provider rate limits (`HTTP 429` / RPM / TPM / overload) without ever silently switching providers or falling back to metered APIs: `enabled` (`true`), `maxRetries` (0-20, default `6`), `initialBackoffSeconds` (1-300, default `5`), `maxBackoffSeconds` (up to `1800`, default `300`), `respectRetryAfter` (`true`), `maxTotalWaitSeconds` (up to `7200`, default `900`), `autoContinueAfterWait` (`true`), `neverFallbackToMetered` (`true`). Displays live countdowns, cancels immediately on `Esc`, continues on the exact same provider once recovered, and pauses explicitly with actionable notice if the wait budget or retry cap is exhausted. Ordinary non-rate-limit 5xx/network errors remain on the fast bounded transient retry budget (3 retries, 2 s doubling, max 60 s).
- **`escalation`:** `enabled` (`true`), `specialistProfile`, `consecutiveFailuresThreshold` (2-20, default 3), `unproductiveTurnsThreshold` (2-30, default 4), `maxEscalationsPerTask` (0-20, default 3), `cooldownTurns` (1-50, default 3), `returnAfterResolved` (`true`). Distinguishes genuine repeated stalls from productive edits, active background tests, missing permissions, or provider outages.
- **`budgets`:** Eight independent `RoleBudget` objects (`executor`, `advisor`, `arbitrator`, `decisionEngine`, `summarizer`, `specialist`, `audits`, `totalTask`) plus per-model metered breakdown (`byModel`) aggregated across all roles without double-counting and surviving context rotations and restarts. Each budget supports `maxCalls` (explicit `0` blocks all calls), `maxTokens`, and `maxSpendUsd`, plus `onExhausted` (`"pause"` | `"apply-authorized-fallback"`). Metered USD spend limits are strictly skipped for subscription/coding-agent sessions (`is_subscription_or_agent = true`), and fallback never silently switches billing arrangements unless `allowBillingChangeOnFallback: true`.

### Structured handovers (`HandoverV1`) and transactional switching

Every `Compact` or `FreshSession` transition runs a 13-stage transactional
pipeline protected by an exclusive `transition_lock` and a persisted
write-ahead `TransitionJournal`:

1. Establish safe transition point & verify active tools/background checks are settled (defers switching while active background checks are running).
2. Capture verbatim `AuthoritativeState` directly from runtime state (original user objective, lock-free single-call `git --no-optional-locks status --porcelain=v2 --branch` snapshot, lifecycle phase, active Ralph loop name/iteration/max, advisor consultation & arbitration counts, unresolved advisory objections, confirmed audit findings, budget ledger, auth/billing pins, permission boundaries, verification status).
3. Invoke the independent tool-less summarizer (when configured) to produce `HandoverNarrative` JSON; redact secrets on input and output; neutralize tag breakouts; validate strict 12-key schema and reject contradictions with `AuthoritativeState`.
4. Resolve and validate destination profile existence, lifecycle/profile compatibility (`validate_profile_phase_compatibility`, respecting compatible custom profiles by role/capabilities/policy), executor/advisor/arbitrator capabilities, auth pins, billing continuity, target permission boundary, and budgets. Any failure aborts cleanly without mutating the active team or falling back silently.
5. Persist write-ahead transition journal (`inFlightTx`).
6. Non-destructively archive the previous `.jsonl` session (never deleted; inspectable via `/resume`) and close live external coding sessions (`close_live_coding_sessions`) whenever crossing a permission boundary (`Audit <-> non-Audit`) or switching engineering profiles so the destination phase never reuses an external agent session with stale permissions or prior-profile context ownership.
7. Initialize the destination session (`rotate_to_fresh_session`), inject the validated `HandoverV1` (or Stage-1 conclusion-withheld audit brief), rebase per-profile advisor/arbitrator overrides cleanly onto `advisor.json` (`apply_profile_override_for_transition`, preserving per-profile `advisorTimeoutSeconds`/`advisorRetries`/`allowArbitratorAsSubstituteAdvisor` without cross-profile bleed and blocking weakening while review is pending), suspend or resume Ralph loop preserving exact iteration counts and transferring ownership (`transfer_ownership`), clear any consumed pending approval activity, and synchronize live session/header/sidebar labels.
8. Commit target lifecycle phase, effective engineering profile, and `activeContextProfile` together in persisted state and clear the journal. If any stage fails before commit, roll back cleanly across session, model, advisor, and Ralph ownership; if interrupted by SIGTERM/crash, `recover_interrupted_transition()` deterministically rolls back pre-commit failures or completes post-commit adoption on restart (`-continue`) with confirmed audit findings intact and dead background PIDs reconciled cleanly.

### Commands and CLI

| Slash Command | CLI Equivalent | Purpose |
| --- | --- | --- |
| `/auto` | - | Open the 4-tab interactive Auto Mode panel (`Settings`, `Profiles`, `Rubric`, `History`) |
| `/auto on` / `/auto assisted` | `goshcoder auto on` / `assisted` | Switch to Assisted Auto (Jev recommends; you approve consequential transitions) |
| `/auto full` | `goshcoder auto full` | Switch to Full Auto (permitted transitions apply within policy and budgets) |
| `/auto off` / `/auto manual` | `goshcoder auto off` / `manual` | Switch back to Manual Mode (disabled) |
| `/auto status` | `goshcoder auto status` | Show live or persisted mode (`Status source: LIVE session` vs `PERSISTED`), phase, classification, profile, resolved model identities, configured vs. effective runtime drift, next scheduled audit (`NextAuditSchedule`), separated budgets, decision scopes (`task X/Y · sess A/B`), background jobs, and recovery notices |
| `/auto settings` | - | Open Settings tab (or print status in line mode) |
| `/auto profiles [list\|add\|rm]` | `goshcoder auto profiles [list\|add\|rm]` | Open Profiles tab, list profiles (`[ACTIVE]`, role thinking levels, `[sub]` marker), add, or remove profiles (rejects unknown flags and unsupported thinking levels) |
| `/auto profile reapply [--resume]` / `/auto reload-profile [--resume]` | `goshcoder auto profile reapply [--resume]` / `reload-profile [--resume]` | Safely validate and reapply updated profile assignments (provider, model, reasoning, auth, binary) to an active or paused mission, preserving budgets, findings, consultations, Git state, and Ralph iterations. If replacing an interrupted auditor, archives incomplete evidence and opens a fresh isolated Stage 1 session without double-counting unique audits or silently falling back to the previous provider |
| `/auto profiles export [path]` / `import <path>` | `goshcoder auto profiles export\|import ...` | Export or import credential-free portable profile/rubric bundles |
| `/auto rubric [list\|add\|rm]` | `goshcoder auto rubric [list\|add\|rm]` | Open Rubric tab, list rubric, or add/remove mapping rules |
| `/auto history [n]` | `goshcoder auto history [n]` | Show recent Auto Mode decisions (up to 200) with explicit authority, honest confidence (`unavailable` if missing), and policy outcome |
| `/auto explain [id]` | `goshcoder auto explain [id]` | Show structured rationale, Jev recommendation vs policy outcome, confidence kind, applied threshold, policy checks, and budget note |
| `/auto test [prompt]` | `goshcoder auto test [prompt]` | Connectivity smoke check (no prompt) or non-executing dry-run classification |
| `/auto shadow [n]` | `goshcoder auto shadow [n]` | Shadow-evaluate recent historical session prompts without mutating state |
| `/auto approve` / `/auto reject` | `goshcoder auto approve` / `reject` | Approve or reject a staged Assisted Auto transition (committing deterministic progression and staging durable dispatch) |
| `/auto pause [reason]` / `/auto resume [--reapply-profile]` | `goshcoder auto pause` / `resume [--reapply-profile]` | Pause (preserving pre-pause phase) or reconcile & resume Auto Mode without repeating completed stages (including deterministic Stage 1 → Stage 2 progression, `2.3.4` completed Stage 1 migration, `2.3.2` verified hardening recovery, and optional profile reapplication) |
| `/auto override <profile\|phase:X\|clear>` | `goshcoder auto override ...` | Pin a profile or phase explicitly over Jev (explicitly tracking `pending` / `validated` / `applied` / `rejected` state, applying at the next safe execution boundary without interrupting active turns), or clear overrides (`clear`) |
| `/auto audit [status\|recover\|submit <file>]` | `goshcoder auto audit [status\|recover\|submit <file>]` | Trigger an independent two-stage audit, inspect audit status/findings/next schedule, recover an unvalidated `2.3.1` audit transition to Stage 2, or submit a validated structured audit JSON |
| `/auto jobs [status\|reconcile [id\|--all]\|recover <id\|--all> [--status unverifiable\|cancelled\|failed] [--reason <text>] [--force]]` | `goshcoder auto jobs ...` | Inspect tracked background jobs (`running`, `unmonitored-external`, `completed`, `cancelled`, `failed`, `timed-out`, `unverifiable`), run trustworthy job-specific evidence reconciliation, or explicitly recover exceptional stuck jobs without fabricating a pass |
| `/auto set <key> <value>` / `/auto unset <key>` | `goshcoder auto set\|unset ...` | Set or remove a global dotted Auto Mode setting (including `rateLimitRecovery.*` and `audit.minDevelopment*`) |
| `/auto reset [state\|config]` | `goshcoder auto reset [state\|config]` | Clear workspace Auto Mode runtime state (default) or global config |
| `/sidebar [compact\|expanded\|focus\|overlay\|toggle]` | - | Switch Engineering Team & Provider Usage sidebar mode (also `F2`/`Alt+E`, `F3`/`Alt+S`, `F4`/`Alt+T`) |

Global CLI flag: `-auto` (enables Assisted Auto), `-auto=manual`, `-auto=assisted`, `-auto=full` on `goshcoder` / `goshcoder chat` / `goshcoder run`. When resuming an active workspace mission with `-continue` or `-resume`, GoshCoder (`2.3.6`) automatically restores the session's persisted active Auto Mode (`lastEffectiveMode`, such as `Full Auto`) even when global `auto.json` defaults to `Assisted Auto`, while strictly respecting explicit `-auto=manual` and deliberate user mode switches (never silently elevating permissions or autonomy).

### Troubleshooting Auto Mode

- **Parent mission restoration, Ralph lineage, and intelligent BLOCKED triage (`2.4.3`):** GoshCoder `2.4.3` separates the overarching parent mission (`parentMissionSummary`, full 65,536-character `originalObjective`) from temporary phases (`temporaryObjective`, `lastCompletedTemporaryObjective`), preserves mature Ralph mission lineage across archived session rotations and restarts without spawning replacement `auto-task-*` loops, restores parent mission context to both Ralph and the Advisor when Hardening completes, triages executor `<promise>BLOCKED</promise>` declarations against deterministic human boundaries and persisted mission authority, aligns external-agent Git checkpoint provenance (excluding `.ralph/`), prevents toolchain discovery probes (`command -v`, `--version`, `--help`) from poisoning Hardening checks, and reports structured `Pause diagnosis` and `LIMIT WARNING` telemetry in `goshcoder auto status`.
- **Stuck unmonitored external background jobs (`2.4.1` → `2.4.2`):** GoshCoder `2.4.2` automatically reconciles `unmonitored-external` jobs from trustworthy job-specific evidence (`TaskStop`, Claude stream-json `task_notification`, provider task output files, and read-only OS/WSL process conflict checks), transitions unverifiable stopped jobs to `unverifiable` (never fabricating a pass), arranges safe monitored or foreground verification, and automatically dispatches the mandatory advisor review once fresh passing verification succeeds. For exceptional cases that cannot be resolved automatically, run `/auto jobs status`, `/auto jobs reconcile [job-id|--all]`, or `/auto jobs recover <job-id|--all> [--status unverifiable|cancelled|failed] [--reason "<why>"] [--force]` (also available via `goshcoder auto jobs ...`).
- **Hardening running under incompatible `audit` profile from `2.3.5` (or pending `/auto override hardening`):** Run `goshcoder auto status`, `goshcoder auto resume`, `goshcoder auto override clear`, and `goshcoder -continue`. `2.3.6` atomically switches to the configured `hardening` team (workspace-write permissions + fresh-session handover), clears poisoned pre-implementation review markers without discarding Stage 2 approval, preserves Stage 1/2 evidence, commits, budgets, and Ralph iteration `10/50`, and resumes Full Auto cleanly.
- **Native Windows Codex CLI MCP approval rejection (`approval policy is never`):** `2.3.6` attaches MCP read-only annotations to GoshCoder relay tools and configures selective per-tool `mcp_servers.goshcoder.tools.<name>.approval_mode = "approve"` on the trusted `goshcoder` relay while retaining `sandboxPolicy: readOnly` (and excluding `resolve_audit_findings` during read-only audits). Structured fenced JSON fallback (`goshcoder-audit-result-v1`) + host-managed mandatory review remains active if a provider declines MCP calls.
- **Advisor timeouts during mandatory audit/hardening approval:** Mandatory review gates never interpret a timeout as `proceed` and never lift a feature freeze. Per-profile `advisorTimeoutSeconds`, `advisorRetries`, `advisorRetryOnTimeout`, and `allowArbitratorAsSubstituteAdvisor` are isolated per profile, 60-second unavailable cooldowns prevent repetitive consultation loops, and authorized substitute advisors enforce strict self-review and self-arbitration bans.
- **Completed Stage 1 audit stayed idle in `2.3.4` (or `/auto resume` repeated Stage 1):** In `2.3.5`+, `goshcoder -continue`, `goshcoder auto resume`, and `/auto resume` all reconcile persisted audit state through `reconcile_lifecycle` before dispatching work. Completed Stage 1 results (`audit-1-5`, findings, spend, archived attempts) are preserved verbatim; missing audit-specific advisor approval is obtained automatically (rejecting unrelated general `proceed` verdicts); Jev retention cannot block mandatory Stage 1 -> Stage 2 progression; and durable `PendingStageDispatch` prevents duplicate Stage 1 or Stage 2 execution.
- **Configured profile updated while a mission or audit is paused (profile drift):** Run `goshcoder auto status` to inspect configured vs. effective runtime assignments, then run `goshcoder auto profile reapply --resume` (or `/auto profile reapply --resume` in chat). GoshCoder validates the new provider/model/reasoning/auth/binary before switching, preserves budgets, findings, consultations, Git state, and Ralph iterations, preserves already-completed Stage 1 results (`2.3.5`), and, when replacing an incomplete auditor, archives incomplete evidence and opens a fresh isolated Stage 1 session without double-counting unique audits or silently falling back to the old provider or metered API.
- **Session resumed in Manual mode during an active audit:** In `2.3.4`, `-continue` / `-resume` automatically restores the persisted active Auto Mode (`lastEffectiveMode`) unless `-auto=manual` is explicitly passed, and warns explicitly if opened in Manual mode while an independent audit is active.
- **Repeated rate limits (`HTTP 429` / RPM / TPM / overload):** GoshCoder waits boundedly using `rateLimitRecovery` (honoring `Retry-After` headers and showing live countdowns, cancellable with `Esc`) and continues on the same provider without silently switching to a metered API. Tune via `/auto set rateLimitRecovery.maxTotalWaitSeconds <n>` or pause explicitly when exhausted.
- **Existing `2.3.2` session paused with `paused-low-confidence` after completing hardening:** Run `goshcoder auto status` (confirms `Recovery available`), then `goshcoder auto resume` (or `/auto resume` in chat) to complete the deterministic transition into `sustained` and resume your suspended Ralph loop at its exact prior iteration without repeating hardening.
- **Audit paused (`result-unavailable` or `result-malformed`):** The auditor ended without submitting a valid structured audit result after 2 bounded clarification attempts. GoshCoder preserved the raw narrative and refused to declare the audit clean; inspect `/auto audit status` and submit via `/auto audit submit <file.json>` or `/auto resume`.
- **Legacy `2.3.1` inconsistent audit warning on startup:** Run `goshcoder auto audit recover` to return safely to Independent Audit Stage 2 (without inventing findings), then submit the validated result via `goshcoder auto audit submit <file.json>` or continue interactively.
- **Decision engine HTTP 401/403:** Verify `TYPESAFE_API_KEY` (for `provider: "typesafe"`) or `OPENROUTER_API_KEY` (for `provider: "openrouter"`) via `goshcoder auth list` / `goshcoder providers`, then run `goshcoder auto test`.
- **Profile rejected during classification, reapply, or creation:** Run `/auto explain` to see which validation gate failed (unknown catalog model, missing external CLI binary, unsupported provider thinking effort, missing auth pin, circular fallback chain, billing change blocked without `allowBillingChangeOnFallback`, exhausted budget, or unresolved advisory objection preventing a switch to an advisor-disabled profile).
- **Shadow evaluation refused on external endpoint:** Enable `decision.allowShadowExternal: true` in `/auto settings` (or `/auto set decision.allowShadowExternal true`) if you intentionally want historical session prompts sent to a remote Jev endpoint.
- **Project `.goshcoder/auto.json` not applied:** Run `/trust` in the workspace first; untrusted project files are ignored by design.
- **Summarizer timeout, invalid JSON, or contradiction:** Set `summarizer.onFailure` to `"authoritative-state-only"` to fall back gracefully to verbatim runtime state during rotations, or `"pause"` to require human review.

### Auto Mode verification and known limitations

- **Current 2.4.x verification boundary:** The repository test suite contains
  regression coverage for 2.4.x configuration, Git, failover, mission scope,
  wizard behavior, state migration, and the 2.4.1 large-state hotfix. The
  [testing guide](testing/index.md) describes how to run it, and the
  [evidence index](evidence/index.md) records the documentation-time result.
  Release-time 2.4.0 native Windows live-provider, ConPTY, performance, and
  soak results remain in [CHANGELOG.md](../CHANGELOG.md); they are historical
  evidence, not tests automatically rerun for every later commit.
- **Automated, PTY, stress & 2-hour soak verification (`2.3.6`, historical):** Verified via **1,318 passing tests** across standard (`make test`) and hermetic (`make test-hermetic`) runs (`1,203` unit/UI + `30` Aperture + `7` `auto_mode` + `10` `auto_mode_audit_matrix` + `3` `auto_mode_hardening` + `11` `auto_mode_v233` + `25` `driven_agents` + `10` `lifecycle_reliability_v235` + `2` `live_reassignment_audit_v234` + `2` `mcp_servers` + `5` `provider_usage_v234` + `10` `runtime_integration_v236` covering all 43 mandatory regression scenarios, negative controls, and exact sanitized `2.3.5` GoshDOS migration: proven to fail `8/10` against unmodified `2.3.5` baseline `a04843ea` and pass `10/10` on `2.3.6`; `0` failures; `3` unchanged ignored artifact/timing helpers), `cargo fmt --check`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo audit` (`0` vulnerabilities), `install.sh`/`install.ps1` syntax validation, compiled-binary stress testing (`102.71 s`, `verdict=PASS`, `1,308` reconciliations, `105` complete cycles, `210` atomic profile transitions, `210` role exchanges, `210` permission transitions, `104` advisor timeout/recovery scenarios, `52` authorized substitutions, `52` unauthorized rejections, `52` interrupted-transition rollbacks, `52` restart recoveries, `52` pending overrides, `104` external tool correlations, `104` stale approval cleanups, `105` Ralph suspend/restore cycles, `0` anomalies, `0` orphans), and an uninterrupted **121.2-minute (`7,271.88 s`) compiled `2.3.6` release-binary PTY + lifecycle soak** (`verdict=PASS`, `718` samples, `28.18 MB` initial / `30.23 MB` median / `31.02 MB` max & HWM RSS, `0.2%` median / `0.6%` max CPU, `6` threads, `14` FDs, `0.0 FPS` idle redraws, `3.95 ms` median / `21.74 ms` p95 `F2` latency across `39` probes, `234` complete cycles, `468` atomic profile transitions, `117` advisor recovery events including `59` authorized substitutions and `58` unauthorized rejections, `78` HTTP `429` recoveries, `77` restart recoveries, `77` external tool correlations, `234` Ralph restorations with `0` drift, `$1.209000` expected == `$1.209000` observed / `0.0` USD drift, `39` resizes, `3/3` clean restarts, `0` anomalies, `0` leaked/orphaned child processes).
- **Live workstation verification vs. fixture boundaries (`2.3.6`):** Automated, stress, and soak suites use deterministic loopback HTTP fixtures and stand-in agent bridges. Separately, real workstation live testing on native Windows (disposable Git repository, isolated `GOSHCODER_AGENT_DIR`, API keys stripped, `$0.00` metered spend, loopback Jev/Summarizer fixture) verified the real installed **Codex CLI (`0.177.4`)**, **Claude Code (`2.1.302`)**, and **Muse Code (`1.4.28`)** binaries across all 24 autonomous lifecycle steps (including live native Windows Codex read-only `mcp-relay` Stage 1 & 2 submissions, `thread/compact/start` compaction, atomic `Hardening` team switch with `Opus High` fixing `RingBuffer.drain()`, `Astra XHigh` hardening review, atomic `Sustained` return resuming `Ember 1.1 Max` + Ralph `2/20 -> 3/20` + `15/15` passing unit tests + `0` orphans), plus a mixed-mode authorized substitute-advisor run (`503` primary stub + real `Claude Code Opus High` + real `Muse Code Wonder Full 1.0 Max`, `113.2 s`, `$0.00` spend, self-arbitration bar enforced). This 2.3.6 run used a loopback Jev/Summarizer fixture; it did not measure live Jev classification accuracy or live OpenRouter credit balance polling. The later 2.4.0 native Windows acceptance entry in [CHANGELOG.md](../CHANGELOG.md) records live OpenRouter Jev connectivity/classification and replacement execution.
- **External CLI read-only audit enforcement & Codex MCP approval posture (`2.3.6`):** External agents with official read-only enforcement (`codex-cli` `sandboxPolicy=readOnly` with selective per-tool `mcp_servers.goshcoder.tools.<name>.approval_mode = "approve"` + MCP read-only annotations on the trusted `goshcoder` relay while excluding `resolve_audit_findings` during audit, verified live on native Windows `codex.exe 0.177.4`; `claude-code` `--tools Read,Glob,Grep` + relay-only `--allowedTools mcp__goshcoder__*`; `muse-code` `:read-only` + `denyUnmatched`; `copilot-cli` `--deny-tool=shell --deny-tool=write`; `mistral-vibe` `ask`) run read-only during Independent Audit while keeping GoshCoder's relay tools attached; agents with soft plan/mode requests (`antigravity`, `kimi-cli`, `opencode-cli`, `devin-cli`) request plan mode honestly; agents without enforceable read-only flags (`kiro-cli`, `grok-build`) accurately report the limitation and retain the user's explicit permissions policy. External coding sessions close cleanly when crossing permission or profile boundaries so stale read-only sessions are never reused in Hardening or Implementation.
- **External CLI background-job visibility:** Native `bash` and Muse Code expose trackable background completion; Claude Code `stream-json` (`run_in_background`) and generic ACP agents do not expose OS PIDs or out-of-turn background exit events and are explicitly labeled `UnmonitoredExternal` until confirmed by fresh verification output.
- **External coding-agent context clearing:** Where a vendor CLI manages its own internal context without an official export/compact primitive, Auto Mode opens a fresh supported agent session seeded with GoshCoder's `HandoverV1` rather than claiming to have compacted opaque vendor-managed history.
- **Confidence calibration:** Raw Jev probabilities are not assumed perfectly calibrated; use `/auto test <prompt>` and `/auto shadow` to tune `confidenceThreshold` and `highImpactConfidenceThreshold` for discretionary routing before enabling Full Auto.

## GoshCoder 2.4.x: Configuration Wizard, Git Automation, Failover, and Mission Scope

> **Jev recommends discretionary engineering decisions. Rust enforces mandatory lifecycle and safety rules.**

### New CLI and slash commands

| Slash command (chat) | CLI subcommand | Purpose |
| --- | --- | --- |
| `/setup` / `/settings` | `goshcoder setup [--advanced] [--project] [--edit] [-C <dir>]` | Launch the interactive 10-stage Ratatui configuration wizard (`AutoSettings` schema v2, async cancellable provider discovery, searchable model/reasoning picker, unsaved-change guard) |
| `/config validate` | `goshcoder config validate [--json]` | Validate merged global + project configuration, schema version, and catalog/auth eligibility |
| `/config export [path]` | `goshcoder config export [--scope global\|project\|team\|preset\|profile] [--profile <name>] [path]` | Export a secret-free portable JSON bundle (`schemaVersion: 2`); strips all credentials and tokens |
| `/config import <path> [--global\|--project] [--yes]` | `goshcoder config import <path> [--project] [--dry-run] [--yes]` | Validate, preview exact diff, and apply a portable bundle without silently granting billing, Git, trust, or scope authorization |
| `/config backups` | `goshcoder config backups [--project]` | List recoverable timestamped atomic configuration backups. The `--project` option is accepted but currently does not filter the common backup listing |
| `/config rollback <backup> [--global\|--project] [--yes]` | `goshcoder config rollback <backup-path> [--project] [--yes]` | Preview and atomically restore a saved configuration backup |
| `/config abort` | - | Safely unwind a pending deferred configuration activation/transaction without losing active mission state |
| `/git status` | `goshcoder git status` | Show Git automation mode, repository/remote/branch authorization, worktree provenance, last checkpoint, and publication state |
| `/git checkpoint [msg] [--allow-unverified]` | `goshcoder git checkpoint [message] [--allow-unverified]` | Create a deterministic provenance-verified local checkpoint commit preserving unrelated dirty user files |
| `/git publish [--dry-run]` | `goshcoder git publish [--dry-run]` | Publish verified commits to the explicitly authorized remote/branch after all mandatory gates pass |
| `/git authorize ...` / `/git revoke` | `goshcoder git authorize --remote <name> --branch <branch> [--project] [--allow-hardening-ff] [--local-only]` / `goshcoder git revoke [--project]` | Explicitly grant or revoke automated Git publication authorization for the current repository |
| `/failover status` | `goshcoder failover status` | Show failover strategy, billing policy, configured profile vs. effective temporary team, active reason, provider availability, and pending restoration |
| `/failover test [role] [class]` | `goshcoder failover test [role] [class]` | Non-mutating simulation across roles (`executor`, `advisor`, `arbitrator`, `summarizer`, `jev`) and failure classes (`exhaustion`, `rate-limit`, `outage`, `auth-expired`, `budget`) |
| `/failover approve` | `goshcoder failover approve` | Approve a pending `recommendation-with-approval` temporary team switch |
| `/failover restore` | `goshcoder failover restore` | Safely restore the original configured engineering team at a safe boundary |
| `/scope status [--json]` | `goshcoder scope status [--json]` | Show authoritative mission scope authorization, pinned roadmap digest integrity, drift diagnostics, and pending clarification requests |
| `/scope authorize [ROADMAP.md ...]` | `goshcoder scope authorize [--roadmap <path>]... [--policy <policy>] [--objective <text>]... [--phase <title>]... [--exclude <text>]...` | Explicitly authorize a workspace mission roadmap, parsing approved phases and pinning document SHA-256 + structural fingerprints |
| `/scope decide <action> --request-id <id> [--note <text>]` (aliases: `/scope approve-action\|approve-phase\|approve-roadmap\|reject\|pause`) | `goshcoder scope decide <approve-action\|approve-phase\|approve-roadmap\|reject\|pause> [--request-id <id>] [--fingerprint <fp>] [--note <text>]` | Persist an explicit user decision bound to the reviewed pending clarification request |
| `/scope policy <policy>` | `goshcoder scope policy <strict-task-scope\|approved-roadmap-progression\|approved-roadmap-with-bounded-improvements\|ask-before-material-expansion>` | Update the workspace mission scope autonomy policy |

### `auto.json` schema version 2 additions and 2.3.x migration

- **Automatic non-destructive `v1 -> v2` migration:** Existing `2.3.x` (`version: 1`) configurations load seamlessly into `AutoSettings` (`version: 2`) preserving all custom profiles, rubric rules, budgets, advisor/arbitrator settings, and unknown forward-compatible fields (`#[serde(flatten)]`).
- **Atomic writes, backups, deferred activation & trust quarantine:** Every configuration write uses atomic temp-file + fsync + replace with timestamped backups (`backups/`). Edits during active turns or lifecycle transactions defer cleanly via `pendingConfigActivation` / `pendingConfigTransaction` without mutating active Ralph, audit, approval, budget, usage, background, or Git state. Revoking project trust (`/trust off` or `goshcoder trust off`) immediately reconciles live settings to global-only and quarantines unapproved project candidates across restarts.
- **`preset`:** Optional capability-driven preset ID (`single-agent`, `economical`, `taie`, `balanced`, `maximum-assurance`, `custom`).
- **`git` (`GitAutomationSettings`):**
  - `mode`: `"manual"` (default), `"local-checkpoints"`, or `"verified-publish"`.
  - `secretScanEnabled` (`true`), `allowIntermediateLocalCheckpoints` (`false`), trigger booleans (`checkpointOnRalphIteration`, `checkpointOnVerifiedMilestone`, `checkpointOnHardening`, `checkpointOnCorrectiveWork`, `checkpointOnContextRotation`).
  - `authorizedRepositories`: explicit per-repository records binding canonical repository identity, remote name, normalized push URL, destination branch, `allowHardeningFastForward`, `requireVerification`, and `requireAdvisorApproval`. Never populated automatically by imports.
- **`failover` (`FailoverSettings`):**
  - **Failover respects provider limits rather than bypassing them.**
  - `strategy`: `"disabled"`, `"ordered-deterministic"`, `"intelligent-recommendation"`, or `"recommendation-with-approval"`.
  - `billingPolicy`: `"subscription-only"` (default), `"prefer-subscription-with-authorized-metered"`, or `"any-authorized-within-budget"`.
  - `authorizedMeteredProviders`, `approvedFallbackModels`, `requireProviderFamilyDiversity` (`true`), `minAuditCapabilityTier` (`"advanced"`), `jevUnavailablePolicy`, `restorationPolicy` (`"next-safe-checkpoint"`, `"after-current-milestone"`, `"manual-only"`), `maxFailoverAttemptsPerTask` (`6`), `antiFlappingMinHoldSeconds` (`300`), `availabilityProbeIntervalSeconds` (`120`).
  - Enforces 3-way independence (an executor can never review its own work), preserves permanent `auto.json` profiles untouched, never invokes arbitration solely due to advisor outage, and never transfers existing bound approvals to a replacement reviewer.
- **`missionScope` (`MissionScopeSettings` & persisted `MissionScopeAuthorization`):**
  - `policy`: `"strict-task-scope"`, `"approved-roadmap-progression"`, `"approved-roadmap-with-bounded-improvements"`, or `"ask-before-material-expansion"`.
  - `allowRelatedCorrectiveWork`, `allowBoundedImprovements`, `useJevForAmbiguousScope`, `onScopeExpansion`, `defaultRoadmapPaths`.
  - Authoritative per-workspace `MissionScopeAuthorization` stores `missionId`, `authorizationRevision`, `scopeEpoch`, `approvedObjectives`, `roadmapDocuments` (pinned `authorizedSha256`, `authorizedCanonicalContentSha256`, `structuralFingerprint`, `authorizedPhaseKeys`), `approvedPhases`, `activePhaseId`, `permittedCorrectiveWork`, `explicitExclusions`, `workspaceBoundaries`, `approvedOneOffActions`, `rejectedExpansions`, `pendingClarification` (bound by `requestId` + `questionFingerprint`), and `decisionHistory`.

## MCP servers

GoshCoder can use Model Context Protocol servers you set up: their tools are
offered to GoshCoder's own models, and the same servers are handed to a
coding agent GoshCoder runs, so that whichever does the work has them.
Tools are the whole of it; see **Not supported** below.

### Setting one up

```sh
goshcoder mcp add files -- npx -y @modelcontextprotocol/server-filesystem .
goshcoder mcp add tracker --env TOKEN='${TRACKER_TOKEN}' -- tracker-mcp
goshcoder mcp add docs --url https://example.com/mcp --header 'Authorization: Bearer ${DOCS_TOKEN}'
goshcoder mcp list
goshcoder mcp remove docs
```

These edit `mcp.json` in the agent directory, which you can also write by
hand. It has the shape other tools use:

```json
{
  "mcpServers": {
    "files": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]},
    "docs": {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${DOCS_TOKEN}"}}
  }
}
```

| Kind | Keys |
| --- | --- |
| A program (stdio) | `command`, `args`, `env`, `cwd` |
| Remote | `url`, `headers`, `type` (`http`, `streamable-http` or `sse`; worked out when absent) |
| Either | `disabled`, `timeout` (seconds to start and list tools, default 30), `toolTimeout` (seconds for one call, default 120) |

- `${VAR}` and `${VAR:-default}` are filled in from the environment in
  `command`, `args`, `env` values, `cwd`, `url` and header values. A
  variable that is not set and has no default makes that server unusable,
  and it is said which variable; the server is not started with an empty
  value in its place.
- A name is letters, digits, `_` and `-`, at most 64 characters.
  `goshcoder` is kept for GoshCoder's own helper.
- The file is written with mode 0600, since it can hold tokens. Keys this
  version does not know are kept when the file is edited.
- A program's environment is GoshCoder's own plus its `env`. It runs in the
  workspace unless `cwd` says otherwise.

**A project's servers.** `.mcp.json` in the workspace (or at the repository
root) is read only in a project you trust. A server is a program a
repository chose to run on your computer, so in a project you have not
trusted the file is not opened at all; chat says at startup that it is
there, and `/trust` starts its servers. A project's server does not replace
one of yours with the same name.

### In a session

`/mcp` lists each server with where it came from, its state (starting,
ready with its tools, failed and why, disabled) and its tools.
`/mcp reconnect [name]` reads both files again and starts one server or all
of them again. Only the names of `env` variables and headers are ever
shown, never their values.

Each tool is offered to the model as `mcp__<server>__<tool>`. A name that
does not fit what model providers accept (64 characters of letters, digits,
`_` and `-`) is shortened and ends in eight characters that keep it
distinct. A tool's result is its text, cut at 2,000 lines or 50 KiB like any
tool's, and up to four pictures.

- With no server set up there is nothing: no thread, no process.
- Servers start in the background when the session does. The first request
  waits for those still starting, up to their `timeout`, then goes on
  without them and says which; their tools join a later request.
- `-tools=false` means no MCP tools. While a plan is being made in
  [Planner](#extensions), MCP tools are neither offered nor run.
- What a server says of its tools and what its tools return go to the model
  as tool descriptions and tool results, like any tool's, and never into
  the system prompt.
- A stopped turn stops a call that is running, and the server is told.

### With a coding agent

A session on a coding agent starts none of these servers itself. The agent
is given them for its work and runs its own copies. Each of the eleven
takes them its own way:

| Agent | How it is given servers |
| --- | --- |
| The eight that speak the Agent Client Protocol | the `mcpServers` list a session is opened, loaded or resumed with |
| Claude Code | the file its `--mcp-config` names |
| Muse Code | `config.mcpServers` on `session/start` and `session/resume`, on a connection that asked for the `sessionMcp` capability when it began, as Muse Code's documentation requires; each server is marked optional, so one that fails to start costs its tools and not the session |
| Codex | `config.mcp_servers` on `thread/start` and `thread/resume`, with your time limits. Per-thread `config` is in Codex's published schema and not described in its prose documentation; `mcp_servers` is its documented configuration key |

- Only for the work itself, and only where it may act. A consultation gets
  none, and while a plan is being made the agent's session is given none;
  it has them back when the plan is carried out.
- An agent takes what it says it takes. Every protocol agent takes servers
  that are programs; one that does not say it takes servers reached over
  HTTP is not given those, and the reply says once which were left out. A
  server with a `cwd` is not passed on, because neither form can say where
  a server runs.
- Whatever is in `env` and `headers` goes to the agent's process, which
  needs it to start the server, and nowhere else: not to a model provider,
  the advisor, a log or the transcript.
- Muse Code and Codex take servers when a session begins and keep them.
  So with servers set up (or the advisor on, whose helper is one), a plan
  with either is made in a session of its own that was begun with none,
  and is told what was said so far; the work is then done in one begun
  with them. The other agents drop and regain servers in the same session.
- A Muse Code that will not begin a connection with the capability, or
  refuses a session over its servers (one of yours has the name of a
  server set up in Muse Code itself), is used without them, and the reply
  says which did not go.
- Whether an agent asks before calling one of these tools is the agent's
  own rule, as for any of its tools.

### Not supported

Resources, prompts, sampling, elicitation, logging, progress and
completions. Sign-in flows: a server that wants a token gets it from
`headers`, and one that answers 401 is reported with that advice. The
older SSE transport for GoshCoder's own models (such a server is still
handed to an agent that takes it). A server's `instructions`, its tools'
output schemas and annotations are ignored. A server lists at most 256
tools here, and a tool whose input schema is over 64 KiB is left out and
said to be.

The tests for this run against a stand-in server (`tests/mcp/server.py`)
and an HTTP server inside the tests. GoshCoder's own helper, which is an MCP
server it hands to a coding agent, has carried the advisor's consultations
for Muse Code in real use.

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
either way. A workspace's `.mcp.json` is held to the same rule, more
strictly: untrusted, it is not read at all ([MCP servers](#mcp-servers)).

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
  re-read the file under them, so nothing one writer stored (a key from
  GoshCoder, a token pi refreshed) is lost to a racing writer. GoshCoder
  itself renews no stored login. A stored key is read the way pi reads it: a
  leading `!` runs the rest as a command and uses its output, and `$NAME` or
  `${NAME}` is taken from the environment (`$$` and `$!` are a literal `$` and
  `!`); `auth set` and `/login` say so when a key you paste would be read that
  way. A credential of a sign-in GoshCoder no longer performs (see
  [Use](#use)) is never sent anywhere and never deleted for you; messages
  about it name the file or the variable that holds it, never its value. The
  0600 here and below is a Unix guarantee: Windows has no permission bits, so
  those files are protected by whatever ACLs they inherit from your user
  profile instead.
- **Local servers** (the callback of OpenRouter's sign-in, Planner review)
  bind loopback only, check the `Host` header when one is sent, validate the
  CSRF token (OpenRouter's callback, which carries no state, relies on a
  random path instead), and set no-store and CSP headers. Loopback does not
  keep out other users of the same machine.
- **How requests identify themselves.** Providers see GoshCoder (or pi's
  shapes, where a provider expects them), and since 2.0.0 nothing signs in
  as a vendor's own client. The integrations this note used to name are all
  gone:
  - until 1.2.0 Grok CLI sent the official Grok CLI's client identifier,
    version and user agent, and Anthropic subscription logins used the
    Claude Code request shape. 1.3.0 removed both, with the Meta login that
    minted a key through the Muse Code key endpoint;
  - until 1.3.1 four more logins signed in as an application the vendor
    registered for a client of its own, as pi's do: `github-copilot` with
    the GitHub OAuth application of VS Code's Copilot Chat and that editor's
    headers, `openai-codex` with the Codex CLI's client id, `xai` with the
    client id of xAI's command-line client and its `grok-cli:access` scope,
    and `kimi-coding` with the Kimi CLI's client id. 2.0.0 removed all four.

  Each of those plans is used by running the vendor's own program instead
  (`copilot-cli`, `codex-cli`, `grok-build`, `kimi-cli`, `claude-code`,
  `muse-code`), which is the route the vendor documents for other programs.
  The one sign-in left, `openrouter`, is OpenRouter's flow for third-party
  applications: it names no client and mints an ordinary API key. Web search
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
  anything. With the advisor on, the same helper carries an agent's
  consultations to it, so the token also allows asking the advisor
  something: that spends the advisor's allowance, within the limits the
  advisor keeps for any model, and sends the advisor what a consultation
  sends it. For the agents that speak the Agent Client Protocol the helper's
  address and token go to the agent with the session, in the list of MCP
  servers, rather than in a file. **Full permissions** for an agent are only ever your own choice:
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
host and package manager, custom `models.json` loading and LSP; see
**Deviations from pi** for the details and the reasoning. MCP servers are
supported as of 1.3.0, for tools only: see [MCP servers](#mcp-servers) for
what is left out.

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
  builds and passes the test suite on Windows in CI. Native Windows 11
  workstation acceptance has also exercised ConPTY wizard layouts, external
  coding-agent sessions, Git automation, failover, and long-running lifecycle
  soaks, as recorded in [CHANGELOG.md](../CHANGELOG.md). Those runs are
  specific to their release, workstation, and installed agent versions; CI
  still parse-checks `install.ps1` and the release workflow exercises
  `install.sh` through a local archive round trip, while other Windows
  versions, terminals, and agent versions remain unverified.
- `/tree` still records a synthetic branch summary where pi writes one only
  on request.
- The coding agents GoshCoder runs, and the advisor with them: Muse Code
  doing the work with Claude Code (Opus) advising has been run on a real
  project, on Windows, under Strict in a Ralph loop, and the two defects
  fixed in 2.1.1 came out of it. The automated suite drives a stand-in for
  each of the eleven agents, written from its vendor's documentation. Known
  limits: Antigravity, Kiro and OpenCode cannot be held to reading from
  outside them, so a consultation or a plan with one of them rests on what
  it is told (see **As the advisor, and with the advisor**); OpenCode asks
  about almost nothing unless your own OpenCode permissions make it, so the
  `ask` level does not make it ask; Grok Build is sent no pictures and
  reports no context figures GoshCoder reads; Devin may refuse a session
  that relies on its stored sign-in, and xAI's terms could not be read (both
  under **The vendors' terms**); the advisor's holds before a step do not
  apply inside an agent's turn; an agent's models appear in `/model` only
  after its first session; on Windows, stopping a Claude Code turn ends its
  run and resumes the session.
- Commands a coding agent leaves running in the background (2.1.0): only
  Muse Code's are followed to their end. The other ten agents do not report
  such ends in a form GoshCoder reads, so a command one of them leaves
  running is known to have started and no more; the agent is told once to
  wait for it, and after that the advisor has only the agent's word for how
  it ended. A turn Muse Code starts by itself when a background command
  ends (a "wake turn") is not handled: only the command's end is read. A
  command still running after 30 minutes is given up on and recorded as
  neither a pass nor a failure, and stays so if its end is reported later.
  How Muse Code reports such an end is taken from the type declarations in
  Meta's published SDK. A command started so that nothing can follow it
  (`Start-Process`, `Start-Job`, `start`, a trailing `&`) is never followed,
  for any agent: it is recorded as started, with no result. See
  [Commands an agent leaves running](#commands-an-agent-leaves-running).
- Not every stale or risky situation is detected: shell commands are read
  by pattern, a program GoshCoder does not know is followed as a check, and
  a change nobody recorded is seen only through git. The reading of
  PowerShell and `cmd` lines is new in 2.1.1 and covers the common commands,
  not the languages.
- The three logins removed in 1.3.0 (`grok-cli`, the Claude Pro/Max login of
  `anthropic`, the device login of `meta`) took with them the Grok CLI
  extras that had no counterpart elsewhere: several accounts with rotation,
  the weekly usage report, and Grok Imagine with its `image_gen` tool.
  GoshCoder has no image generation now.
- The sign-ins removed in 2.0.0 (`openai-codex`, `github-copilot`, and those
  of `xai` and `kimi-coding`) leave no way to use a ChatGPT, Copilot, Grok
  or Kimi Code plan except through its agent (`codex-cli`, `copilot-cli`,
  `grok-build`, `kimi-cli`). What a model reached that way can do is the
  agent's to say: GoshCoder's own tools, its workspace confinement and the
  advisor's holds before a step do not apply inside an agent's turn. A
  Copilot plan's models are no longer bundled or listed by GoshCoder: they
  appear in `/model` after `copilot-cli`'s first session, as any agent's do.
- Nothing renews a stored login. A login another tool stored (`radius`,
  from pi) is used until it expires and then reported, not refreshed.
- Pictures are attached by path only: nothing is read from the clipboard,
  nothing is resized, and a picture over 5 MB is refused.
- Independent arbitration and subscription usage reporting (2.2.0):
  - Subscription allowance reporting depends strictly on each coding agent's
    official interface. Muse Code (`usage/read` / `usage/changed`), Codex
    (`account/rateLimits/read` / `account/rateLimits/updated`), and Claude Code
    (`rate_limit_event` passively during turns) expose official quota/rate-limit
    signals; standard ACP does not include a universal subscription quota RPC,
    so the eight ACP-driven agents display `allowance: unavailable` unless the
    agent explicitly advertises `agentCapabilities.quota`.
  - External agents that cannot enforce read-only behavior from outside
    (`antigravity`, `kiro-cli`, `opencode-cli`) are refused as arbitrators.
  - All 2.2.0 arbitration, allowance-reporting, GoshDOS end-to-end, accelerated
    105-iteration stress, and 60+ minute real-time soak tests exercise the
    compiled `goshcoder` binary against deterministic protocol stand-ins and a
    local mock OpenAI-compatible HTTP server; live third-party provider accounts
    were not run during automated verification.

## Deviations from pi

Documented at the top of each ported file. The notable ones:

- **Compat plumbing.** Per-API compat settings are detected from the provider
  and base URL and then overridden by the model's `compat` entry, as in pi.
  Six keys are deliberately unread: `supportsMidConvoSystemMessages`,
  `supportsMidConvoToolAdditions` and `supportsMidConvoToolChanges` (GoshCoder
  has no mid-conversation system messages, so tools and the system prompt are
  always sent up front), `allowedFallbackModels` (Anthropic server-side
  fallback is not ported), and `supportsAdditionalTools` and
  `supportsToolSearch` (deferred tool loading: only the ChatGPT sign-in's
  protocol loaded tools after the first declaration, and it went in 2.0.0;
  some catalog models still carry the two keys).
- **No SDKs.** Provider requests are hand-rolled blocking HTTP plus an SSE reader
  rather than the OpenAI, Anthropic, Google, and AWS SDKs.
- **Sign-ins.** pi signs in to subscriptions; GoshCoder, as of 2.0.0, does
  not. Of pi's logins it keeps one, OpenRouter's, whose result is an API
  key. Every other provider takes an API key (or a gateway, or cloud
  credentials), and a plan is used by running the vendor's own agent.
  - **Not ported any more: OpenAI Codex, GitHub Copilot, xAI, Kimi Code.**
    GoshCoder ported pi's logins for these, with their token refresh, until
    1.3.1: Codex's browser and device-code logins with the
    `openai-codex-responses` request shape; pi's `github-copilot.ts` (the
    device login, the Copilot token minted from the subscription, the
    account's model list); xAI's login at `auth.x.ai`; Kimi Code's device
    login. 2.0.0 removed all four. `openai-codex` and `github-copilot` are
    no longer providers (the plans are used through
    [`codex-cli` and `copilot-cli`](#coding-agents-goshcoder-runs-for-you)),
    and `xai` and `kimi-coding` take an API key (the plans are used through
    `grok-build` and `kimi-cli`). A login pi wrote for any of them to a
    shared `auth.json` is something GoshCoder leaves alone and does not use;
    see [Use](#use). `GOSHCODER_XAI_OAUTH_CLIENT_ID`, `KIMI_CODE_OAUTH_HOST`
    and `KIMI_OAUTH_HOST` are read by nothing now, and
    `COPILOT_GITHUB_TOKEN` is not a credential of GoshCoder's any more.
  - **No stored login is renewed.** pi renews the tokens of its logins.
    GoshCoder has no login left that needs it: OpenRouter's key does not
    expire, and
    a login pi stored for a provider GoshCoder cannot sign in to (`radius`)
    is used until it expires and reported once it has.
  - **Not ported any more: Anthropic.** pi has a Claude Pro/Max login, and
    GoshCoder ported it, with the Claude Code request shape its tokens need,
    until 1.2.0. 1.3.0 removed the login and that request shape: `anthropic`
    takes an API key, requests with a key are what they were, and the plan
    is used by running Claude Code
    ([`claude-code`](#coding-agents-goshcoder-runs-for-you)). A Claude login
    pi wrote to a shared `auth.json` is therefore something GoshCoder leaves
    alone and does not use; see [Use](#use) for what it does instead.
  - **Browser sign-in** answers the browser only after the code exchange, as
    pi's callback server does, so the page reports a rejected code instead of
    claiming success; a provider redirect carrying `error=` ends the login
    with its reason.
  - **OpenRouter** uses pi's PKCE flow, which mints a permanent API key
    through a state-less callback on an ephemeral port with a random path.
    It is OpenRouter's flow for third-party applications: no client is
    registered and no client id is sent. The key is stored as pi stores it,
    so `auth.json` stays interchangeable.
  - **xAI (Grok)** has no sign-in. Until 1.3.1 `xai` signed in at xAI's own
    OIDC server, `auth.x.ai`, against the client id of xAI's command-line
    client; what that authenticated was a consumer Grok subscription. 2.0.0
    removed it, and `XAI_API_KEY` is unaffected. A SuperGrok or X Premium+
    plan is used by running Grok Build
    ([`grok-build`](#coding-agents-goshcoder-runs-for-you)). The separate
    `grok-cli` provider, which signed in the same way and sent requests to
    the endpoint the official Grok CLI uses, was removed in 1.3.0.
  - **Meta** has no sign-in. Until 1.2.0 a device login at `auth.meta.com`
    minted a Model API key at `api.meta.ai/muse-code/key`; 1.3.0 removed it.
    Meta's Model API is served on the OpenAI Responses shape at
    `api.meta.ai/v1`, as in pi's catalog, and a key you supply (`/login meta
    key`, `goshcoder auth set meta`, or `META_API_KEY`) travels as an
    `Authorization` header.
  - **GitHub Copilot** has no provider. Until 1.3.1 `github-copilot` was
    pi's `github-copilot.ts`: GitHub's device-code login, a short-lived
    Copilot token minted from the subscription and re-minted as it neared
    expiry, Copilot's editor headers on every request, and the account's
    `/models` list deciding what `/model` offered. 2.0.0 removed the
    provider with its bundled models. A Copilot plan is used by running
    GitHub Copilot CLI
    ([`copilot-cli`](#coding-agents-goshcoder-runs-for-you)), which lists
    its own models. pi's catalog still has `github-copilot` (and
    `openai-codex`), so their models are dropped when `catalog.json` is
    loaded: see [Provider coverage](#provider-coverage).
  - **No sign-in as Muse Code.** Versions up to 1.1.0 had a `meta-muse`
    provider (from the `pi-meta-muse-auth` extension) that signed in to a Muse
    Code subscription from GoshCoder and minted a key against it. Meta says a
    subscription works only through Muse Code, so that provider is gone and
    Muse Code itself is run instead:
    [`muse-code`](#coding-agents-goshcoder-runs-for-you). A `meta-muse` entry
    left in `auth.json` is not read or used; `goshcoder auth logout
    meta-muse` removes it. An advisor or a saved default that named a
    `meta-muse` model has to be pointed at `muse-code` (or `meta`).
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
  packages, custom `models.json` loading and LSP are not implemented. MCP
  servers are GoshCoder's own implementation ([MCP servers](#mcp-servers)),
  reading the `mcp.json` shape other tools use; it offers a server's tools
  and none of the protocol's other features.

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

Ports are written against a local clone of the upstream source. The
conventional location is `reference/earendil-works_pi`, which is gitignored;
it is pi's code, not GoshCoder's, and is never committed here:

```sh
git clone https://github.com/earendil-works/pi reference/earendil-works_pi
```

The directory name is arbitrary. Use the same path consistently in your local
notes so file references remain easy to follow.

Read the TypeScript before porting anything, and name the file you read in a
comment at the top of the Rust file. That comment is what lets the next person
check a port against its original instead of guessing at intent.

The [handbook](handbook/index.html) has the architecture, data-flow
diagrams, module map and a way to exercise the interface without a provider
account. `docs/handbook/index.html` is generated: edit the Python modules in
`docs/handbook/src/` and run `python3 docs/handbook/src/build.py` (standard
library only), and keep it in step with this reference and the user guides.

## License

GoshCoder is MIT-licensed: see [`LICENSE`](../LICENSE).

It is a derivative work of [pi](https://github.com/earendil-works/pi),
Copyright (c) 2025 Mario Zechner, used under the MIT License.
[`NOTICE`](../NOTICE) reproduces that copyright and credits every other project
adapted here: `pi-web-access`, Plannotator, `pi-ralph-wiggum`,
`pi-claude-code-tui`, OmniRoute, `pi-btw`, Aperture and
computer-use-linux: with its author, repository and
licence. If you redistribute GoshCoder or a build of it, carry `NOTICE` with
it: that is the condition every one of those licences attaches. (`pi-grok-cli`
was credited there until 1.2.0; its adaptation was removed in 1.3.0, and the
credit with it.)
