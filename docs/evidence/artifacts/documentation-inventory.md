# Documentation inventory and gap analysis

Date: 2026-12-19

## Starting inventory

The initial GoshDocs scan found five documentation files: `README.md`, `docs/guide.md`, `docs/reference.md`, `docs/auto-mode-guide.md`, and `CHANGELOG.md`. `CONTINUE.md` is a maintainer handoff record and was excluded from product-document validation. The handbook is generated HTML and was reviewed through its Python sources.

The selected profile is `cli`. The initial configuration mapped existing paths for the README, user manual, technical reference, and releases. It also reserved recommended paths for testing, evidence, and limitations, which did not yet exist.

### Baseline findings

The initial check reported 203 findings: 190 errors and 13 suggestions. The main groups were:

- 177 uses of em dash or en dash punctuation in authored prose.
- 13 missing required sections across the README, user guide, technical reference, and changelog.
- Seven unexpanded abbreviations in general-user documentation.
- Three repeated bold-introduction formatting findings.
- Missing recommended testing, evidence, and limitations documents.

The baseline made these historical findings visible without allowing them to hide new findings. The rewrite did not disable rules or add exceptions to suppress legitimate issues.

## Implementation and content review

The review inspected the Rust source, tests, configuration schema, CI workflows, installers, existing documentation, and handbook build sources. It identified these substantive gaps in addition to the validator findings:

- README and handbook metadata lagged the Cargo version 2.4.1.
- The Auto Mode guide presented itself as 2.3.6 while containing 2.4.0 additions.
- The reference incorrectly said unsupported future configuration was `version > 1`; the current schema is version 2.
- Several examples used schema version 1 without identifying them as legacy input.
- The reference's verification section did not describe the 2.4.x evidence boundary.
- Windows documentation understated release-specific native Windows acceptance in one section and overstated credential permission behavior in another.
- The 2.4.1 state-size fix was absent from user-facing maintenance documentation.
- The 2.4.1 changelog wording needed to distinguish removal of the 64 KiB destructive pass from the ordinary collection caps that remain.
- Historical recovery commands implied that current `main` could still install a named 2.3.x release.
- Screenshot captions conflicted across documents, and no current 2.4.1 capture was available.

## Changes made

| Area | Change |
| --- | --- |
| README | Replaced the marketing-led landing page with overview, supported platforms, installation, quick start, configuration, documentation map, limitations, contributing, and license sections |
| User guide | Reorganized around Introduction, Installation, Initial configuration, Common tasks, Settings, Backup and recovery, Import/export, Accessibility, and Troubleshooting |
| Auto Mode guide | Made 2.4.x and wizard-first configuration the default path; retained older 2.3.x recovery procedures as historical notes |
| Reference | Added required technical sections and navigation; corrected schema, state-size, verification, Windows, and configuration-backup statements; retained detailed protocol and lifecycle material |
| Changelog | Added Summary and Known issues; qualified the 2.4.1 state-preservation claim; removed prose dash punctuation without changing release chronology |
| New documents | Added testing, limitations, security policy, contributing guide, evidence index, evidence records, and verification artifacts |
| Handbook | Updated current metadata to 2.4.1, added a large-state maintenance unit, rebuilt HTML, and preserved historical audit metadata |
| CONTINUE.md | Added navigable current/recent release headings and documentation verification guidance without deleting historical handoff content |
| Tooling | Added `scripts/check-docs.sh` for GoshDocs validation, version consistency, and generated handbook freshness |

## Final validation

The final GoshDocs check reports zero errors, warnings, or suggestions across 13 documentation files. Required coverage is 2 of 2 and recommended coverage is 5 of 5. All 203 baseline entries are resolved, and no baseline entries remain active. `goshdocs check --strict` also passes, and `goshdocs evidence check` validates the evidence records and artifact references.

The evidence records distinguish source inspection, documentation validation, screenshot inventory, and test execution. Raw outputs are in `artifacts/goshdocs-scan.txt`, `artifacts/goshdocs-check.txt`, and `artifacts/cargo-test.txt`.

The ordinary Windows test run with default parallelism, the CI stack setting, and the 85-minute stress test excluded reported 1,535 passes and three timing-related failures. All three failed tests passed in isolation. A second run with four test threads completed cleanly with 1,567 passes, zero failures, seven ignored, and the stress test excluded. Both results are recorded with their configurations.

The debug binary built successfully and reported version 2.4.1. Its `setup`, `config`, `git`, `failover`, `scope`, `auto`, and `ralph` help surfaces were captured in `artifacts/cli-help.txt`. Both published auto.json examples pass `goshcoder config validate --json` in an isolated agent directory with dummy credentials; no model request was made.

## Remaining gaps

- The optional API and operations document types are not present. The reference covers the application's public command/configuration surface, but a separate operations guide may become useful if deployment scenarios grow.
- Screenshots remain 2.4.0 captures. A current 2.4.1 visual pass requires launching the application and capturing the terminal interface.
- Live-provider and account-specific acceptance results are historical release records, not tests rerun for this documentation branch.
- Long-duration stress and soak tests are not part of ordinary documentation validation.
- Accessibility has not been independently audited.
- Documentation checks cannot prove factual accuracy, readability, production readiness, security, or reliability; independent review and user feedback remain necessary.