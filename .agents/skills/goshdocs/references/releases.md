# Release documentation standard

Standard version: 1.0

Release notes explain what changed for users. Separate user-visible improvements and fixes from internal engineering records. Identify breaking changes, migration steps, deprecations and known issues. Do not call a release production ready until its acceptance criteria pass.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

## GD-REL-001: Separate release change categories

Release notes should distinguish user-visible changes, fixes, breaking changes, migrations, deprecations and known issues where applicable.

Severity: warning. Assessment: deterministic.

Scope: release notes, changelogs.

Why this matters: Users need to identify the effect of an upgrade without reading an engineering commit log.

Good example: User-focused entry

```text
The export command now preserves empty sheets.
```

Poor example: Internal-only entry

```text
Refactored the exporter service.
```

## GD-REL-002: Mark breaking changes and migrations

Breaking changes and required migration steps must be explicit in release documentation.

Severity: warning. Assessment: advisory.

Scope: release notes, changelogs.

Why this matters: Users need to assess and perform upgrades safely.

Good example: Explicit migration

```text
The configuration key `output` is now `output.path`. Update existing files before starting version 2.
```

Poor example: Missing migration

```text
Configuration handling has changed.
```

## GD-REL-003: Do not present internal work as a user feature

Internal engineering work belongs in a technical changelog unless it produces an identifiable benefit for users.

Severity: suggestion. Assessment: advisory.

Scope: release notes, changelogs.

Why this matters: Release notes should explain outcomes that users can observe or act on.

Good example: User benefit

```text
Large projects now open without rebuilding the search index on every launch.
```

Poor example: Internal activity

```text
Added a new internal cache manager.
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
