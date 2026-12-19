# API and SDK standard

Standard version: 1.0

API documentation describes public contracts rather than internal implementation details. Document parameters, return values, errors, lifecycle, side effects and compatibility. Generate reference material from source where useful, then add explanations and tested examples.

This page is generated from the canonical GoshDocs rule catalog. Do not edit it directly.

## GD-API-001: Document public API contracts

Public API documentation must describe parameters, return values, types, errors, lifecycle requirements and side effects where applicable.

Severity: warning. Assessment: deterministic.

Scope: API documentation, SDK documentation.

Why this matters: Users of an interface need its contract, not a tour of the implementation.

Good example: Contract explanation

```text
Close releases the connection. It returns an error if the connection is already closed.
```

Poor example: Implementation-only description

```text
Close calls the internal shutdown function.
```

## GD-API-002: Distinguish public interfaces from internals

Label public, experimental, deprecated and internal interfaces clearly.

Severity: warning. Assessment: deterministic.

Scope: API documentation, SDK documentation.

Why this matters: Readers need to know which contracts they can rely on and which may change without notice.

Good example: Explicit stability

```text
This package is experimental and may change between minor releases.
```

Poor example: Unclear stability

```text
This package is available.
```

## GD-API-003: Test API examples where practical

API examples should be exercised against the documented version and identify any setup or limitations.

Severity: warning. Assessment: deterministic.

Scope: API documentation, SDK documentation.

Why this matters: Examples become part of the interface contract. Incorrect examples cause integration failures.

Good example: Tested example

```text
This example is compiled by the SDK example tests.
```

Poor example: Unverified example

```text
This example should work in any application.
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
