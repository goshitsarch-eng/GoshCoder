# Test GoshCoder

Use a native Debian 13 x86-64 host with [the pinned SDK and prerequisites](INSTALL.md). The default checks need no provider account. The protocol fixtures bind only loopback addresses. The project suite uses Python as an example target language. Run as an ordinary user.

| Command | Coverage |
| --- | --- |
| `make check` | SDK pin, type checking, formatting and lint |
| `make test` | Build, units, negative compiler probes, OS bindings, Git integration, project recovery, terminal, finance, provider protocols and client boundary |
| `make reproduce` | Compile two separate source trees with the native cache disabled and compare executables |
| `make local-acceptance` | Test suite, archive verification, catalog, 100 simulated missions, one 100-assignment project, isolated packager exercise and reproducibility |
| `make linux-test` | Stage a private Linux build, run tests, verify package and compare builds |
| `python3 tests/terminal_metrics.py --frames 6000 --max-rss-growth-kib 2048` | Sustained navigation and a Linux dashboard RSS growth check |
| `python3 tests/measure.py` | CLI launch, history replay, transcript and diff timings |
| `python3 tests/terminal_metrics.py` | Terminal startup, idle CPU, memory and input latency |
| `python3 tests/soak.py --seconds 120` | Repeated recovery, resize, archival and shutdown in a persistent terminal |
| `make dev-package` | Rebuild, exercise the installed program and produce a private unsigned archive |
| `make deb-package` | Build and test a private native Debian 13 package using rootless extraction |

For native CMake workers, run `cmake -S . -B build/worker`, `cmake --build build/worker` and `ctest --test-dir build/worker --output-on-failure`. The worker adapter uses the same Makefile. Start from a clean build directory.

## Interpret the results

A passing fixture establishes controller behavior against that fixture. The 100-mission run uses synthetic provider replies and reservations. The endurance test uses shell programs for the two roles. The self-test uses simulated models on a disposable copy of the actual packager. Neither measures vendor quality or prices.

For a real two-model exercise, use the [project guide](CONFIGURATION.md) with two local inference endpoints. A successful run must show a verified tree, a current review, a merged local commit and the intended behavior when checked independently. Inspect the proposed tests as well as their exit code. The optional subscription fixture in `tests/live` is account-specific and can consume quota. It is excluded from ordinary checks.

For focused runs after building, use `python3 tests/decisions.py` for amendments, independent check snapshots and evidence tampering. Use `tests/discovery.py` and `tests/library.py` for read permissions, `tests/standby.py` and `tests/stream.py` for loopback failures, and `tests/sessions.py` for archive integrity. Invoke each with Python 3. The terminal soak restores and rearchives every finished mission.

Run `python3 tests/cadence.py` for review intervals and final approval, `python3 tests/limits.py` for correction budgets and `python3 tests/profiles.py` for presets. Use `python3 tests/repair.py` for scoped recovery, `python3 tests/diagnostics.py` for baseline comparisons and `python3 tests/export_atomic.py` for competing Git updates.

Use `python3 tests/transfer.py` for moved source branches and independent approval, `python3 tests/context7.py` for local MCP exchanges and `python3 tests/claude.py` for installed client combinations with simulated replies. The macOS tests in `tests/apple.py` include a portable profile check and a native integration case skipped on other hosts.
