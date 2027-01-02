# GoshCoder

GoshCoder runs a coding mission from your terminal. An Engineering Lead makes a plan, a Coder proposes changes and the controller runs your checks. The Lead reviews the verified diff by default. You can configure a separate reviewer.

**Development build for Debian 13 x86-64.** An experimental [Windows x86-64 package](INSTALL.md#windows-x86-64) is also available. Use a trusted, non-sensitive project. GoshCoder creates a private snapshot of a committed revision. Local integration updates that snapshot. Export creates a new branch in the source repository and leaves your checkout alone. After export, an explicit `integrate BRANCH` can fast-forward the selected local branch when no worktree has it checked out. There is no remote publication.

![A live two-model mission reviewing a verified calculation fix](docs/screenshots/live-overview.png)

## Install

Install the [Foundation rewrite, 0.1.1-dev](https://github.com/goshitsarch-eng/GoshCoder/releases/tag/v0.1.1-dev), without a compiler. The installers check the package SHA-256 before extracting it and run the installed CLI to verify its version.

**Debian 13 or macOS, x86-64 or ARM64**

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
goshcoder version
```

**Windows x64 PowerShell**

```powershell
irm https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.ps1 | iex
goshcoder version
```

Read the [installation notes](INSTALL.md) for prerequisites, experimental platform limits and [building from source](INSTALL.md#build-from-source). The offline example below uses a source checkout built with `make build`.

## Try a mission offline

This example uses deterministic role programs. It runs the real verifier, review and Git integration with no account or inference server. Run it from the project root.

```sh
app="$PWD/goshcoder"
work=$(sh tests/fixture.sh)
cd "$work"
"$app" setup
"$app" step
"$app" plan
```

Inspect the plan. If you approve the scope and local change, continue in the same shell.

```sh
"$app" authorize
"$app" run
"$app" status --json
git show main:solution.txt
```

Expect a merged mission and the value `42`. Run `"$app" tui` to browse the evidence. Press `?` for help and `q` to quit.

## Work on your own project

On Linux, run `goshcoder wizard` in the checkout to [create a project workspace](docs/guide.md#create-a-workspace-from-a-checkout) from committed HEAD. Choose a Lead, a different Coder and a verification command. The [provider picker](docs/guide.md#choose-a-connection) supports local servers, direct HTTPS services and pinned installed clients. Review model IDs and limits before saving.

Follow the [first project mission](CONFIGURATION.md) to choose two models, pin files, check a baseline, authorize implementation and export a reviewed branch. **Planning already runs your check and sends project context to the Lead.** Inspect the policy before the first step.

From a second terminal in the private workspace, run `goshcoder tasks` for assignment progress or [follow events](docs/reference.md#monitor-an-unattended-run) with `goshcoder events --follow`. Stopping the observer leaves the controller running.

- [Discuss a plan with the Lead before authorization](docs/guide.md#discuss-the-plan-before-authorization)
- [Search committed code and attach project guidance](docs/discovery.md)
- [Choose providers and control spending](PROVIDERS.md)
- [Use the terminal, inspect evidence and recover work](docs/guide.md)
- [Look up commands, exit codes and limits](docs/reference.md)
- [Understand the controller](ARCHITECTURE.md) and [security boundaries](SECURITY-REVIEW.md)
- [Run tests](VERIFICATION.md), [contribute](CONTRIBUTING.md) and read the [release notes](CHANGELOG.md)

## License

GoshCoder uses the [MIT license](LICENSE). See [attribution notices](NOTICE) and the [Foundation license](FOUNDATION-LICENSE).
