# Release notes

## 4.1.0 (2027-01-02)

### Summary

Press Enter in a Git checkout to start a [six-step wizard](docs/guide.md#create-a-workspace-from-a-checkout). It finds installed clients, walks through the task and check, and suggests a private workspace. Review everything before saving with Ctrl+S.

### Changes

- Choose a detected app and confirm its model. The wizard records the executable path and SHA-256 automatically. Tab shows the details. Press **F** to switch to full setup.
- Complete a committed filename with Tab. With one file, choose an exact text check or enter a JSON field and expected value without writing a command.
- Press Enter on Overview to preview the next operation. Press Ctrl+Y to approve or Esc to cancel.
- Run the same [curl installer](INSTALL.md#install-or-upgrade-with-curl) to install or upgrade. It keeps earlier versions and preserves unrelated commands.

### Fixed

The full provider editor now accepts a model ID followed by Enter to find the installed app. It checks the executable again before saving and reports when the file changed.

### Migration

Re-run the installer for the same directory. Finish existing work with its original binary. The [guide](docs/guide.md#full-setup) explains how to reach the numbered editor and advanced policy options.

### Known issues

A detected app may need sign-in or an updated client. Suggested models depend on the account. The request limit counts calls, and providers may charge separately. Windows and macOS remain experimental.

## 4.0.0 (2027-01-02)

### Summary

GoshCoder 4 brings the Foundation terminal application to the main release line. A Lead plans and reviews the work, a separate Coder proposes changes, and GoshCoder verifies them in a private Git workspace before you export a new branch.

### Changes

- **Leave the terminal** with `/quit`, `/exit` or **q**. An active operation must finish or stop before its dashboard can close. Saved mission state stays intact.
- **Find installed clients** with `goshcoder clients`. Discovery includes common user installation directories even when a desktop terminal has a limited PATH. The wizard highlights matches. Press **i** in the provider list, enter a model after selecting a client and press **Ctrl+F** to fill the executable path and SHA-256.
- **Check a client before setup** with [pin, probe and test](PROVIDERS.md#pin-and-test-a-client). Discovery runs no executables. A live model test requires `--live`, sends a short arithmetic prompt and can consume quota.
- **Use OpenCode 2** with a local server or an explicit OpenRouter model such as `openrouter/amazon/ergo-1.0`. Use the same pinning workflow for Muse Code, Grok Build and Mistral Vibe on Linux.

### Fixed

The Linux launcher now resolves the versioned Muse Code executable and supports Vibe installations with a separate uv-managed Python runtime. If a probe fails because a required flag is missing, GoshCoder names that flag.

### Migration

Install [version 4](INSTALL.md#install-goshcoder-410) alongside previous versions. Keep any unfinished work with the binary that created it. Start new missions from committed Git revisions.

### Known issues

Windows and macOS remain experimental. Linux clients need the flags and profile layouts described in the [provider guide](PROVIDERS.md). An executable can appear in the inventory even when it needs an update or sign-in.

## 0.1.1-dev

The CLI and Context7 client now report the same development version from a shared constant.

## 0.1.0-dev

This private preview supports a two-model engineering team, an optional separate reviewer and arbitrator, Git snapshot missions, multi-file proposals, baseline checks, ordered checkpoints and export to a new local branch. The terminal includes a multiline objective editor, exchange history, pause and resume controls. Direct HTTPS routes and the Codex and Claude Code adapters are experimental.

The project wizard imports committed HEAD. Operators can select line ranges, allow bounded Coder searches, add checks, amend objectives, inspect prior exchanges and restore finished missions. Local Chat Completions can stream validated events. A configured local replica can serve retries. Both options are off by default.

The terminal can amend a mission and request a new plan. A moved source branch can be reconciled in a separate workspace with new spending limits and approval. An optional local Context7 query adds documentation before setup. macOS has an experimental read-only check profile.

Use `tasks` to see provisional work and `events --follow` for live JSON output. The dashboard now recalls saved objectives and amendments and searches archived missions. Status explains spending holds before a dispatch. Direct Azure OpenAI Responses routing requires an explicit resource, deployment and model. Child processes no longer inherit extra launcher descriptors.

Advanced team settings include optional review and dispute routes. You can require an objection before editing, limit a change to a single matching fragment, inspect decisions and compare individual acceptance checks. Independent projects can run concurrently and feed a separately reviewed integration draft.

Direct Google Vertex AI and Amazon Bedrock routes require explicit regional pins. HTTP roles can have separate request, output and deadline limits. After export, you can inspect a detached worktree or explicitly fast-forward an idle target branch.

Project mode is currently verified on Debian 13 x86-64. Read the [limits](docs/reference.md#limits) and [security boundaries](SECURITY-REVIEW.md) before use. Development builds have no guaranteed journal upgrade path.

The wizard can configure direct HTTPS providers and pinned installed clients, reserve spending limits and select read-only committed references. The Linux adapters include Gemini CLI and GitHub Copilot CLI. Inspect the effective routing with `team --json`.

Built-in project model routes now require structured decisions during disputes. The controller can clarify vague rejections, retry interrupted checks on the recorded tree and use the Lead for temporary Arbitrator outages when explicitly authorized. A repeated run also checks that a historical merge still has its approved evidence.

A Windows x64 ZIP supports local Git missions with HTTP roles. Content checks can compare exact text and JSON fields directly from Git. Shell checks on Windows require WSL 2. See [the Windows instructions](INSTALL.md#windows-x86-64) for qualification limits.
