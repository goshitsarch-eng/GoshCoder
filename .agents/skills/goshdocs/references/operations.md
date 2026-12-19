# Operational documentation standard

Standard version: 1.0

Operational documents must remain useful during an incident. Identify prerequisites, risks, expected outcomes, verification and recovery. Clearly mark operations that can lose data, interrupt service or make irreversible changes.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

## GD-OPS-001: Runbooks require verification and recovery

Operational procedures must state prerequisites, expected outcomes, verification steps, failure conditions and recovery options.

Severity: error. Assessment: deterministic.

Scope: runbooks, deployment procedures, recovery procedures.

Why this matters: An operator may use the document during an incident without knowing the implementation in detail.

Good example: Complete procedure

```text
Verify the service responds on the health endpoint. If it does not, restore the previous archive using the rollback procedure.
```

Poor example: Incomplete procedure

```text
Deploy the new archive and restart the service.
```

## GD-OPS-002: Identify destructive operations

Clearly warn about operations that can lose data, interrupt service or make irreversible changes.

Severity: error. Assessment: deterministic.

Scope: runbooks, deployment procedures, recovery procedures.

Why this matters: Readers need to understand consequences before running a command.

Good example: Explicit consequence

```text
This command deletes the existing index. Restore it from the backup created in step 2 if the rebuild fails.
```

Poor example: Hidden consequence

```text
Run the cleanup command.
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
