# Engineering record

| Checkpoint | Evidence |
|---|---|
| 089faa7 | Historical file, test, structure and catalog indexes |
| 2c561f6 | Compiler and platform probes |
| 81a6b2c | Local mission setup and checked replay |
| 8fb67e0, c008839 | Offline roles, verification, local integration and negative tests |
| 6581a06, 736adc4 | Loopback protocol adapters and terminal dashboard |
| 6f43cb9, 62c2c55 | Recovery, caps, archival, package visibility and limited import |
| 1acfe33, b8c3b4e | Build comparison and pinned native executable adapter |
| 54cce1f, e79dec3 | Paired workers, combined evidence, status JSON and transcripts |
| 39e214a, 5bf364c | Optional arbitration and explicit rejection test |
| d3bf2e0 | Pinned compiler gate and real diagnostic recovery |
| ff344ac, 5e350f8, b0fbbea | Live subscription fixture, strict model matching, token usage and automatic terminal refresh |
| 178ac2d | Offline adapter boundary tests and repeated mission soak |
| 82fcea2, b960b63, 1f01b2a | Explicit terminal shutdown, killed-controller recovery and idle CPU and memory probes |
| f306bdb, 7560d59 | Integrated both histories, corrected stop, unknown command and merge exit behavior |
| cab6e1a, 50a2cb2, c2682fb | Nested scopes, pinned references, historical audit and verifier separation |
| 535c39e | Evidence replay, checkpoint revalidation and report freshness |
| 96d0ec3 | Interactive dashboard, command menu and local policy wizard tested on macOS ARM64 |
| bb241b0, f47d20a | Compact navigation, scrolling, wizard validation and terminal tour |
| 1da5a48, 3b2a40a, f8a8bf2, 4e2136c | Compact prompts, Git fixture reliability, private ARM64 packages, worker checks and terminal restoration |

**Current.** Partial implementation through platform testing. b5ee519 added provider formats, catalog resolution, spend reservations, live rejection recovery and Debian ARM64 isolation. 5a7830d added warnings and terminal reconciliation. The verified scope is one or two local assignments with bounded revisions. [Parity](FEATURE-PARITY.md) and [verification](VERIFICATION.md) define the evidence. No release candidate.

**Next.** Complete the manual source and standards audit. Expand nested file assignments to a scoped project manifest with a sandboxed build tree. Extend structured findings, arbitration, explicit plan revisions and independent reviewer identity. Test streamed cancellation, upstream cost enforcement and authorized provider switching before accepting live credentials. Finish session inspection, configuration migration, long-running tests and independent security review.

**Release gates.** Resolve the [security blockers](SECURITY-REVIEW.md), exercise real subscriptions and live providers with an explicit spend policy, demonstrate equivalent enforcement on each target, resolve the Debian allocator diagnostic, then verify GoshCI enrollment, signing, install and upgrade. Publication requires separate authorization.
