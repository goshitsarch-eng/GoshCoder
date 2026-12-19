# Documentation accessibility standard

Standard version: 1.0

Use a logical heading hierarchy, descriptive links and useful image alternatives. Do not communicate essential information only through colour, screenshots or symbols. Accessibility claims require their own verification and should name the methods and environments used.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

## GD-A11Y-001: Use a logical heading hierarchy

Headings must describe their sections and descend without skipping levels unless the document format requires otherwise.

Severity: warning. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Assistive technology users often navigate by heading level and text.

Good example: Logical levels

```text
# Installation

## Windows

Install the Windows archive.
```

Poor example: Skipped level

```text
# Installation

### Windows

Install the Windows archive.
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

## GD-A11Y-003: Use accessible tables

Tables need a header row, a clear purpose and a reasonable number of columns. Do not use a table only to create visual layout.

Severity: warning. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Screen readers use table structure to describe relationships between cells and headings.

Good example: Structured comparison

```text
| Platform | Status |
| --- | --- |
| Windows | Verified |
```

Poor example: Layout table

```text
| | |
| --- | --- |
| Install | Run |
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

## GD-LINK-003: Use descriptive link text

Link text should describe its destination. Avoid generic text such as click here or read more unless the surrounding context makes the purpose clear.

Severity: warning. Assessment: deterministic.

Scope: Markdown documents.

Why this matters: Descriptive links help all readers and are especially useful when assistive technology presents links as a separate list.

Good example: Descriptive destination

```text
Read the [backup and recovery guide](docs/user/recovery.md).
```

Poor example: Generic destination

```text
[Click here](docs/user/recovery.md) for recovery information.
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
