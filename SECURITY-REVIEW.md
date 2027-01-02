# Security boundaries

## Scope

Use a trusted, owner-controlled source repository and a private workspace. The controller is a local tool. Anyone who can change its executable, policy or journal can affect the outcome. Keep the working directory private, preferably under a parent created with `mktemp -d`. Hashes detect accidental changes. They cannot authenticate records against an attacker with write access.

## What leaves the workspace

The Lead receives the objective, selected source, eligible project instructions, verification command and baseline excerpt during planning. Implementation and review can transmit source, model output, diagnostics and diffs to the chosen endpoints. A test can print committed content outside the model's writable scope. Check the whole repository before using external providers. Treat all selected services and clients as recipients of that data.

Keep credentials outside policy and outside source files. See the [provider setup](PROVIDERS.md). Private archives include inputs, responses, diffs and diagnostics. Error messages from tools can contain secrets. There is no universal redaction, encryption or retention service. Never post the entire mission directory as a bug report.

## Execution and authorization

The operator controls verification and role routes. Instructions in the project and model replies are untrusted. The controller validates changed paths, current evidence, role separation, reservations and local ref identity. It never runs a model-supplied shell command as verification policy.

At startup the native shim fills closed standard descriptors from the null device and marks extra inherited descriptors close-on-exec. Linux uses close_range where supported and falls back to the process descriptor directory. The Darwin fallback uses /dev/fd and needs native testing. Explicit installed-client probes also detach input so that a launcher cannot consume the operator’s remaining standard input.

## Platform limitations

On Windows, use HTTP roles. Shell checks require a configured Debian instance on WSL 2. The controller can find Windows launchers but cannot dispatch them.

On Debian, project checks run as the invoking user inside bubblewrap with separate namespaces, a clean environment, a disposable writable checkout, private temporary storage and a read-only host `/usr`. They can execute programs available there. The host home, source Git directory, controller policy and host network are absent. Do not put private data under the mounted runtime. Checks can consume CPU, storage and memory. This is not a hardened multi-tenant service. Use additional OS resource controls for untrusted workloads.

Simple role scripts and native adapters have a narrower sandbox. Their approved input is a file named by the first argument. macOS uses sandbox-exec for these simple roles and has a separate [opt-in read-only project profile](INSTALL.md#experimental-macos-project-checks) without native qualification. Direct HTTPS, loopback and installed subscription clients have different trust boundaries. Codex and Claude Code restrictions depend on the installed implementations. Trust both the pinned executable and its configuration. An alias or a dishonest endpoint can misstate physical model identity or usage.

[Gemini CLI and GitHub Copilot CLI](PROVIDERS.md#gemini-cli-and-github-copilot-cli-on-linux) run on Linux in a private filesystem namespace with an empty working directory. Dispatch shares the host network. A selected account directory is readable to the client with temporary overlay writes. Use a dedicated profile and audit hooks, MCP settings and extensions. An approved binary may delegate to other software or transmit data before the controller can inspect its reply. Trust the entire installation, including the Node runtime and Gemini bundle. The launcher hash alone cannot attest to these dependencies.

## Functional limitations

`clients` checks executable paths without launching the programs. Pinning records the binary digest. A probe then runs the selected client to inspect version and help. The optional `clients test` command can consume quota outside the mission budget. Keep profiles separate and inspect the [client requirements](PROVIDERS.md#use-an-installed-client) before testing.

## Verification gaps

A successful reply to a small test cannot establish model quality, billing accuracy or the behavior of every tool a vendor might expose. Native macOS and Windows terminal behavior still require separate platform testing. See [verification coverage](VERIFICATION.md).

## Interruptions

Cancellation is cooperative. A process may continue until its deadline. Shutdown cannot undo a completed Git update or a remote request. A killed process can leave a temporary directory or an unpublished record. Preserve the entire repository and follow the [recovery guide](docs/guide.md). Do not alter events to obtain an approval.

Read-only references and optional library lookups expose selected source to providers. Treat file contents, project instructions and model messages as untrusted data. A line selection limits direct prompt content. It cannot redact output from checks that read the whole project. New requirements and approval never extend the configured file list or grant a model the right to select a shell command.

Local streaming validates the response as it arrives. The controller only acts on a complete reply. A configured replica receives the same prompt and needs the same trust as the primary. A failed or interrupted request may still incur charges.

The optional Context7 client sends an explicit question and library ID to a local server before setup. The server can transmit these externally and use its own account. Inspect the returned text before sharing it with the team. It receives no controller permissions.

## Combining and integrating work

Use `parallel` only with trusted, operator-created private workspaces. Each subprocess starts the same executable with its own workspace and the caller's environment. The usual child and provider restrictions apply inside each controller. Check the sum of the individual financial allowances before launch. Authorization and acceptance remain separate in each workspace. Combining child proposals gives the integration workspace no additional file access.

`export` creates a review branch. Only an explicit `integrate BRANCH` can advance the original named branch after export. Keep the repository idle until it returns. Git transactions protect the selected refs and existing checkout heads. Git cannot atomically exclude concurrent worktree administration. If the base has moved, use `reconcile` and review the new result.
