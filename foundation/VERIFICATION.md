# Acceptance plan

First compile valid and invalid transitions and run SDK probes. Then test the controller with disposable repositories and offline agents. Require a successful local integration and a failing run with bounded recovery. Exercise stale objects, denied state access, forged success, rejected review, cancellation, interrupted dispatch, corrupt records, concurrent locks, budget exhaustion and branch divergence. Check terminal behavior in a PTY. Require independent platform runs, live adapters, resource measurements and sustained tests before release.

## Reproduce locally

Use Foundation 1.7.10 on macOS arm64. Run `make test` for the compiler check, formatter, lint, C-backend native build, Foundation units, platform and compiler probes, then disposable Git and PTY tests. The compile-fail harness expects specific diagnostic codes. The fixture subprocesses and HTTP servers are local. Run `make reproduce` for two clean native builds and a byte comparison. Default LLVM builds contained different temporary object paths. The C backend avoids that difference on this host.

## Recovery procedure

1. Keep the entire bare repository and its mission directory. Inspect `status`, `events`, `verify` and `review`. Use `git show-ref` to compare main with the mission checkpoint.
2. If a dispatch stopped, `run` retains its reservation and returns an interrupted worker, verification or review to revision. Interrupted planning blocks. A pending save or merge reconciles the exact object. A changed target cannot be silently integrated.
3. If an interruption left exactly one complete event after the recorded head, `recover` checks the old chain, policy and new transition and advances the head once. Repeat `status`. The torn-head test reconstructs this interruption. It also checks that a second recovery fails.
4. For corruption, preserve the failed copy and restore a known-good whole backup at its original path. The repository path is part of the policy. Never graft records from another workspace. A malformed event or lost head needs manual investigation.
5. For an exhausted budget, preserve the record, cancel and run once to record cancellation. Archive the terminal mission. Establish fresh policy and authorization for a new assignment. Never change limits mid-mission.

Cases include happy path, failed verification followed by repair, rejected review, scope and policy mutation, stale combined content, process timeout, cancellation, divergent Git, concurrent control, native binary replacement, failed reservations, archive, numeric-only import, PTY interaction and local HTTP decoding. A process crash and power loss are different failure modes. Recovery tests simulate interrupted persistence by changing fixture files.

## Stage 5 follow-up at 4e2136c

**Release held.** Foundation 1.7.10 built both ARM64 packages. The new dashboard fits action messages at 42 columns and explains a denied second start. The checkout now includes package checks, a native CTest adapter and a regression for terminal input and restoration. Raw terminal sessions, screenshots and diagnostics stay private.

| ARM64 runtime | Executable SHA-256 | Private archive SHA-256 |
|---|---|---|
| macOS 27.3.1 | `c6cdeedeb025e95cba5d77d05dc0894b513e0b0c54c73d0c1a96671c18f5f541` | `6ca4cc018760375a81397027dffae13c36b74126366a7200af0836037d0feef2` |
| Debian 13 guest | `8c6a37f8bb9776fd30af5ee2715f85accbdba472a1ce45665aab1edcd8453dc6` | `6e77df689188cbfd208c261f0939ea83db8ffc8fa30f3b45593eeeb2bc60d5ca` |

- `make local-acceptance` on macOS and `make linux-test` on Debian passed 10 units, platform and type probes including six compile failures, 61 mission, 24 terminal, 8 finance, 11 protocol and 4 client boundary cases each. Two Mac fixture clones raced Git maintenance. After switching to Git transport, 100 parallel fixture checks passed. All three CTest targets passed on each native build host. Each extracted package passed install, replacement and all 24 terminal tests.
- The macOS executable and Debian package each passed 847 PTY route checks, 33 configuration cases and a save, restart, resize, integrate and reopen workflow. The Debian 120-second offline run completed 3,585 missions with 7,170 frame checks.
- On macOS, `python3 tests/soak.py --seconds 7200` completed 17,112 offline missions and 34,224 frame checks in 7,208.882 seconds. Peak terminal RSS was 5,328 KiB. The slowest sampled event refresh took 2.964 ms. Shutdown restored the terminal and Git integrity checks passed.
- Codex 0.180.0 with gpt-6-luna and Antigravity 1.6.7 with gemini-helium-low completed the subscription fixtures for normal integration and rejection followed by correction. Six replies reported 49,105 tokens. Both sandbox Lead steps omitted usage. Subscription cost is unknown.
- Ghostty on the Mac produced 60 inspected captures from 42 by 12 to 183 by 54. The separate idle probe measured 5,040 KiB RSS and 1.18 ms median navigation on macOS, 2,280 KiB and 0.405 ms on Debian.
- The Debian VTE run covered all 17 commands at three sizes on each of 45 simulated displays (nine resolutions, 100% to 200% text scale). All 2,759 screen and geometry checks passed. Every expected nonblank cell showed ink. Contact sheets and focused comparisons covered 144 Linux captures. The rest still need visual inspection.
- The first harness started the binary before VTE finished setting terminal attributes. One of 40 launches buffered input until Enter. Starting after terminal initialization gave 100 clean launches. The compact dashboard now explains a duplicate start and shows one Escape hint on confirmation.
- Orca 48.1 and AT-SPI 2.56.2 exposed terminal text during nine views. The speech log included dashboard and wizard output. Audio went to a null device. Spoken usability, VoiceOver, physical DPI changes, multi-monitor moves, a live endurance run and signed release acceptance remain open.

