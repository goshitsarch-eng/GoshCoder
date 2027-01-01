# Contribute to GoshCoder

Build with the [pinned SDK](INSTALL.md). Record the revision and local changes before reproducing the problem. Use a disposable Git repository for mission tests. Add a failing regression case, make the smallest coherent correction and rerun the focused case plus `make local-acceptance`.

Keep workflow transitions in `src/journal.fn` and `src/main.fn`. Interactive and unattended commands must use the same state and evidence checks. Keep OS-specific functions narrow and exercise them directly under `tests/probes`. Use `foundationc format --write FILE` on changed Foundation files and check the result with `make check`.

Update the relevant guide and include reproducible commands, results, affected platforms and remaining limitations in the review. Do not include account credentials, private transcripts, build artifacts or generated packages. See the [test guide](VERIFICATION.md) and [security policy](SECURITY.md).
