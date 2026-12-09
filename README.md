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

- **Works with the models you already pay for.** Sign in with a Claude Pro/Max,
  ChatGPT Plus/Pro, GitHub Copilot, Grok or Kimi subscription, or use an API
  key for any of 46 providers: Anthropic, OpenAI, Google, xAI, Meta, DeepSeek,
  Mistral, Bedrock, OpenRouter and more.
- **Real coding tools.** It can read, search, edit and create files and run
  shell commands, confined to your project folder.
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
different one, paid for however you already pay for it: a Claude, ChatGPT,
Copilot, Grok or Kimi subscription works without an API key.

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

## Good to know

- The agent's tools act with your permissions inside the folder you started
  it in. Commit or back up work you care about before asking for big changes.
- A repository's own prompts, skills and system prompt only load after you
  run `/trust` in it, so a project you just cloned can't change how the agent
  behaves.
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