### Debian allocator diagnostic

Valgrind 3.24.0 found zero lost blocks and nine contexts with conditional reads of uninitialized data in Foundation's allocator during navigation. The [standalone probe](tests/probes/allocator.fn) reproduces two contexts with no application code. A separate Debian navigation run sampled 52,768 KiB RSS from 1.3 million through 2.1 million keypresses and after 20 idle seconds. The [SDK cache](https://github.com/brombin/foundation/blob/1322239f16fee566f07651af99befa6694cedd9f/runtime/src/core.c#L1776-L1809) checks a released block's marker. Keep the finding open until a corrected SDK passes both runs. No diagnostic was suppressed.

```sh
mkdir -p build
foundationc build tests/probes/allocator.fn --backend c -o build/allocator
valgrind --track-origins=yes --leak-check=full --error-exitcode=1 build/allocator
```

## Stage 5 terminal audit at bb241b0

The macOS ARM64 development build passed `make local-acceptance` using Foundation 1.7.10. The two clean builds and the running binary matched SHA-256 `0819171abf61c9ddf5bddaa37b5c48e7d6f65fae04a7ee91be42425c9f5c15df`. Replacement of the previous 4b93a4e binary preserved a verified mission. The SDK probes still emitted the deployment target warning recorded below.

- The suite passed 10 units, compiler and platform probes, 61 mission, 22 terminal, 8 finance, 11 protocol and 4 client boundary tests. The stress test ran 12 missions with four concurrent workspaces.
- Separate PTY checks matched expected screen text on 77 routes at 11 sizes. Another 33 cases covered three-role pin persistence for nine protocols and field boundaries. The agents used disposable local data.
- Ghostty 1.4.0 window captures covered 42 by 12, 72 by 16, 103 by 24 and 122 by 30 cells. Maximized and fullscreen launches measured 183 by 48 and 183 by 54. All used one Retina display. Screen captures and terminal logs remain local.
- The 120-second terminal soak completed 277 offline missions and 554 frame checks. Peak terminal RSS was 5,328 KiB. The navigation probe measured a median 1.349 ms on this host.
- At that checkpoint Stage 5 was incomplete. Repeat on Debian ARM64, other physical displays and scales, with assistive technology and live providers. No Foundation release package was tested.

## Interactive terminal at 96d0ec3

On macOS ARM64 with Foundation 1.7.10, `make test` passed 10 Foundation units, platform and compiler probes, 61 mission cases, 14 terminal cases, 8 financial cases, 11 protocol cases and 4 client boundary cases. The terminal suite covers resizing, command confirmation, stale state, wizard saves, cancellation and navigation during work. Some probe links warned about macOS 28.0 objects targeting 27.3.

- `make reproduce` produced matching SHA-256 `6ac6ce88c101b119ba78e08f9e2d931884a34385fcf3363bc7caec4ccd50e6e0`.
- `python3 tests/terminal_metrics.py` measured 0.01 CPU seconds over 10.01 idle seconds, 5,024 KiB RSS and 0.982 ms median navigation.
- `python3 tests/soak.py --seconds 60` passed 150 offline missions and 300 frame checks in 60.381 seconds. Peak terminal RSS was 5,312 KiB. This run covered neither live providers nor Debian.

## Platform checkpoint at 5a7830d

**Release on hold.** The local paths passed. Direct vendor credentials and billing, general external-agent confinement, a sustained live soak, Windows isolation, independent security review and release packaging remain open. No tag or release was created.

