# Contributing to GoshCoder

## Scope

Contributions are welcome for the Rust application, tests, installers, documentation, and reproducible defect reports. Preserve the project's compatibility goals: pi-compatible session and credential formats where documented, provider-neutral engineering profiles, explicit user authority over permissions and billing, and deterministic enforcement of lifecycle and safety rules.

Read the [reference](docs/reference.md) before changing a public command, configuration field, session format, provider integration, or security boundary. Check the [known limitations](docs/limitations/index.md) and existing tests before describing behavior as supported. For substantial architectural changes, open an issue first so compatibility and migration costs can be discussed.

Do not include API keys, subscription tokens, private session transcripts, proprietary source, or customer data in issues, tests, fixtures, or documentation. Use the process in [SECURITY.md](SECURITY.md) for vulnerabilities.

## Development setup

You need Git and Rust 1.100 or later. The repository pins Rust 1.100.1 and the required rustfmt and Clippy components in `rust-toolchain.toml`; rustup installs them on first use.

```sh
git clone https://github.com/goshitsarch-eng/GoshCoder.git
cd GoshCoder
make build
```

`make build` creates `bin/goshcoder` with a version stamp derived from Git. `make install` copies it to `$CARGO_INSTALL_ROOT/bin` or `~/.cargo/bin`. `make run` builds and launches the terminal interface. `make help` lists all targets.

The Makefile uses a POSIX shell. On native Windows, use `cargo build --release --locked --bin goshcoder` and copy `target\release\goshcoder.exe` onto your PATH, or run the Make targets from a suitable POSIX environment.

Generated model catalog files live in `data/`. `data/catalog.json` is generated from the pi reference, with local additions in `data/catalog_extra.json` and field corrections in `data/catalog_overrides.json`. Do not hand-edit the generated catalog. Consult `data/catalog_sources.md` and the catalog tests before changing provider data.

Build output belongs in `target/` or `bin/`. Release archives belong in `dist/`. None of these directories should be committed. Documentation screenshots belong under `docs/screenshots/` or `docs/handbook/screenshots/` and must include useful alternative text when referenced from Markdown.

## Tests

Run the ordinary suite and formatting checks before submitting a change:

```sh
make fmt-check
make vet
make lint
make test
make test-hermetic
```

`make test-hermetic` repeats the suite with deliberately invalid AWS credentials. This catches accidental dependence on the developer's cloud identity. Add equivalent isolation for any new credential-dependent test.

Use unit tests for isolated logic and integration tests for process, filesystem, persistence, terminal, provider-protocol, or recovery behavior. The stand-in programs in `tests/agents/programs/` are the preferred way to exercise external-agent protocols without live accounts. Long-running stress and soak tests should remain bounded and reproducible, with their duration and environment recorded.

When a change affects installation or release behavior, also run the relevant installer validation and, where practical, `scripts/release-roundtrip.sh`. `make dist` requires platform-specific cross-build tools and is not necessary for every change.

If `cargo-audit` is installed, run `make vuln`. A vulnerability fix should include a regression test where practical. Do not suppress an advisory without documenting the reason and reviewing whether the affected code path is reachable.

## Documentation

Documentation follows GoshDocs standard 1.0 using the `cli` profile in `.goshdocs.yaml`. Existing paths are mapped deliberately; do not move documents merely to match a template. Start with the README and user guide for task-oriented changes, then update the reference, Auto Mode guide, limitations, evidence, and release notes only where affected.

Before making a factual claim, inspect the implementation and tests. Distinguish these states: Verified, Implemented but unverified, Partially implemented, Experimental, Planned, Unsupported, and Unknown. Do not convert historical release results into current verification. A claim about compatibility, security, performance, reliability, accessibility, or production readiness needs linked evidence or an explicit limitation.

Run documentation checks while editing and before committing:

```sh
goshdocs scan
goshdocs check
goshdocs evidence check
goshdocs check --strict
sh scripts/check-docs.sh
```

`goshdocs check --strict` treats warnings as blocking. `scripts/check-docs.sh` also verifies that the Cargo version, changelog heading, and handbook metadata agree, and that rebuilding the handbook produces the checked-in HTML. The configured baseline preserves historical debt; it is not a place to hide new findings. If a finding is a false positive, narrow the exception to the relevant file and rule and give a reason. Do not disable a rule globally just to make the result pass.

Preserve useful technical detail when editing. Prefer clear prose, real command examples, descriptive links, and restrained formatting. Avoid em dash and en dash punctuation, marketing claims, repeated bold introductions, and unsupported certainty. Keep `CONTINUE.md` as a maintainer handoff record rather than turning it into a user manual, and keep `CHANGELOG.md` historically accurate.

Update screenshots only when the current interface can be captured. Otherwise state the version shown and the verification gap. Use descriptive alternative text for informative images. Check local links and anchors after renaming a heading.

## Review

Pull requests should describe the problem, the implementation approach, and the verification performed. Include the exact commands run and any checks that could not be run. A passing build is not proof that documented behavior is complete.

Before requesting review, confirm that:

- the change is limited to its stated scope;
- tests cover the new or corrected behavior and preserve existing compatibility;
- generated files and documentation agree with the implementation;
- configuration migrations are non-destructive and have recovery coverage;
- no credentials, private paths, or unrelated user changes are included;
- documentation findings and evidence records have been updated where relevant.

Reviewers may ask for a failing test before the fix, a compiled-binary integration test for process behavior, or a live-provider qualification when a claim depends on an external service. Review feedback should identify the evidence gap or correctness issue, not just request more prose.

## Commit conventions

Keep commits focused and use a short imperative subject such as `fix: preserve audit approval across restart` or `docs: clarify provider failover billing`. Separate mechanical formatting from behavioral changes where practical. Documentation improvements can be grouped by document or topic, with validation and evidence updates committed alongside the claims they support.

Do not rewrite published history or force-push shared branches. Preserve user changes already present in the working tree, and do not commit build artifacts, credentials, or temporary reports. Maintainers may squash or reorganize commits during merge, but the final history must remain understandable.