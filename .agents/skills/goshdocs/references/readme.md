# README standard

Standard version: 1.0

A README helps a new reader understand the project, install it and begin using it. Keep detailed design records, benchmarks and development history in their own documents. State significant limitations where a reader will encounter them before installation or use.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

## GD-STRUCT-001: Required documentation must exist

Every document marked required by the selected profile must exist at a configured path or at a documented default location.

Severity: error. Assessment: deterministic.

Scope: project structure.

Why this matters: Profiles set a minimum useful documentation set without requiring the same structure for every kind of software.

Good example: Complete profile

```text
A desktop project has a README and a user manual.
```

Poor example: Missing document

```text
A desktop project has no user manual.
```

## GD-STRUCT-002: Required sections must exist

Documents must contain the sections required for their type and profile. Section aliases allow equivalent wording without forcing one outline.

Severity: error. Assessment: deterministic.

Scope: project structure, Markdown documents.

Why this matters: Required sections cover information readers need while allowing projects to organize additional material freely.

Good example: Required installation section

```text
The README contains installation instructions under an Installation heading.
```

Poor example: Missing installation section

```text
The README describes features but gives no installation instructions.
```

## GD-STRUCT-004: Remove authoring placeholders

Published documentation must not contain unfinished placeholders such as TODO, TBD, lorem ipsum or bracketed insertion instructions.

Severity: error. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Placeholders indicate that required information is missing and can be mistaken for real instructions.

Good example: Completed text

```text
The configuration file is stored in the project root.
```

Poor example: Placeholder

```text
TODO: explain where the configuration file is stored.
```

## GD-LINK-001: Internal links must resolve

Links to local files must resolve to an existing target inside an authorized project root.

Severity: error. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Broken links prevent readers from reaching installation, reference and recovery information.

Good example: Existing target

```text
[Installation](docs/user/installation.md)
```

Poor example: Missing target

```text
[Installation](docs/user/missing.md)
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
