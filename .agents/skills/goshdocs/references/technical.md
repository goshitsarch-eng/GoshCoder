# Technical documentation standard

Standard version: 1.0

Technical documentation records architecture, interfaces, data, concurrency, build steps, tests, failure behavior and security boundaries. It should reduce the need to rediscover implementation details. Record significant decisions, alternatives, trade-offs and invariants without imposing an arbitrary length limit.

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

## GD-STRUCT-003: Use meaningful heading levels

Headings must descend in order and describe the content that follows.

Severity: warning. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: A sound outline supports navigation, publishing and assistive technology.

Good example: Ordered outline

```text
A level two heading follows the document title and introduces a major section.
```

Poor example: Skipped outline level

```text
A level four heading appears directly below the document title.
```

## GD-TERM-001: Use configured terminology consistently

Use preferred product, component and technical terms. Report configured deprecated variants when a deterministic comparison is possible.

Severity: warning. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Consistent names reduce confusion across documentation and interfaces.

Good example: Consistent term

```text
Use the term workspace for the project directory.
```

Poor example: Deprecated variant

```text
A configured deprecated name appears in prose.
```

## GD-TERM-002: Explain unfamiliar abbreviations

Expand an unfamiliar abbreviation on first use in documentation intended for general users.

Severity: suggestion. Assessment: advisory.

Scope: user documentation, product websites, README files.

Why this matters: Readers should not need prior knowledge of project or industry shorthand.

Good example: Expanded abbreviation

```text
The command line interface (CLI) reads a YAML file.
```

Poor example: Unexplained abbreviation

```text
The CLI reads a YAML file.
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
