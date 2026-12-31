# GoshCoder Foundation

GoshCoder Foundation is a native, terminal-first engineering orchestrator written in Foundation. The Engineering Lead proposes a plan, the Coder changes one or two existing files, and the Advisor reviews the result. The controller owns verification, spending limits and local Git operations.

**Development build** · [Try it offline](#build-and-try-it) · [Terminal tour](#follow-a-mission) · [Verification results](VERIFICATION.md) · [Released Rust application](../README.md#installation)

![Foundation plan panel showing the assignment, exclusions, base commit, verification rule, six-request budget and completion criteria](../docs/screenshots/foundation-plan.png)

Use a disposable bare repository and non-sensitive inputs. The controller can fast-forward local `main` after authorization. It has no remote publication command. Read the [security limits](SECURITY-REVIEW.md) before connecting a model server.

## Build and try it

The offline example uses scripted roles and needs no model account. It creates a temporary repository, changes `solution.txt` from `0` to `42` and leaves the result available for inspection.

### macOS ARM64

Start at the repository root. The tested setup uses Foundation 1.7.10, Apple developer command line tools, sandbox-exec, curl, make and Python 3.11 or later. The compiler test needs the [native compiler path](CONFIGURATION.md#foundation-check).

```sh
cd foundation
make build
app="$PWD/goshcoder"
work=$(sh tests/fixture.sh)
cd "$work"
"$app" setup
"$app" step
"$app" plan
"$app" config
```

Inspect the plan and the files in `policy/`. If the scope and commands look right, authorize the assignment and local integration in the same shell.

```sh
"$app" authorize
"$app" run
"$app" status --json
"$app" diff
git show main:solution.txt
"$app" tui
```

Expect `"phase":"merged"` and a final file containing `42`. Press `q` to exit the dashboard. Run `make test` and `make reproduce` from the checkout’s `foundation/` directory to check the suite and compare two clean builds.

For a private install, copy the built goshcoder executable into a new directory on PATH. Keep the previous binary and workspace together. There is no in-place journal upgrade procedure.

### Debian ARM64

On a disposable Debian 13 ARM64 host with Foundation 1.7.10, Bash, bubblewrap 0.12, unprivileged user namespaces, clang, GCC, Git, curl, shasum, Python 3 and make, run `make linux-test` as an ordinary user. This tests a private source copy and removes it. To keep a binary, copy the foundation directory into a fresh build directory, replace `target macos` with `target linux` in that copy of foundation.lock and run `make build`. The tested runtime uses Debian ARM64 library paths. Windows and other Linux targets remain unsupported.

## Private builds

On either tested ARM64 platform run `make dev-package` from the matching build tree. On Debian use the Linux copy described above. The command compares two locally generated archives, extracts a copy, checks its files and mode, runs installation and resume tests and repeats the terminal suite from the extracted binary. The private archive and SHA-256 file are in `build/packages/`. Follow [installation and rollback](INSTALL.md). No signing or publication is performed.

### Native worker check

For a clean native worker with CMake 3.22+, Ninja and Foundation 1.7.10 on PATH, run from `foundation/` in a fresh checkout.

```sh
cmake -S . -B build/worker -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build build/worker --target foundation_cli
ctest --test-dir build/worker --no-tests=error --output-on-failure
build/worker/goshcoder --version
```

This optional adapter stages a private copy with the host lock target. CTest exercises the Makefile suite, extracted package and byte comparison against the worker executable. Use a fresh build directory for every revision. GoshCI enrollment is separate.

## Team setup

To try the menus with scripted roles, start in the repository root after building. Use a fresh fixture so the wizard can edit its policy.

```sh
cd foundation
app="$PWD/goshcoder"
work=$(sh tests/fixture.sh)
cd "$work"
"$app" tui
```

Press `w` or `F3` for team setup, or launch `goshcoder wizard` directly. Move with Tab and Shift+Tab, or jump to a step with 1 through 9. The minimum terminal is 42 columns by 12 rows. Scroll instructions with j/k. In step 4 use the arrows to select the file or objective.

![Nine-step team setup with the Coder selected](../docs/screenshots/foundation-wizard.png)

1. Leave the three sandbox commands in place for the offline example. To use a trusted local server, press Enter on a role, select a protocol with the arrow keys and enter a model and port such as `worker 11434`. Fields accept up to 512 printable ASCII characters. If input would lose characters, Ctrl+U clears the field for another try. The picker lists loopback protocols. It does not sign in to vendors.
2. Check the target file and objective on step 4 and the request limit on step 5. Git stays local and automatic fallback stays off. Keep the existing verifier on step 7 or supply expected text for a literal comparison that ignores final newlines.
3. On step 9, scroll with j/k. Press Enter and then Ctrl+S to save and exit. Esc discards a draft from the step list. The wizard keeps the previous policy in a sibling `gosh-draft-*.previous` directory. Active missions and advanced policies open read-only.

![Local provider picker with nine protocol options](../docs/screenshots/foundation-picker.png)

Saving a policy grants no mission permission. Reopen `"$app" tui` and type `/` to search commands. Use arrows and Enter to choose one. The menu's `/setup` opens the wizard. The CLI's `goshcoder setup` initializes a mission, just like `/start`.

![Command menu with inspection views and mission controls](../docs/screenshots/foundation-menu.png)

For the offline example, choose `/start`, then `/step`. Inspect `/plan` before choosing `/authorize`, which includes local integration. Choose `/run` to continue. Confirm each action separately with Ctrl+Y or dismiss it with Esc. You can inspect views while work runs. Use `/cancel` to request a stop at the next controller boundary.

## Follow a mission

These screenshots show a separate offline exercise captured from [build bb241b0](https://github.com/goshitsarch-eng/GoshCoder/tree/bb241b0/foundation) on macOS ARM64. The scripted Coder had to return the sum of 17 and 25 in `example.fn`. The engine ran the real Foundation compiler.

**1. Check the plan.** The Home panel shows the target, base commit and remaining authorization step. Press `2` for the Plan panel shown above. This mission allowed six requests, including retries.

![Home panel showing the planned mission, local main target and pending authorization](../docs/screenshots/foundation-overview.png)

**2. Inspect the correction.** The compiler rejected a string where the function required an integer. The Coder supplied a typed sum function on the second attempt. Press `3` to inspect the diff. At this checkpoint the controller has recorded approval and local integration is still pending.

![Diff panel at checkpoint showing the new sum function and a call with arguments 17 and 25](../docs/screenshots/foundation-diff.png)

**3. Trace the decision.** Press `6` for the event log. Event 8 records the failed check. Event 12 records successful verification of the revision. Approval follows at event 14 and local integration at event 18.

![Event log showing verification failure, revision, a passing check, Advisor approval, checkpoint and local merge](../docs/screenshots/foundation-events.png)

## Operate a mission

Run commands in the root of a trusted, disposable bare repository with a direct main branch, no remotes, no checkout of main and a private policy directory. Work in a fresh local clone. Do not remove remotes from an existing project. Use `tests/fixture.sh` as the layout example.

- `step` advances one operation. `run` continues until a stop, authorization boundary or local integration. Authorization includes local fast-forward. To inspect a checkpoint first, use step through checkpoint, then merge.
- `status`, `history`, `events`, `overview`, `plan`, `diff`, `verify`, `review`, `config`, `activity` and `usage` inspect the record. Use `status --json` for automation and `transcript EVENT` for the corresponding input and reply. The verify command displays the last report. Only the controller runs tests. The Tests and Review panels label retained reports that lack current evidence. In JSON, `verificationCurrent` and `approvalCurrent` check the recorded digests against the current proposal, reports and policy. Neither flag grants permission to merge.
- In `tui`, use 1 through 9 to switch panels, j/k or arrows to scroll, g to return to the top, r to refresh and q to quit. Press `?` for scrollable help and Esc to return. Press `b` to toggle the team sidebar at 103 columns by 19 rows or larger. The dashboard refreshes on input, resize and journal changes.
- `usage` shows financial reservations when configured. Use [financial reconciliation](CONFIGURATION.md#financial-reservations) before archival.
- `cancel` requests a stop at a controller boundary. The current child can run until its timeout. If the branch has already moved to the checkpoint, resume to reconcile the journal. A terminal mission refuses cancellation. A divergent target causes `merge` to exit unsuccessfully.
- `archive` moves a terminal mission into archive/ under its ID. Checkpoint refs remain available. A new setup gets a fresh identity.

## Connect models and set limits

The [provider guide](CONFIGURATION.md#local-model-adapters) covers nine loopback formats and explicit model pins. The [subscription test](CONFIGURATION.md#subscription-test) uses Codex and Antigravity on a fixed synthetic task and consumes account quota. [Financial reservations](CONFIGURATION.md#financial-reservations) limit what the controller can reserve. A server must enforce its own billing limits.

See [configuration and providers](CONFIGURATION.md), [recovery](VERIFICATION.md), [architecture](ARCHITECTURE.md), [compiler evidence](FOUNDATION-CAPABILITIES.md), [parity](FEATURE-PARITY.md) and [open work](ROADMAP.md).
