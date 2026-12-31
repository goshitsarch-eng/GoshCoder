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

## Verified checkpoint

Source and tests at 5bf364c, Apple Silicon, Darwin 27.3.0, Foundation 1.7.10. Commands ran locally on disposable data.

| Check | Observed result |
|---|---|
| make test | check, format and lint passed. 4 Foundation unit tests, 1 platform run, 1 positive compile, 6 expected compile failures and 37 Python integration cases passed. Integration run took 28.231 s |
| make reproduce | Both clean builds and the working binary had SHA-256 `5d825c19d9c419f64df8e887dd2baac1ac9c16977622c15234b907f7e1344c9b` |
| python3 tests/stress.py | 12 missions at concurrency 4, 256 KiB proposals, 120 status reads, 3.47 s. Peak child RSS 8,863,744 bytes |
| python3 tests/measure.py | 99 worker failures after one Lead call exhausted 100 requests in 3.029 s. 202 events. Median status launch over 20 samples rose from 8.11 ms to 13.00 ms. Peak child RSS 7,110,656 bytes |
| python3 tests/compare.py PATH_TO_243 | Alternating 30 warm version launches per binary. Rust 2.4.3 median 10.192 ms, 30,269,392 bytes. Foundation median 9.448 ms, 564,728 bytes |

The comparison uses just --version. The two binaries implement different feature sets. Child RSS is a high-water mark across fixture processes. Neither measure establishes model overhead or end-to-end speed. No live model, sustained multi-hour soak, power-loss test, upgrade, signing, GoshCI package or second platform has passed acceptance.

The first arbitration test used an error exit for a finding. It reached the request cap. The corrected fixture returns explicit findings with exit zero. The test now requires two verification passes and two review dispatches despite an APPROVE response from the Arbitrator.
