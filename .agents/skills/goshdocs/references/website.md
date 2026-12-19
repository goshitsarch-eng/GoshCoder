# Product website standard

Standard version: 1.0

A product page should explain what the software is, who it is for and what it currently does. A visitor should be able to understand the product within about thirty seconds. Use real screenshots when they help. Do not invent adoption, performance, customer or compatibility claims.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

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

## GD-A11Y-002: Provide useful image alternatives

Images that convey information need concise alternative text. Explain important visual information in the surrounding prose as well.

Severity: error. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: A reader who cannot see the image still needs the information it conveys.

Good example: Useful alternative

```text
![The project settings window with the Backup tab selected](backup-settings.png)
```

Poor example: Missing alternative

```text
![](backup-settings.png)
```

## GD-A11Y-004: Do not rely on visuals alone

Do not communicate essential instructions only through colour, screenshots, diagrams or decorative symbols.

Severity: suggestion. Assessment: advisory.

Scope: user documentation, product websites.

Why this matters: Text remains available to assistive technology, search, translation and readers who cannot load images.

Good example: Text and visual

```text
Select Save. The button is labelled Save in the lower right corner.
```

Poor example: Visual only

```text
Select the green button shown below.
```
