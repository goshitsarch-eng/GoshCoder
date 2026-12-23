# GoshCoder evidence index

This directory records the evidence behind documentation claims that would otherwise be easy to overstate. GoshDocs validates record structure and artifact references; it does not prove that a claim is true. Read the linked artifact and its limitations before relying on a record.

## Evidence states

The records use the GoshDocs evidence states:

| State | Meaning |
| --- | --- |
| `verified` | The linked evidence directly supports the claim within its stated environment and scope |
| `implemented-unverified` | The implementation exists, but adequate verification is incomplete |
| `partially-implemented` | Only part of the intended behavior exists |
| `experimental` | The behavior exists but remains significantly uncertain or changeable |
| `planned` | The behavior is intended but not implemented |
| `unsupported` | The behavior is not supported |
| `unknown` | Available information is insufficient |

A state applies to the exact claim in its record, not to the whole product. For example, a verified test run says nothing about production reliability, and a verified unit test does not establish live provider compatibility.

## Current records (3.0.1, 2026-12-21)

The test record is for 3.0.1. The others were made with the 3.0.0 release candidate and were not repeated.

| Record | Claim scope |
| --- | --- |
| [cargo-tests.evidence.yaml](cargo-tests.evidence.yaml) | Test results for 3.0.2 before its release, on Linux and in continuous integration on Linux, macOS and Windows, and the earlier runs |
| [cli-surface.evidence.yaml](cli-surface.evidence.yaml) | The 3.0 command surface against the help output of the cross-built Windows binary |
| [migration-acceptance.evidence.yaml](migration-acceptance.evidence.yaml) | Migration of a sanitized copy of the GoshDOS 2.4.x production state on Linux and native Windows |
| [live-acceptance.evidence.yaml](live-acceptance.evidence.yaml) | The live three-model mission on native Windows with the installed coding agents, and the unattended run |
| [live-recovery.evidence.yaml](live-recovery.evidence.yaml) | 3.0.2: the first production failure of 3.x, reproduced with 3.0.1 and recovered on an isolated copy with the installed coding agents |
| [live-dispute.evidence.yaml](live-dispute.evidence.yaml) | 3.0.2: three technical disputes settled by the live Engineering Lead, two overruling the review and one directing work |
| [performance.evidence.yaml](performance.evidence.yaml) | Startup, command latency, idle memory and state size against the installed 2.4.3 |
| [screenshots.evidence.yaml](screenshots.evidence.yaml) | Which screenshots were recaptured from the release candidate and which remain historical |
| [documentation-validation.evidence.yaml](documentation-validation.evidence.yaml) | Documentation structure and reference checks for the recorded checkout |

Raw artifacts are stored in [artifacts/](artifacts/). They are deliberately small, inspectable records rather than claims copied from release notes. Artifacts from the 2.4.1 documentation pass (the 2.4.1 Windows test runs, the implementation inventory, the GoshDocs outputs) are kept as history; the records above say which artifacts support the 3.0 claims.

## Historical release evidence

[CHANGELOG.md](../../CHANGELOG.md) preserves release-time test counts, native Windows acceptance, performance measurements, live-provider observations, and soak results. Those entries are historical. They identify the release and environment where available, but they are not automatically rerun evidence for a later commit.

[CONTINUE.md](../../CONTINUE.md) is a maintainer handoff record with additional release context. It is not an evidence record and must not be treated as one. The engineering report for 3.0 is [docs/architecture/goshcoder-3-engineering-report.md](../architecture/goshcoder-3-engineering-report.md); it points at these records rather than restating them.

## Updating evidence

When behavior or verification changes, update the affected record instead of adding a stronger claim without support. Include the command, environment, result, date, and limitations. For a benchmark, also include hardware, operating system, software version, configuration, methodology, measured results, commit, and reproduction instructions.