Foundation 1.7.10, C backend. Each platform passed check, format, lint, 8 unit cases, platform and positive compile probes, 6 expected compile failures, 61 mission cases, 8 finance cases, 11 protocol cases and 4 offline client cases. These include a denied connection to a host listener and failed cross-event receipt reuse. Two isolated builds matched the tested binary per platform.

| Runtime | Mission suite | SHA-256 |
|---|---:|---|
| macOS 27.3 ARM64 | 46.214 s | `13647d6d5d0ebd38c90f384d1e853b4bdc8e4f406cdd7e40e8c51eac3f7d62fe` |
| Debian 13 ARM64 VM, bubblewrap 0.12.0 | 15.643 s | `363d6588909092245cca17dc3f5b9d23e0bf45e7b8e2cf08c8dd7d46e0362cea` |

The Debian run used QEMU with hardware virtualization, a non-root user, no host filesystem share and no external network device during tests. After the initial package setup failed, a retry installed the prerequisites. The Linux port needed POSIX feature declarations, explicit user namespace selection and event-specific sandbox input names. The original interruption cases then passed unchanged. The macOS platform and worker probes still warn about a 28.0 object linked for 27.3. Workloads overlapped, so these timings cannot rank the platforms.

On macOS use `make local-acceptance` for the constituent offline checks and `make audit` for historical indexes. Use `make linux-test` on Debian ARM64 for the isolated build, tests, installation and reproducibility check. Both platforms passed private install and verified resume. On macOS, `python3 tests/install.py PATH_TO_PREVIOUS_BINARY` also passed replacing a rebuilt d3ee927 at the verified state. Only this upgrade path was tested. The stress test completed 12 missions at concurrency four in 2.28 s. At b5ee519 the 180-second offline TUI soak completed 188 missions, 376 frames, 5,024 KiB peak UI RSS and a final Git integrity check.

The native resolver matched 1,748 historical entries across 53 provider keys and rejected two absent lookups. Historical IDs include removed and retired routes. The full sweep ran before receipt reporting, followed by one entry per key on the final build. Local HTTP fixtures exercise message structure, pinning and usage, without authenticating to those services.

### Subscription checks

Two disposable macOS runs used only gpt-6-luna and gemini-helium-low at low effort. The first completed in two model replies (16,433 reported tokens). The four-reply negative control deliberately requested 41 first. The compiler accepted that valid program, the independent Advisor rejected the incorrect result and the engine preserved main. A fresh Coder proposal returned 42 and passed a second compiler check and review before local integration (32,656 reported tokens across the four calls). These runs predate the final receipt changes. Costs and comparative pricing were unavailable. No actual dollar charge was inferred from token counts.

## Integrated checkout at 535c39e

Run from `foundation/`. Foundation 1.7.10 on macOS arm64 passed check, format, lint, 7 unit cases, the platform probe, positive compile, 6 expected compile failures, 60 integration cases (34.174 s) and 4 offline client cases. The platform probe linked with a deployment target warning (28.0 object, 27.3 link). Two isolated C-backend builds and the tested executable matched SHA-256 `af3549918cb53e530fdb66009022bb0e50e2b6efdd4068cc996e42808a46147c`. The repository Rust workflow does not run these checks.

`make audit` reproduced all indexes for 191, 262 and 270 tracked files respectively. New regression tests exercise cancellation on either side of a ref update, divergence, linked worktrees, context limits, verifier identity and stale reports. No live provider requests in this run.

| Local workload | Observation |
|---|---|
| tests/stress.py | 12 missions, 4 concurrent, 256 KiB each, 120 status checks in 1.71 s |
| tests/measure.py | 99 failures in 1.099 s. Median status 2.92 ms initially and 5.41 ms at 202 events |
| tests/terminal_metrics.py | 0.01 CPU s in 10 idle seconds, 4,816 KiB RSS, median navigation 0.426 ms |

The final 60-second soak passed 148 missions and 296 frames in 60.164 s, with 5,024 KiB peak terminal RSS. At cab6e1a, `python3 tests/soak.py --seconds 120` passed 266 offline missions and 532 frames in 120.628 s. Peak terminal RSS was 4,960 KiB. These short local runs do not establish long-session reliability or a speedup against 2.4.3.

## Earlier verified checkpoint

Source and tests at b960b63, Apple Silicon, Darwin 27.3.0, Foundation 1.7.10. Commands ran locally on disposable data.

