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
