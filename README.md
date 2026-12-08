<div align="center">

# GoshCoder

**A coding agent for your terminal.**
Ask it about your code, and it reads, edits and runs things for you.

[![CI](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml/badge.svg)](https://github.com/goshitsarch-eng/GoshCoder/actions/workflows/ci.yml)

![GoshCoder reading a project's README and answering a question about it](docs/screenshots/chat.svg)

</div>

GoshCoder is a fast, single-binary coding agent written in Rust. It is a
reimplementation of [pi](https://github.com/earendil-works/pi), so it speaks
the same session and credential formats, and it runs on Linux, macOS and
Windows.

## What you get

- **Works with the models you already pay for.** Sign in with a Claude Pro/Max,
  ChatGPT Plus/Pro, Grok or Kimi subscription, or use an API key for any of 46
  providers: Anthropic, OpenAI, Google, xAI, DeepSeek, Mistral, Bedrock,
  OpenRouter and more.
- **Real coding tools.** It can read, search, edit and create files and run
  shell commands, confined to your project folder.
- **Conversations that keep.** Every session is saved; pick up where you left
  off with `goshcoder -continue`, or browse with `-resume`.
- **Plan first, if you like.** `/planner` has the agent write a plan you review
  and approve in your browser before it touches any code.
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

| First launch | Commands | Models |
| :---: | :---: | :---: |
| ![The provider picker that opens on first launch](docs/screenshots/first-launch.svg) | ![The command palette that opens when you type a slash](docs/screenshots/commands.svg) | ![The model picker](docs/screenshots/model-picker.svg) |

A few things worth knowing:

| Type or press | To |
| --- | --- |
| `/` | see every command |
| `Ctrl+L` or `/model` | switch model |
| `/login` | add another provider |
| `/resume` | go back to an earlier conversation |
| `/compact` | summarise a long conversation to free up room |
| `Esc` | stop the current reply |
| `/help`, `/hotkeys` | list commands and shortcuts |

For one-off questions in scripts, use `goshcoder run "your question"` (add
`-tools` to let it use tools).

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
