# Terminology standard

Standard version: 1.0

Preserve exact interface labels, command names, API identifiers and configuration values. Define product terms, abbreviations and deprecated expressions in project configuration. Expand unfamiliar abbreviations for general readers. Do not replace precise terms with vague language.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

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
