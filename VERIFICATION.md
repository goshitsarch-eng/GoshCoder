# Test GoshCoder

Use a native Debian 13 ARM64 or x86-64 host with [the pinned SDK and prerequisites](INSTALL.md). The default checks need no provider account. The protocol fixtures bind only loopback addresses. The project suite uses Python as an example target language. Run as an ordinary user.

| Command | Coverage |
| --- | --- |
| `make check` | SDK pin, type checking, formatting and lint |
| `make test` | Build, units, negative compiler probes, OS bindings, Git integration, project recovery, terminal, finance, provider protocols and client boundary |
| `make reproduce` | Compile two separate source trees with the native cache disabled and compare executables |
| `make local-acceptance` | Test suite, archive verification, catalog, 100 simulated missions, one 100-assignment project, interrupted 24-assignment run, isolated packager exercise and reproducibility |
| `python3 tests/autonomy.py` | Two scripted local HTTP identities, 24 dependent assignments, interrupted request, invalid code, real Python checks, rejected review, Coder objection, Lead resolution, accounting and export |
| `make linux-test` | Stage a private Linux build, run tests, verify package and compare builds |
| `python3 tests/terminal_metrics.py --frames 6000 --max-rss-growth-kib 2048` | Sustained navigation and a Linux dashboard RSS growth check |
| `python3 tests/measure.py` | CLI launch, history replay, transcript and diff timings |
| `python3 tests/terminal_metrics.py` | Terminal startup, idle CPU, memory and input latency |
| `python3 tests/soak.py --seconds 120` | Repeated recovery, resize, archival and shutdown in a persistent terminal |
| `make dev-package` | Rebuild, exercise the installed program and produce a private unsigned archive |
| `make deb-package` | Build and test a private native Debian 13 package using rootless extraction |
| `make windows-package` | Build a static Windows x64 executable and a portable ZIP with MinGW-w64 |
| `python tests/windows.py --app PATH` | Exercise a Windows package, the writer lock, content checks, evidence, correction and export |

For native CMake workers, run `cmake -S . -B build/worker`, `cmake --build build/worker` and `ctest --test-dir build/worker --output-on-failure`. The worker adapter uses the same Makefile. Start from a clean build directory. The Linux and Apple worker refreshes its private staged inputs before each build so deleted sources cannot survive a rebuild.

## Interpret the results