| Check | Observed result |
|---|---|
| make test | check, format and lint passed. 6 Foundation unit tests, 1 platform run, 1 positive compile, 6 expected compile failures and 43 integration cases and 4 offline client boundary tests passed. Integration run took 34.761 s |
| make reproduce | Both clean builds and the working binary had SHA-256 `98d2807cb05a1cf85eeef17c6b0a9e3661a5bb3794937f6ffc1cc886278f1736` |
| python3 tests/stress.py | 12 missions at concurrency 4, 256 KiB proposals, 120 status reads, 3.49 s. Peak child RSS 8,306,688 bytes |
| python3 tests/measure.py | 99 worker failures after one Lead call exhausted 100 requests in 2.403 s. 202 events. Median status launch over 20 samples rose from 7.60 ms to 13.69 ms. Peak child RSS 7,356,416 bytes |
| python3 tests/compare.py PATH_TO_243 | Alternating 30 warm version launches per binary. Rust 2.4.3 median 9.705 ms, 30,269,392 bytes. Foundation median 8.751 ms, 606,536 bytes |

The comparison uses just --version. The two binaries implement different feature sets. Child RSS is a high-water mark across fixture processes. Neither measure establishes model overhead or end-to-end speed. No sustained multi-hour soak, power-loss test, upgrade, signing, GoshCI package or second platform has passed acceptance.

The first arbitration test used an error exit for a finding. It reached the request cap. The corrected fixture returns explicit findings with exit zero. The test now requires two verification passes and two review dispatches despite an APPROVE response from the Arbitrator.

A private copy installed with mode 0755 in a fresh directory completed the fixture. The JSON view reported merged at event 14, Git returned 42 from main:solution.txt and git fsck succeeded. A separate integration test used a pinned Foundation compiler to reject and then check real source.

## Live client evidence

The opt-in [subscription fixture](CONFIGURATION.md#subscription-test) passed twice. In the stricter run on b0fbbea the local Lead script and two vendor clients used three reservations. Codex CLI 0.180.0 (gpt-6-luna, low effort) returned the source in 3.02 s and reported 2,370 tokens. Antigravity CLI 1.6.2 (gemini-helium-low) returned approval in 3.68 s and reported 14,034 tokens. The controller checked the compiler evidence, integrated locally and returned 16,404 known tokens with one unreported local dispatch. This is one run, not a session spending total. Subscription charges are unknown.

Both clients had previously returned correct standalone code. Antigravity required the prompt to be attached to --print. Its CLI warns that disabling slash commands negates plan mode. The final fixture uses plan mode with a fixed input and no slash-command override. The local service reports the selected CLI route. This test cannot establish remote billing or arbitrary-workspace isolation.

## Terminal soak

Run `python3 tests/soak.py --seconds 120`. One PTY stays open as isolated offline CLI processes repeatedly fail verification, repair, retest, approve, integrate and archive. The test checks the target, mission IDs, request counts and Git object integrity. Memory is sampled with ps after each integration. The refresh measurement times an explicit panel navigation, not the automatic refresh interval. The older d3bf2e0 binary completed 469 missions in 180.151 seconds with 4,912 KiB maximum sampled TUI RSS.

The first automatic-refresh run reached 325 missions, then failed its five-second quit deadline after archival. Twenty-five shorter runs did not reproduce the failure. The reader now passes a quit event directly to the renderer. The harness requires a complete frame from the requested panel and drains output until cursor and screen restoration. The earlier failure did not identify whether channel shutdown or PTY backpressure caused the delay.

In the new crash tests the harness kills a real controller after it records a Coder or Advisor reservation. A restarted Coder must reserve a new request. A restarted review requires a fresh implementation, test and review. The archived-workspace test waits for the missing journal notice, then verifies the cursor and screen restoration sequences and successful exit.

On the same machine `python3 tests/terminal_metrics.py` sampled 4,816 KiB RSS both before and after 10.02 idle seconds and 0.01 seconds of process CPU time. Thirty panel changes without workers took 0.877 ms median and 1.303 ms maximum to render the footer in a 108 by 32 pseudo-terminal.

The repeat with the corrected reader and harness ran for 125.238 seconds on the final binary. It passed 232 missions and 464 complete frame checks. Maximum observed panel refresh was 10.976 ms. Peak sampled TUI RSS was 4,944 KiB. The terminal restored its cursor and alternate screen, exited with zero status and the target passed git fsck. These short offline runs do not establish multi-hour reliability.
