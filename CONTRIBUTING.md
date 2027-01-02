# Contribute to GoshCoder

## Development setup

Build with the [pinned SDK](INSTALL.md#build-from-source). Record the revision and local changes before reproducing a problem. Use `foundationc format --write FILE` on changed Foundation files and check the result with `make check`.

## Tests

Use a disposable Git repository for mission tests. Add a failing regression case, make the smallest coherent correction and rerun the focused case plus `make local-acceptance` on Debian 13. See the [test guide](VERIFICATION.md). Use offline fixtures for ordinary tests.

## Documentation

Update the [guide](docs/guide.md) for user workflows, the [reference](docs/reference.md) for command changes and the [release notes](CHANGELOG.md) for upgrade guidance. Run `goshdocs check` and verify links in the extracted manual with `python3 tests/package.py`.

## Review

Keep workflow transitions in `src/journal.fn` and `src/main.fn`. Interactive and unattended commands must use the same state and evidence checks. Keep OS-specific functions narrow and exercise them under `tests/probes`.

Include reproducible commands, results, affected platforms and remaining limitations in the review. Exclude account credentials, private transcripts, build artifacts and generated packages. Follow the [security policy](SECURITY.md).
