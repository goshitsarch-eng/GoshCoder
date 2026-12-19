# User manual standard

Standard version: 1.0

Organize a user manual around tasks rather than internal components. Explain unfamiliar concepts before using them. Procedures should include prerequisites, ordered actions, expected results and recovery steps. Screenshots must show the software version being documented.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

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
