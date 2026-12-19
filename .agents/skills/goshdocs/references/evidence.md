# Evidence standard

Standard version: 1.0

Evidence records connect claims to tests, screenshots, logs, benchmarks, artifacts or manual observations. A file can support a claim, but its existence does not prove the claim. Keep unknowns and unverified work visible. Compilation, tests and tool calls each have limited scope.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

## GD-EVID-001: Evidence references must exist

A reference to an evidence record must resolve to a readable file within the project.

Severity: error. Assessment: deterministic.

Scope: evidence references, project documentation.

Why this matters: Claims should point to inspectable support rather than unsupported assertions.

Good example: Existing record

```text
The claim links to docs/evidence/windows-cli.yaml.
```

Poor example: Missing record

```text
The claim links to a deleted evidence file.
```

## GD-EVID-002: Evidence requires metadata

Evidence records must identify the claim, state, subject, date and the supporting material required for their type.

Severity: error. Assessment: deterministic.

Scope: evidence records.

Why this matters: A file without context cannot be assessed or reproduced reliably.

Good example: Complete record

```text
The record includes the claim, state, version, date and test report.
```

Poor example: Incomplete record

```text
The record contains only a screenshot filename.
```

## GD-EVID-003: Referenced evidence artifacts must exist

Files referenced by an evidence record must exist within the project and be readable by the validator.

Severity: error. Assessment: deterministic.

Scope: evidence records.

Why this matters: Missing artifacts make the record impossible to inspect.

Good example: Existing artifact

```text
The test report path resolves to a file in the evidence directory.
```

Poor example: Missing artifact

```text
The record references a benchmark result that is not present.
```

## GD-EVID-004: Verified claims require supporting evidence

A claim in the Verified state must include at least one supporting evidence item with the metadata required for its type.

Severity: error. Assessment: deterministic.

Scope: evidence records.

Why this matters: Verification must be tied to an observation or reproducible result.

Good example: Supported verification

```text
The record links to a passing test report, command and software version.
```

Poor example: Unsupported verification

```text
The record says Verified but includes no supporting item.
```

## GD-EVID-005: Evidence state transitions must be supported

Recorded evidence state transitions must follow the permitted lifecycle and include support for any promotion to Verified.

Severity: error. Assessment: deterministic.

Scope: evidence records.

Why this matters: State changes should be explicit and reviewable rather than silent edits.

Good example: Recorded transition

```text
The record moves from Implemented but unverified to Verified and links to new test evidence.
```

Poor example: Unsupported transition

```text
The record moves from Planned to Verified without implementation evidence.
```

## GD-EVID-006: Claims requiring evidence need an evidence reference

Claims about performance, compatibility, accessibility, security, reliability and production readiness must link to supporting evidence or state the limitation explicitly.

Severity: warning. Assessment: deterministic.

Scope: all documentation.

Why this matters: These claims cannot be established by a successful build or an assertion in prose.

Good example: Supported claim

```text
The Windows installer was tested on Windows 11. See the linked test record.
```

Poor example: Unsupported claim

```text
The application is secure and works on every platform.
```

## GD-EVID-007: Preserve uncertainty in documentation

State when functionality is planned, experimental, partially implemented, unverified, unsupported or unknown.

Severity: warning. Assessment: advisory.

Scope: all documentation.

Why this matters: Missing information should remain visible rather than being filled with assumptions or silently promoted to a stronger state.

Good example: Explicit limitation

```text
Linux support is implemented but unverified on distributions other than Ubuntu 24.04.
```

Poor example: Unsupported certainty

```text
Linux is supported on every distribution.
```
