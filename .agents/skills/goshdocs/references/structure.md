# Structure and configuration standard

Standard version: 1.0

Profiles define required, recommended and optional documentation for a project type. Configuration maps those requirements to existing paths. Invalid configuration must produce a diagnostic rather than silently disabling checks. Exceptions need a reason and may have an expiry date.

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

## GD-STRUCT-005: Avoid empty sections

A heading should be followed by useful content before the next heading.

Severity: warning. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Empty headings suggest missing information and create a misleading outline.

Good example: Populated section

```text
The Troubleshooting heading is followed by a recovery procedure.
```

Poor example: Empty section

```text
A Troubleshooting heading is immediately followed by another heading.
```

## GD-STRUCT-006: Avoid unintended duplicate documentation

Substantial repeated paragraphs should have a clear purpose or be replaced with a link to the canonical explanation.

Severity: suggestion. Assessment: deterministic.

Scope: project documentation.

Why this matters: Copies drift apart and make updates unreliable.

Good example: Canonical explanation

```text
The installation guide is maintained in docs/user/installation.md and linked from the README.
```

Poor example: Repeated explanation

```text
The same long installation explanation appears in five documents.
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

## GD-LINK-002: Internal anchors must resolve

A link to a heading anchor must match a heading in the target Markdown document using the documented anchor rules.

Severity: error. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Heading links are common in manuals and technical references.

Good example: Existing anchor

```text
[Recovery](#restore-a-backup)
```

Poor example: Missing anchor

```text
[Recovery](#old-recovery-heading)
```

## GD-LINK-004: Images require alternative text

Every informative Markdown image must include non-empty alternative text.

Severity: error. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Missing alternatives leave assistive technology users without the information conveyed by the image.

Good example: Alternative supplied

```text
![The backup settings window](backup-settings.png)
```

Poor example: Alternative missing

```text
![](backup-settings.png)
```

## GD-LINK-005: Local links must remain inside the project

Relative links must not escape the configured project root through path traversal or symbolic links.

Severity: error. Assessment: deterministic.

Scope: Markdown documents, project validation.

Why this matters: Validation should not read or expose unrelated files.

Good example: Project-relative target

```text
[Technical overview](../technical/overview.md)
```

Poor example: Escaping target

```text
[Unrelated file](../../../private/file.md)
```

## GD-CONF-001: Configuration must be valid

Invalid or unreadable configuration must produce a diagnostic. It must not silently disable validation.

Severity: error. Assessment: deterministic.

Scope: project configuration.

Why this matters: A partial configuration can otherwise give a false impression of success.

Good example: Diagnosed error

```text
The profile name is invalid. Validation stops and lists the supported profiles.
```

Poor example: Silent fallback

```text
The profile is ignored and all checks are skipped.
```

## GD-CONF-002: Configuration must reference a supported standard

The configured standard version must be supported by the application.

Severity: error. Assessment: deterministic.

Scope: project configuration.

Why this matters: Rules and profiles can change between standard versions.

Good example: Supported version

```text
standard_version: "1.0"
```

Poor example: Unsupported version

```text
standard_version: "99.0"
```

## GD-CONF-003: Expired exceptions must be visible

An expired exception no longer suppresses the associated finding and should produce a configuration diagnostic.

Severity: warning. Assessment: deterministic.

Scope: project configuration.

Why this matters: Exceptions represent temporary decisions and need review.

Good example: Current exception

```text
An exception includes a reason and an expiry date in the future.
```

Poor example: Expired exception

```text
An exception expired last year but still hides every related finding.
```

## GD-CONF-004: Exceptions require a reason

Every exception must identify a valid rule and explain why it applies.

Severity: error. Assessment: deterministic.

Scope: project configuration.

Why this matters: A reason allows maintainers to review whether the exception is still appropriate.

Good example: Explained exception

```text
The generated API reference is excluded because its formatting comes from the generator.
```

Poor example: Unexplained exception

```text
A rule is disabled with no reason.
```
