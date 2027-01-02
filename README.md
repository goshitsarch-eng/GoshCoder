# GoshCoder

**GoshCoder is a terminal coding agent written in [Foundation](https://github.com/mirkobrombin/foundation-lang).** Give it a Git project, a task, the files it may change and a check that proves the fix works. The Engineering Lead plans the work, a different Coder proposes changes, and GoshCoder runs your check before the Lead reviews the diff.

You approve the plan before implementation. GoshCoder works from a private copy of a committed revision. You can export the reviewed result to a new local branch without switching your checkout or pushing to a remote.

[Install](#install) · [Use your own project](#use-your-own-project) · [Try it without a model](#try-it-without-a-model) · [Command reference](docs/reference.md)

![GoshCoder reviewing a Python area calculation after the tests passed](docs/screenshots/live-overview.png)

## Install

[Download GoshCoder 0.1.1-dev](https://github.com/goshitsarch-eng/GoshCoder/releases/tag/v0.1.1-dev) or run the installer for your platform. This is a development preview. Start with a trusted, non-sensitive repository. The installers verify the package SHA-256 before extraction and check the installed version. You can run the CLI without a compiler or the Foundation SDK.

### Debian 13 and macOS

On Debian 13, install the prerequisites with `sudo apt install git curl ca-certificates bubblewrap`. Run the installer as your usual user. It selects x86-64 or ARM64 automatically.

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
goshcoder version
goshcoder doctor
```

Expect `GoshCoder 0.1.1-dev`. If a new terminal cannot find the command, add the `export PATH` line to your shell profile. The [installation guide](INSTALL.md#install-the-foundation-preview) covers custom directories and manual installation.

- **Debian 13** is the primary platform. Shell checks require user namespaces and the project's tools under `/usr`. The x86-64 build has been tested natively. ARM64 has had emulated smoke tests.
- **macOS** is experimental on Apple Silicon and Intel. The packages are unnotarized and have not been tested on native Macs. Project checks require `sandbox-exec` and [explicit opt-in before setup](INSTALL.md#experimental-macos-project-checks). Checks are read-only.

### Windows 11 x64

Install Git for Windows at `C:\Program Files\Git`, then run in x64 PowerShell.

```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.ps1 | iex
goshcoder version
goshcoder doctor
```

The installer adds the CLI to your user PATH. Windows is experimental and has been tested under Wine. Use HTTP model connections. Exact content checks work without WSL. Bash checks require Debian on WSL 2. See the [PowerShell mission example](INSTALL.md#windows-x86-64).

## Use your own project

### 1. Choose the task and team

Start in a Git checkout with at least one commit. The wizard reads committed `HEAD`. Staged changes, unstaged edits and untracked files stay in your checkout.

```sh
goshcoder wizard
```

Press **Enter** to edit or apply a field and **Tab** to advance. For a first mission, leave the optional Reviewer and Arbitrator with the Lead. Here is an example for a project with a committed `settings.json` containing a numeric `retries` field.

| Wizard field | What to enter |
| --- | --- |
| Engineering Lead and Coder | Choose two different models. For a local OpenAI-compatible Chat server, enter a real model ID and port for each role, such as `planner 11434` and `builder 11434`. |
| Mission | Allow writes to `settings.json` only. Press **Down** and enter `Set retries to 3 and preserve every other setting.` |
| Budget | Choose a request limit that includes retries. For direct HTTPS, use **Ctrl+B** to set spending reservations. |
| Git permissions | Enter a new absolute workspace path outside all worktrees, such as `/home/alex/retries.git` or `C:\Work\retries.git`. The parent must exist. |
| Verification | On Linux or Windows, enter `@json-field settings.json retries 3`. This checks the field value. Inspect the diff for other edits. |
| Review and save | Check the models, paths, limits and verification rule. Press **Enter**, then **Ctrl+S**. |

You can also use [direct HTTPS providers](PROVIDERS.md#opt-in-to-direct-https) or [supported installed clients on Linux](PROVIDERS.md#use-an-installed-client). Keep credentials out of the wizard. See [connection settings](docs/guide.md#choose-a-connection) for each provider's required fields. For a scripted workflow, follow the [two-model CLI example](CONFIGURATION.md).

### 2. Review the plan

Change into the **private workspace** printed by the wizard. Run the remaining mission commands there. Saving the wizard makes no model requests. For HTTPS, run `goshcoder team --json` to find the required credential file variables and [configure them](PROVIDERS.md#opt-in-to-direct-https) before setup.

```sh
goshcoder team
goshcoder doctor
goshcoder setup
```

**Before the first step**, inspect the files in `policy/`. Planning runs the baseline check and sends project context and check output to the Lead. This can incur charges.

```sh
goshcoder step
goshcoder plan
```

Check the proposed tasks, writable paths, baseline result and limits. A failing baseline can be expected when fixing a bug. The final change must pass.

### 3. Authorize, run and inspect

If you approve the plan, authorize implementation, retries, review and integration into the private workspace.

```sh
goshcoder authorize
goshcoder run
goshcoder status
goshcoder diff
goshcoder verify
goshcoder review
```

While a run is active, open a second terminal in the same workspace and run `goshcoder tui`. Press **?** for help and **q** to leave the dashboard. Use `goshcoder tasks` for assignment progress or `goshcoder events --follow` for a live log. After an interruption, inspect `goshcoder status --json` and follow its `nextAction` guidance.

### 4. Export the result

When the status is `merged` and you are satisfied with the diff, run this in the private workspace.

```sh
goshcoder export
```

The command prints a branch reference such as `refs/heads/goshcoder/<mission-id>`. Back in the original checkout, run `git branch --list 'goshcoder/*'` and review the branch with your usual Git tools. [Export and worktree instructions](CONFIGURATION.md#export-the-result) explain how to open a separate review checkout.

## Try it without a model

On Debian 13, run this example with the installed CLI. It creates a temporary Git repository and uses two short shell commands to play the Lead and Coder. The check, approval process and branch export run locally. No account, model server or GoshCoder source checkout is needed.

```sh
demo=$(mktemp -d)
git init -q -b main "$demo/project"
echo 0 > "$demo/project/answer.txt"
git -C "$demo/project" add answer.txt
git -C "$demo/project" -c user.name=Demo -c user.email=demo@example.invalid commit -qm "Start at zero"

cd "$demo/project"
goshcoder mission "$demo/work" HEAD 'Set answer.txt to 42' 'grep -qx 42 answer.txt' \
  'if grep -q "Actual Git diff" "$1"; then echo APPROVE; else echo "TASK Set answer.txt to 42"; fi' \
  'echo "{\"answer.txt\":\"42\"}"' answer.txt
cd "$demo/work"
goshcoder setup
goshcoder step
goshcoder plan
```

Expect `Baseline exit 1` because the file contains `0`. The demo Lead automatically approves the verified diff. After reviewing the plan, continue in the same shell.

```sh
goshcoder authorize
goshcoder run
goshcoder status
branch=$(goshcoder export)
git -C "$demo/project" diff main "$branch" -- answer.txt
```

Look for `merged` and a diff changing `0` to `42`. The original `main` branch still contains `0`.

## Documentation

- [Build from source with Foundation SDK 1.7.11](INSTALL.md#build-from-source) and [run the tests](VERIFICATION.md)
- [Select reference files and project instructions](docs/discovery.md)
- [Choose providers, pin models and control spending](PROVIDERS.md)
- [Discuss a plan, monitor work and recover a mission](docs/guide.md)
- [Look up commands, limits and exit codes](docs/reference.md)
- [Understand the architecture](ARCHITECTURE.md) and [security boundaries](SECURITY-REVIEW.md)
- [Contribute](CONTRIBUTING.md) or [read the release notes](CHANGELOG.md)

## License

GoshCoder uses the [MIT license](LICENSE). See the [attribution notices](NOTICE) and [Foundation license](FOUNDATION-LICENSE).
