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

A state applies to the exact claim in its record, not to the whole product. For example, a verified GoshDocs result says nothing about production reliability, and a verified unit test does not establish live provider compatibility.

## Current records

| Record | Claim scope |
| --- | --- |
| [documentation-validation.evidence.yaml](documentation-validation.evidence.yaml) | Documentation structure, links, editorial rules, and evidence references for the recorded checkout |
| [cargo-tests.evidence.yaml](cargo-tests.evidence.yaml) | Observed Windows test results: a four-thread run passed 1,567 tests with no failures; the default-parallel run had three timing failures, each passing in isolation |
| [cli-surface.evidence.yaml](cli-surface.evidence.yaml) | Implementation inspection of the documented CLI command surface |
| [screenshots.evidence.yaml](screenshots.evidence.yaml) | Screenshot file inventory and the limits of visual verification |

Raw artifacts are stored in [artifacts/](artifacts/). They are deliberately small, inspectable records rather than claims copied from release notes. The [documentation inventory](artifacts/documentation-inventory.md) records the starting gap analysis and the changes made during the rewrite.

## Historical release evidence

[CHANGELOG.md](../../CHANGELOG.md) preserves release-time test counts, native Windows acceptance, performance measurements, live-provider observations, and soak results. Those entries are historical. They identify the release and environment where available, but they are not automatically rerun evidence for a later commit.

[CONTINUE.md](../../CONTINUE.md) is a maintainer handoff record with additional release context. It is not an evidence record and must not be treated as one.

## Updating evidence

When behavior or verification changes, update the affected record instead of adding a stronger claim without support. Include the command, environment, result, date, and limitations. For a benchmark, also include hardware, operating system, software version, configuration, methodology, measured results, commit, and reproduction instructions.

Run `goshdocs evidence check` after editing a record. Do not promote a record to `verified` unless the linked artifact directly supports the exact claim. If an artifact is unavailable or a test was not run, leave the claim at `implemented-unverified` or record the gap in [the limitations](../limitations/index.md#verification-gaps).