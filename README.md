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

## What you get

- **Works with the models you already pay for.** Sign in with a ChatGPT
  Plus/Pro, GitHub Copilot or Kimi subscription, or bring an API key: 44
  providers in all, among them Anthropic, OpenAI, Google, xAI, Meta,
  DeepSeek, Mistral, Bedrock and OpenRouter.
- **Runs the coding agent you already have.** If your plan only works inside
  the vendor's own agent, GoshCoder can run that agent for you and show its
  work here: Claude Code, Codex, GitHub Copilot CLI, Grok Build, Kimi Code
  CLI, Mistral Vibe, OpenCode, Devin, Kiro, Antigravity or Muse Code, as
  installed and signed in on your computer. A Claude, Grok or Muse Code plan
  is used this way, through its own agent.
- **Real coding tools.** It can read, search, edit and create files and run
  shell commands, confined to your project folder.
- **Your MCP servers.** Set one up with `goshcoder mcp add` and its tools go
  to whichever model is working, including a coding agent GoshCoder runs.
- **Conversations that keep.** Every session is saved; pick up where you left
  off with `goshcoder -continue`, or browse with `-resume`.
- **Plan first, if you like.** `/planner` has the agent write a plan you review
  and approve in your browser before it touches any code.
- **A second opinion from any model.** `/advisor` has a second model, on any
  provider and through the login you already have, review the plan before
  work starts, weigh in on risky steps and stuck debugging, and check the
  result before the agent calls it done.
- **Long jobs and side questions.** Ralph loops (`/ralph`) work through a task
  over many iterations; `/btw` asks a quick side question without cluttering
  the conversation.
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

The first time, a list of providers appears. Pick one, sign in or paste an API
key, and start typing.

![The provider picker that opens on first launch](docs/screenshots/first-launch.png)

(The picture is from 1.1.0. Three rows it shows are gone since 1.3.0: the
`anthropic` subscription, `grok-cli` and the `meta` account sign-in.)

Type `/` at any time to see what you can do:

![The command palette, listing commands such as /help, /model and /login](docs/screenshots/commands.png)

A few things worth knowing:

| Type or press | To |
| --- | --- |
| `/` | see every command |
| `Ctrl+L` or `/model` | switch model |
| `/login` | add another provider |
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
different one, paid for however you already pay for it: a ChatGPT, Copilot
or Kimi subscription works without an API key, and a Claude, Grok or Muse
Code plan advises through its own agent.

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
- The sign-in you pick is pinned. If a subscription stops working, the
  consultation fails and says so; it is never quietly sent through an API key
  instead.
- It costs requests and time on both accounts. `scripts/advisor-eval.py`
  measures how much on your own tasks, with the advisor off, on, and with
  independent review.
- The screenshot and the tests use scripted models on a local gateway. The
  feature has not yet been run against real provider accounts; the
  [reference](docs/reference.md#model-advisor) says exactly what was tested
  and how.

## The coding agent you already have

Some plans only work inside the vendor's own coding agent. GoshCoder can run
eleven of them for you and show the work in this interface, if the agent is
installed and signed in: Claude Code, Codex, GitHub Copilot CLI, Grok Build,
Kimi Code CLI, Mistral Vibe, OpenCode, Devin, Kiro, Antigravity and Muse
Code.

```sh
goshcoder providers                # says which agents are installed, and who pays
goshcoder -m claude-code/default   # or codex-cli/…, copilot-cli/…, grok-build/…,
                                   # kimi-cli/…, mistral-vibe/…, opencode-cli/…,
                                   # devin-cli/…, kiro-cli/…, antigravity/…,
                                   # muse-code/…
```

This is how a Claude, Grok (SuperGrok, X Premium+) or Muse Code plan is used.
Until 1.2.0 GoshCoder also signed in to a Claude Pro/Max subscription, to
the Grok CLI's endpoint and to a Meta account itself, as the vendor's own
client; 1.3.0 removed those three logins. A login left over from them is not
used, and is never quietly replaced by an API key: `goshcoder providers`
says what to do. The [reference](docs/reference.md#use) has the details.

The agent does the work, with its own tools, permission rules and sign-in.
GoshCoder sends your messages, shows what it does, and asks you when it wants
permission or has a question. It never sees the agent's login, and it can be
your advisor too, read-only.

With `/advisor` on, the agent doing the work can consult the advisor itself:
it is given a `consult_advisor` tool and told so. GoshCoder also asks the
advisor to review when a turn that changed several files ends. (Codex and
Muse Code are not given the tool yet; their work is reviewed at the end of a
turn.)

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
  its work, and it runs them itself. Not while it plans, not when it is only
  consulted, and not yet for Codex or Muse Code, which use the servers set up
  in themselves.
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
- It is tested against stand-ins written from each vendor's documentation
  (the screenshot is one of them), not yet against any of the real agents.
  ZCode and Cursor's command-line agent were looked at and not added; the
  reference says why.

## Good to know

- The agent's tools act with your permissions inside the folder you started
  it in. Commit or back up work you care about before asking for big changes.
- A repository's own prompts, skills, system prompt and MCP servers
  (`.mcp.json`) only load after you run `/trust` in it, so a project you
  just cloned can't change how the agent behaves or start a program.
- Settings, logins and saved sessions live in `~/.goshcoder/agent`.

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
