# Security review

The wizard edits simple policies before setup. Keep the workspace private, including drafts and previous policies. If interrupted during replacement, check for a missing policy directory and inspect the saved `gosh-draft-*.previous` before restoring it as `policy`. Never enter credentials in model or objective fields.

**Development use only.** Use a fresh trusted bare clone, private policy files and non-sensitive test data. Restrict the whole working directory to its owner. Do not run with elevated privileges.

The operator must inspect every context path before approval. Selected contents enter transcripts and may reach configured model servers. The controller checks for identical commands, model names or binary digests across relevant roles. Different identifiers cannot prove independent operators. Worktree checks are point-in-time checks. Keep other Git writers out of the disposable clone throughout a mission.

## Enforced in the tested path

- The controller locks the repository directory, sets umask 077, detaches stdin, clears inherited command environments and disables Git hooks and replacement objects. No push command is exposed.
- macOS uses deny-by-default sandbox-exec profiles. Debian ARM64 uses bubblewrap with isolated namespaces, no inherited network, a read-only root, selected system libraries, required tools and one input mount. Inputs are separate files. The Coder only returns a proposed replacement. The engine supplies the Advisor with the original, replacement, plan and test evidence. Programs cannot select their own commands or role.
- The controller charges a request before execution. It checks policy identity, source, evidence, verdict and target. A direct local ref update requires the expected previous commit. Changing the candidate invalidates approval.
- Negative tests cover denied sibling and state access, policy writes, unauthorized Git invocation, untrusted terminal escapes, budget exhaustion, stale approval and protected target divergence.

## Release blockers

| Area | Remaining exposure |
|---|---|
| Host trust | A process with the operator's full account access can edit the ledger and invoke the CLI. Hashes detect corruption, not hostile replacement. The engine trusts repository configuration, executable dependencies and the policy directory. No hardened privileged service exists. |
| Local providers | The operator must trust loopback endpoints. The controller cannot prove they are local inference, independent models or unmetered. A malicious server runs outside the child sandbox. |
| Billing | Reservations enforce configured amounts. Headers and reported provider identity depend on the server. Operator receipts cannot prove invoice accuracy. No metered failover is authorized. |
| Data | Context, reports and replies are plaintext. No secret scanner, key store or safe transcript export. Keep secrets out of all inputs. |
| Process limits | Deadlines bound normal calls. Cancellation is cooperative at operation boundaries. The Bash profile permits forks and system runtime reads. No tested memory, process-count or disk quota. |
| Durability | Atomic replacement and hash replay have process-interruption coverage. Power loss, file synchronization, disk exhaustion and concurrent hostile filesystem edits need further work. |
| Portability | Debian ARM64 depends on bubblewrap, user namespaces and the tested library layout. System library trees are readable. No Windows backend or Linux x86 validation. |

Treat a stale policy, invalid journal or divergent branch as an operator incident. Preserve the directory. Never edit hashes, reset the target or delete records to resume.

The compiler adapter trusts a locally installed native compiler after checking its configured digest. Protect that installation from replacement. The engine supplies the check-only command, disables candidate execution and does not grant access to other project files. The compiler can still consume resources or echo source in diagnostics.

## Subscription test boundary

The test-only adapter in tests/live/fixture.py is outside the shipping executable. The installed vendor clients run in disposable directories with existing account sign-in and vendor controls. Experiments with a separate macOS sandbox prevented client initialization or sign-in. No general client profile from those experiments is enabled. Vendor plan mode and read-only settings alone do not prove confinement. The fixture validates its synthetic inputs and accepts no project path. It reports the requested route, not a cryptographically verified identity of the remote model. Do not generalize it to user repositories without an independently enforced client boundary.
