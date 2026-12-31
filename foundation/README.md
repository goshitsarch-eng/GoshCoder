# GoshCoder Foundation

Terminal-only engineering controller for isolated local Git assignments. The current build handles one or two existing text files per mission. It can run sandboxed commands or query compatible loopback model servers. An optional [subscription test](CONFIGURATION.md#subscription-test) exercises Codex and Antigravity on a synthetic assignment. It has no release or production approval.

## Build and try it

From the GoshCoder checkout, run `cd foundation` first. The Rust project and historical release files remain at the repository root.

Use a disposable repository with non-sensitive text. Tested on macOS arm64 with Foundation 1.7.10, Apple developer command line tools, sandbox-exec, curl, make and Python 3.11 or later. The compiler test needs the [native compiler path](CONFIGURATION.md#foundation-check). See [security limits](SECURITY-REVIEW.md) before using your own inputs.

```sh
make test
make reproduce
app="$PWD/goshcoder"
work=$(sh tests/fixture.sh)
cd "$work"
"$app" setup
"$app" step
"$app" plan
"$app" config
```

Review the objective, role programs and verification command in policy/. To authorize that assignment including local integration, run the following commands in the same shell.

```sh
"$app" authorize
"$app" run
"$app" status
"$app" diff
"$app" tui
```

The offline fixture changes solution.txt from 0 to 42. Check the integrated object with `git show main:solution.txt`. The example keeps its temporary workspace for inspection. The original source checkout stays separate.

For a private install, copy the built goshcoder executable into a new directory on PATH. Keep the previous binary and workspace together. There is no in-place journal upgrade procedure.

### Debian ARM64

On a disposable Debian 13 ARM64 host with Foundation 1.7.10, Bash, bubblewrap 0.12, unprivileged user namespaces, clang, GCC, Git, curl, shasum, Python 3 and make, run `make linux-test` as an ordinary user. This tests a private source copy and removes it. To keep a binary, copy the foundation directory into a fresh build directory, replace `target macos` with `target linux` in that copy of foundation.lock and run `make build`. The tested runtime uses Debian ARM64 library paths. Windows and other Linux targets remain unsupported.

## Operate a mission

Run commands in the root of a trusted, disposable bare repository with a direct main branch, no remotes, no checkout of main and a private policy directory. Work in a fresh local clone. Do not remove remotes from an existing project. Use `tests/fixture.sh` as the layout example.

- `step` advances one operation. `run` continues until a stop, authorization boundary or local integration. Authorization includes local fast-forward. To inspect a checkpoint first, use step through checkpoint, then merge.
- `status`, `history`, `events`, `overview`, `plan`, `diff`, `verify`, `review`, `config`, `activity` and `usage` inspect the record. Use `status --json` for automation and `transcript EVENT` for the corresponding input and reply. The verify command displays the last report. Only the controller runs tests. The Tests and Review panels label retained reports that lack current evidence. In JSON, `verificationCurrent` and `approvalCurrent` check the recorded digests against the current proposal, reports and policy. Neither flag grants permission to merge.
- In `tui`, use 1 through 9 to switch panels, j/k or arrows to scroll, g to return to the top, r to refresh and q to quit. Run the controller separately. The dashboard is read-only and refreshes on input, resize and journal changes.
- `usage` shows financial reservations when configured. Use [financial reconciliation](CONFIGURATION.md#financial-reservations) before archival.
- `cancel` requests a stop at a controller boundary. The current child can run until its timeout. If the branch has already moved to the checkpoint, resume to reconcile the journal. A terminal mission refuses cancellation. A divergent target causes `merge` to exit unsuccessfully.
- `archive` moves a terminal mission into archive/ under its ID. Checkpoint refs remain available. A new setup gets a fresh identity.

See [configuration and providers](CONFIGURATION.md), [recovery](VERIFICATION.md), [architecture](ARCHITECTURE.md), [compiler evidence](FOUNDATION-CAPABILITIES.md), [parity](FEATURE-PARITY.md) and [open work](ROADMAP.md).
