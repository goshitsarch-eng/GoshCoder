<div align="center">

# GoshCoder

**A coding agent for your terminal.**
Ask it about your code, and it reads, edits and runs things for you.

[![CI](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml/badge.svg)](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml)

![GoshCoder reading a project's README and answering a question about it](docs/screenshots/chat.png)

</div>

GoshCoder is a fast, single-binary coding agent written in Rust. It is a
reimplementation of [pi](https://github.com/earendil-works/pi), so it speaks
the same session and credential formats, and it runs on Linux, macOS and
Windows.

It reaches a model in two ways: **API keys, and the coding agents you already
have.** Give it an API key (or a gateway, or your cloud credentials) for a
provider's API, or let it run a coding agent you have installed and signed in
to. Since 2.0.0 it does not sign in to anyone's subscription itself: a
ChatGPT, Copilot, Claude, Grok, Kimi Code or Muse Code plan is used through
the vendor's own agent, which GoshCoder runs for you.

## What you get

- **Any model you have an API key for.** 42 providers take a key, a gateway
  or your cloud credentials, among them Anthropic, OpenAI, Google, xAI, Meta,
  DeepSeek, Mistral, Bedrock and OpenRouter.
- **The coding agent you already have.** A subscription is used inside the
  vendor's own agent, and GoshCoder can run that agent for you and show its
  work here: Claude Code, Codex, GitHub Copilot CLI, Grok Build, Kimi Code
  CLI, Mistral Vibe, OpenCode, Devin, Kiro, Antigravity or Muse Code, as
  installed and signed in on your computer. GoshCoder never sees that
  sign-in.
- **Real coding tools.** It can read, search, edit and create files and run
  shell commands, confined to your project folder.
- **Your MCP servers.** Set one up with `goshcoder mcp add` and its tools go
  to whichever model is working, including a coding agent GoshCoder runs.
- **Conversations that keep.** Every session is saved; pick up where you left
  off with `goshcoder -continue`, or browse with `-resume`.
- **Plan first, if you like.** `/planner` has the agent write a plan you review
  and approve in your browser before it touches any code.
- **A second opinion from any model.** `/advisor` has a second model, on any
  provider or agent and paid for the way you already pay for it, review the
  plan before work starts, weigh in on risky steps and stuck debugging, and
  check the result before the agent calls it done.
- **Long jobs and side questions.** Ralph loops (`/ralph`) work through a task
  over many iterations, with a model or with a coding agent GoshCoder runs;
  `/btw` asks a quick side question without cluttering the conversation.
- **Built-in web search**, plus optional gateways (OmniRoute, Tailscale
  Aperture) and desktop control on Linux.
- **Stays light in long sessions.** Since 1.3.0 a key press or a streamed
  frame costs what changed, not the length of the conversation (measured on
  a 3.5 MB session: 8.9 ms of CPU a key press down to 0.7 ms), and an agent
  you have not used for ten minutes is stopped until your next message.

## Install

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1 | iex
```

The installers download the latest release for your platform and check its
checksum before installing. To build it yourself instead, install
[rustup](https://rustup.rs), clone the repository and run `make install`;
rustup fetches the Rust version the project pins.

## Get started

Open a terminal in your project and run:

```sh
goshcoder
```

The first time, a list of providers appears. Pick one, paste its API key, and
start typing. If you have one of the coding agents installed and signed in,
choose one of its models instead: `/model`, or `goshcoder -m
codex-cli/default`.

![The provider picker that opens on first launch, as it looked in 1.1.0](docs/screenshots/first-launch.png)

(The picture is from 1.1.0 and predates 2.0.0. Of the rows it shows, only the
three API-key rows exist now. The six sign-in rows are gone: the `anthropic`
subscription, `grok-cli` and the `meta` account since 1.3.0, and
`openai-codex`, the `xai` account and `github-copilot` since 2.0.0.)

Type `/` at any time to see what you can do:

![The command palette, listing commands such as /help, /model and /login](docs/screenshots/commands.png)

A few things worth knowing:

| Type or press | To |
| --- | --- |
| `/` | see every command |
| `Ctrl+L` or `/model` | switch model |
| `/login` | add a provider's API key |
| `/resume` | go back to an earlier conversation |
| `/advisor` | have a second model review plans and finished work |
| `/compact` | summarise a long conversation to free up room |
| `Esc` | stop the current reply |
| `/help`, `/hotkeys` | list commands and shortcuts |

For one-off questions in scripts, use `goshcoder run "your question"` (add
`-tools` to let it use tools).

## A second model as advisor

One model does the work; another reviews it at the moments that matter. The
advisor can be any model GoshCoder can reach, on the same provider or a
different one, paid for however you already pay for it: an API key, a
gateway, or a subscription through its own agent (`codex-cli`,
`copilot-cli`, `claude-code`, `grok-build`, `kimi-cli`, `muse-code` and the
rest), which advises read-only.

```text
/advisor                  choose a model, a policy, limits; test the connection
/advisor on
```

![A task where the advisor asked for the plan to be revised, approved the corrected plan, and reviewed the finished work](docs/screenshots/advisor.png)

With the default **Balanced** policy the primary model consults the advisor
on its plan, before high-risk operations, when the same check keeps failing,
and before it reports substantial work complete, and GoshCoder holds file
changes at those points until it has. For the decisions that matter the
advisor first assesses the problem from the evidence alone, and only then is
shown what the primary model proposes. A `revise` has to be answered. If the
two models still disagree after three rounds, the exchange stops and both
positions are put to you.

Worth knowing before you turn it on:

- An advisor on another provider is sent excerpts of your session: requests,
  project instructions, diffs and the files under discussion. GoshCoder says
  so when you choose one, and leaves credentials out.
- The credential you pick is pinned. If it stops working, the consultation
  fails and says so; it is never quietly sent through another key instead.
- It costs requests and time on both accounts. `scripts/advisor-eval.py`
  measures how much on your own tasks, with the advisor off, on, and with
  independent review.
- The screenshot and the tests use scripted models on a local gateway. In
  real use it has run with Claude Code advising Muse Code, under Strict; the
  [reference](docs/reference.md#how-the-advisor-is-tested) says what is
  tested and how.

## The coding agent you already have

A subscription is used inside the vendor's own coding agent. GoshCoder can
run eleven of them for you and show the work in this interface, if the agent
is installed and signed in: Claude Code, Codex, GitHub Copilot CLI, Grok
Build, Kimi Code CLI, Mistral Vibe, OpenCode, Devin, Kiro, Antigravity and
Muse Code.

```sh
goshcoder providers                # says which agents are installed, and who pays
goshcoder -m claude-code/default   # or codex-cli/…, copilot-cli/…, grok-build/…,
                                   # kimi-cli/…, mistral-vibe/…, opencode-cli/…,
                                   # devin-cli/…, kiro-cli/…, antigravity/…,
                                   # muse-code/…
```

This is how every subscription is used: ChatGPT through Codex, GitHub
Copilot through Copilot CLI, Claude through Claude Code, Grok (SuperGrok, X
Premium+) through Grok Build, Kimi Code through Kimi Code CLI, Muse Code
through Muse Code. Earlier versions also signed in to some of these plans
themselves, as the vendor's own client. 1.3.0 removed the Claude Pro/Max,
Grok CLI and Meta logins, and 2.0.0 removed the rest: the `openai-codex`
(ChatGPT) and `github-copilot` providers, and the sign-ins of `xai` and
`kimi-coding`, which keep their API keys. The one sign-in left is
`goshcoder auth login openrouter`, OpenRouter's own flow for other
applications, which gives you an ordinary OpenRouter API key.

**Coming from an earlier version.**

| You used | Now |
| --- | --- |
| `openai-codex/…` (a ChatGPT plan) | install Codex, run `codex` once and sign in there, then `goshcoder -m codex-cli/default` |
| `github-copilot/…` (a Copilot plan) | install GitHub Copilot CLI, run `copilot login`, then `goshcoder -m copilot-cli/default` |
| the `xai` sign-in (a Grok subscription) | install Grok Build, run `grok login`, then `goshcoder -m grok-build/default`. The xAI API with `XAI_API_KEY` is the other route, billed per use |
| the `kimi-coding` sign-in (a Kimi Code plan) | install Kimi Code CLI, run `kimi login`, then `goshcoder -m kimi-cli/default`. A Kimi Code API key in `KIMI_API_KEY` is the other route |

A login left over from any of these is not used, is never deleted for you,
and is never quietly replaced by an API key: `goshcoder providers` says what
to do, and `goshcoder auth logout <provider>` is how you move on. A model or
setting that still names `openai-codex` or `github-copilot` is reported with
the same advice. The [reference](docs/reference.md#use) has the details and
the exact messages.

The agent does the work, with its own tools, permission rules and sign-in.
GoshCoder sends your messages, shows what it does, and asks you when it wants
permission or has a question. It never sees the agent's login, and it can be
your advisor too, read-only.

With `/advisor` on, the agent doing the work can consult the advisor itself:
it is given a `consult_advisor` tool and told so. That goes for all eleven
agents. GoshCoder also asks the advisor to review when a turn that changed
several files ends. If the agent's tests ran before its last change, that
review is not made on stale results: the agent is sent back to run them
again, and the review is asked for when it has. A test's log under `build/`
is not a change, a listing of file hashes is not a test, and an agent that
is the advisor may read your project to answer, and nothing more.

![A session where the agent asked a question, was answered, and now asks before changing a file](docs/screenshots/agents.png)

Worth knowing:

- What the agent may do is set in the agent, not here. GoshCoder's own tool
  switches do not reach inside its work.
- Planner works with an agent: it plans read-only, you review the plan, and
  it carries out what you approved. `/compact` asks the agent to compact its
  own context, and `/model` and the thinking level are passed on to it. Any
  model the agent knows can be named: `-m claude-code/opus[1m]`.
- `/permissions` is the setting for yolo. It opens a picker: `ask` (the
  default), `full` for this session, `full always` to save it for every
  session on this computer, and `ask always` to take that back. `-yolo` on
  the command line does the same for one run. Full permissions is
  the agent's own allow-everything mode: every tool, nothing asked, no
  sandbox (Claude Code's `--dangerously-skip-permissions`, and each other
  agent's equivalent). Nothing but you turns it on, and nothing in a project
  can. Use it in a container or a checkout you can throw away.
- Your MCP servers (`goshcoder mcp add`, or `mcp.json`) go to the agent with
  its work, and it runs them itself: all eleven agents take them. Not while
  it plans, and not when it is only consulted.
- Pictures go to the agent too. Write `@` before a picture's path
  (`look at @shot.png`), or drag the file onto the terminal. This works with
  any model that takes pictures, not only the agents.
- Planning and the advisor are meant to be read-only. Claude Code, Codex,
  Copilot CLI and Muse Code are held to that by their own switches, and Kimi
  Code CLI, Mistral Vibe, Grok Build and Devin by their own asking, which
  GoshCoder answers no. Antigravity, Kiro and OpenCode cannot be held to it
  from outside, so there it rests on what the agent is told.
- "Ask" means the agent as it ordinarily runs. OpenCode allows everything by
  default, so GoshCoder cannot make it ask; set its permissions in OpenCode.
- The agent pays the way it is signed in. If a variable such as
  `ANTHROPIC_API_KEY` or `META_API_KEY` would make it bill a key instead,
  GoshCoder tells you, and leaves it as it is.
- Each vendor has terms for this. The
  [reference](docs/reference.md#the-vendors-terms) quotes them; note OpenAI's
  (local and open-source use only), Anthropic's (running Claude Code in a
  product has conditions, one of which is for whoever distributes it),
  Kiro's (its subscription covers "ACP compatible IDEs", and GoshCoder is a
  terminal program that speaks that protocol, which is a judgement for you),
  Kimi's (its subscription is "for interactive use only") and Mistral's
  (use through another program may be counted as API usage). xAI's legal
  pages could not be read when this was written.
- Muse Code doing the work with Claude Code advising has been run on a
  real project, on Windows, under the Strict policy in a Ralph loop; 2.1.1
  fixes the two defects that turned up there. The automated suite drives a
  stand-in for each agent, written from its vendor's documentation (the
  screenshot is one of them). ZCode and Cursor's command-line agent were
  looked at and not added; the reference says why.

## Good to know

- The agent's tools act with your permissions inside the folder you started
  it in. Commit or back up work you care about before asking for big changes.
- A repository's own prompts, skills, system prompt and MCP servers
  (`.mcp.json`) only load after you run `/trust` in it, so a project you
  just cloned can't change how the agent behaves or start a program.
- Settings, stored keys and saved sessions live in `~/.goshcoder/agent`.

## Learn more

- [Reference](docs/reference.md): every flag, provider, extension and
  security note.
- [Handbook](docs/handbook/index.html): the illustrated manual (open the file
  in a browser).
- [CONTINUE.md](CONTINUE.md): notes for contributors.

## Credits

GoshCoder stands on [pi](https://github.com/earendil-works/pi) by Mario
Zechner and on the pi extensions it adapts; [NOTICE](NOTICE) credits each one.
It is not affiliated with or endorsed by any of them. Licensed under the
[MIT License](LICENSE).