Run `python3 tests/terminal.py` for real terminal checks, including guided setup on a small screen, changed executables, JSON and exact text checks, confirmation of the next action, `/quit`, `/exit` and terminal restoration. Run `python3 tests/clients.py` for passive discovery, pinning and opt-in checks. The installed-client fixtures in `tests/installed_box.py` and `tests/headless.py` use scripted replies. See [live client checks](PROVIDERS.md#pin-and-test-a-client) before testing a vendor account.

For a release, run `sh tests/release_install.sh /absolute/path/to/assets` on Debian 13 after collecting the archives and `SHA256SUMS`. This checks the installer pins and exercises a private installation with a simulated download, including corrupt downloads, upgrade from a previous version, repeated installs, unrelated commands and a link changed during the download.

A passing fixture establishes controller behavior against that fixture. The 100-mission run uses synthetic provider replies and reservations. The endurance test uses shell programs for the two roles. The self-test uses simulated models on a disposable copy of the actual packager. Neither measures vendor quality or prices.

For a real two-model exercise, use the [project guide](CONFIGURATION.md) with two local inference endpoints. A successful run must show a verified tree, a current review, a merged local commit and the intended behavior when checked independently. Inspect the proposed tests as well as their exit code. The optional subscription fixture in `tests/live` is account-specific and can consume quota. It is excluded from ordinary checks.

The 24-assignment test kills the controller during a real loopback call. It then requires 28 Coder and four Lead dispatches, the original request in every prompt, 23 provisional refs and a successful export over a dirty source checkout. It compares the separate live observer’s output with the complete journal. Charges in this test are scripted reservations. Use `python3 tests/monitor.py` for cursor recovery, task changes and spending holds, `python3 tests/descriptors.py` for child descriptor hygiene and `python3 tests/azure.py` for network-isolated Azure contract checks.

For focused runs after building, use `python3 tests/decisions.py` for amendments, independent check snapshots and evidence tampering. Use `tests/discovery.py` and `tests/library.py` for read permissions, `tests/standby.py` and `tests/stream.py` for loopback failures, and `tests/sessions.py` for archive integrity. Invoke each with Python 3. The terminal soak restores and rearchives every finished mission.

Run `python3 tests/cadence.py` for review intervals and final approval, `python3 tests/limits.py` for correction budgets and `python3 tests/profiles.py` for presets. Use `python3 tests/repair.py` for scoped recovery, `python3 tests/diagnostics.py` for baseline comparisons and `python3 tests/export_atomic.py` for competing Git updates.

Use `python3 tests/transfer.py` for moved source branches and independent approval, `python3 tests/context7.py` for local MCP exchanges and `python3 tests/claude.py` for installed client combinations with simulated replies. The macOS tests in `tests/apple.py` include a portable profile check and a native integration case skipped on other hosts.

## Resolving conflicting instructions before edits

Use this mode when the operator knows the objective conflicts with a repository rule. Before setup, create an empty `policy/resolve-first` file or choose the corresponding advanced team option. Include the conflicting instructions in the context and use a check that distinguishes the two behaviors. Allow at least five requests for planning, objection, decision, implementation and review. Configure enough revision and arbitration capacity. A known conflict is incompatible with automatic patch replay or an on-demand library. Attach the necessary references directly.

The first implementation turn must return one `OBJECT` line. An early edit is discarded and a second malformed response blocks the mission. The Lead or configured Arbitrator sees the objective, task list, baseline and actual objection without the planner's free-form reasoning. The five [decision fields](CONFIGURATION.md#review-a-decision) are mandatory. An `investigate` outcome requests further evidence. Resubmitting the same objection against unchanged work stops the loop. An unavailable decision consumes a reservation and has bounded retries. The implementation prompt includes the recorded decision across subsequent repairs. The fresh reviewer evaluates actual source, diff and checks.

The Coder receives the baseline check output with the first ruling. If a
check rejects an edit, the next attempt receives the failed edit, the check
output and the ruling's acceptance criteria. For a literal splice, the
controller omits the suggested expression from those retry instructions.
Full-file assignments keep the full decision, which may cover several
requirements. The journal retains the full ruling in both modes.
After a task passes, the next assignment starts from its verified files.
A later decision can give new advice. Each edit still needs verification
and a fresh review.

Use `history`, `transcript EVENT` and `report --jsonl` to inspect the sequence. The controller validates the envelope, scope and evidence. Only verification and review can assess a model's technical judgment. Keep acceptance checks outside the writable scope whenever possible.

For the additional Windows shell test and Linux compatibility test see [Windows x86-64](INSTALL.md#windows-x86-64). The Windows CMake path requires the pinned SDK, Python 3.10 or newer, MinGW-w64 and Git. It builds the archive under the worker build directory, checks its SHA-256 sidecar and exact inventory against the checkout, then runs the local Windows mission from a newly extracted copy. The executable must match the build. On Linux with Wine configured as in INSTALL.md, `make windows-test WINDOWS_TEST_ARGS="--wine /path/to/wine64 --drive /path/to/drive_c"` runs the same package check. Use `tests/windows.py --wsl` separately on a host provisioned with Debian on WSL 2.

The ordinary Linux suite includes the content verification cases, temporary arbitration outage, interruption recovery and scripted installed-client fixtures. To qualify real Gemini and Copilot versions against offline responses use `python3 tests/vendor_contract.py --help`. Inspect the scope and exact versions in [the provider manual](PROVIDERS.md) first. This separate test does not measure model quality or subscription access.
