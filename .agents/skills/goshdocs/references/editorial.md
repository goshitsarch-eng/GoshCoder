# Editorial standard

Standard version: 1.0

Write for a person who wants to understand or use the software. Explain what something does before describing how it is implemented. Keep technical detail when it helps the reader make a decision, complete a task or maintain the system. Continuous prose is the default. Use lists, tables and headings when they make the information easier to understand.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

## GD-EDIT-001: Do not use em or en dashes as prose punctuation

Authored prose must use full stops, commas, colons, semicolons or parentheses instead of em dash or en dash punctuation.

Severity: error. Assessment: deterministic.

Scope: authored prose, headings, list item prose, image alternative text.

Why this matters: Ordinary punctuation is easier to read consistently across documents and avoids substituting one dash form for another.

Good example: Acceptable punctuation

```text
The installer writes a configuration file. You can edit it later.
```

Poor example: Prohibited dash punctuation

```text
The installer writes a configuration file — you can edit it later.
```

## GD-EDIT-002: Avoid vague marketing claims

Do not use exaggerated or empty claims in place of an explanation of what the software does.

Severity: warning. Assessment: advisory.

Scope: product websites, README files, user documentation, release documentation.

Why this matters: Specific statements help readers evaluate the software. Vague synonyms for common marketing phrases have the same problem as the original phrases.

Good example: Specific explanation

```text
GoshCoder lets you use multiple AI coding agents from one application.
```

Poor example: Empty claim

```text
GoshCoder is a revolutionary, enterprise grade agent ecosystem.
```

## GD-EDIT-003: Avoid formulaic writing

Avoid repeated stock phrases, predictable summaries and unnecessary transitional statements.

Severity: suggestion. Assessment: advisory.

Scope: authored prose.

Why this matters: Repeated formulas add words without helping the reader. Natural variation is preferable to a fixed introduction and conclusion in every section.

Good example: Direct explanation

```text
The command reads the configuration before it scans any files.
```

Poor example: Formulaic introduction

```text
It is important to note that the command reads configuration first.
```

## GD-EDIT-004: Use lists when enumeration helps

Avoid converting every explanation into bullets. Long or dense lists should usually become paragraphs, tables or separate sections.

Severity: suggestion. Assessment: advisory.

Scope: Markdown documents.

Why this matters: Continuous prose explains relationships between ideas. Lists work well for requirements, options and short inventories.

Good example: Appropriate requirements list

```text
The build requires Go, Git and a C compiler.
```

Poor example: Explanation as a list

```text
- The parser reads Markdown.
- It builds a tree.
- Rules inspect the tree.
- Findings are returned.
```

## GD-EDIT-005: Avoid fragmented paragraphs

Related sentences should normally remain together in coherent paragraphs rather than appearing as isolated lines or tiny blocks.

Severity: suggestion. Assessment: advisory.

Scope: Markdown documents.

Why this matters: Fragmented text makes relationships harder to follow and can resemble a chat transcript instead of a manual.

Good example: Coherent paragraph

```text
The scanner reads configuration first. It then discovers documents and checks them against the selected profile.
```

Poor example: Fragmented explanation

```text
The scanner reads configuration first.

It then discovers documents.

It checks them against the profile.
```

## GD-EDIT-006: Avoid unnecessary headings

Do not give every short paragraph its own heading. Add a heading when it helps readers navigate a meaningful section.

Severity: suggestion. Assessment: advisory.

Scope: Markdown documents.

Why this matters: Excessive headings interrupt reading and make the document outline less useful.

Good example: Useful section

```text
## Installation

Download the archive and extract it into a directory on your PATH.
```

Poor example: Heading for every sentence

```text
## Download

Download the archive.

## Extract

Extract the archive.
```

## GD-EDIT-007: Avoid repetitive formatting

Do not begin every paragraph or list item with bold text, repeat the same sentence structure or use decorative separators and badges.

Severity: suggestion. Assessment: advisory.

Scope: Markdown documents.

Why this matters: Formatting should support comprehension. Repetition draws attention away from the information.

Good example: Restrained formatting

```text
The configuration file controls document locations and rule severity.
```

Poor example: Repeated bold introductions

```text
**Configuration:** The configuration controls locations.

**Validation:** Validation controls checks.
```

## GD-EDIT-008: Do not claim readiness without acceptance evidence

Production readiness, security, accessibility, reliability and similar claims require appropriate supporting evidence and stated limitations.

Severity: warning. Assessment: deterministic.

Scope: product websites, README files, release documentation, operational documentation.

Why this matters: A successful build or a small test suite does not establish operational readiness. Readers need to know what was checked and what remains open.

Good example: Qualified status

```text
The Windows CLI passes the current test suite. macOS and Linux verification is recorded separately.
```

Poor example: Unsupported status

```text
This release is production ready and secure on every platform.
```

## GD-EDIT-009: Avoid decorative writing artifacts

Avoid emojis, decorative badges, excessive exclamation marks and unnecessary quotation marks in ordinary documentation.

Severity: suggestion. Assessment: advisory.

Scope: Markdown documents.

Why this matters: These artifacts rarely improve technical understanding and can make documentation harder to scan or translate.

Good example: Plain statement

```text
The command writes a JSON report.
```

Poor example: Decorative statement

```text
The command writes JSON!
```
