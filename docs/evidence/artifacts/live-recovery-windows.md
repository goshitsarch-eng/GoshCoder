# Recovery of the first production failure of 3.x

2026-12-21, native Windows 11. Agents signed in on this computer: Coder Muse
Code, Advisor Claude Code, Engineering Lead Codex. No metered spending.

## Set-up

An isolated copy of the failing mission: its record and its journal of 154
events, whose checksums were recomputed, and its workspace with every
uncommitted file. Credentials, addresses, Git remotes and the live paths were
removed. The mission had one open assignment, for an inherited blocking audit
finding: 41 Coder turns, no Advisor review, five failed verifications, seven
Lead decisions and a human request (#85). The live workspace was watched
during the runs, and a change in it would have stopped them.

## Released 3.0.1

| Input | Result |
| --- | --- |
| The recorded tool calls, replayed through the 3.0.1 tracker | One failure held the verification up: a throwaway probe, 32nd newest of 40 checks. The report showed 16 |
| `mission decide 85 approve` | Dispatches the Coder |
| The scenario of `tests/mission_e2e.rs`, same stand-in agents | 11 Coder turns, 0 reviews, 8 Lead decisions, a human request |

## Corrected build

| Step | Result |
| --- | --- |
| `mission status` | Names the probe that held verification #41 up, read from the 3.0.1 record |
| `mission decide 85 approve` | Dispatches a diagnostic Advisor review of the unchanged candidate, no Coder turn |
| Diagnostic review | Sets the probe aside with a reason; one blocking finding: the change was never built with the compiler that ships it. Nothing approved |
| Process tree killed during the next Coder turn (the host was short of memory) | The same dispatch resumed; uncommitted work intact |
| Coder turn 42 | Builds with that compiler, replaces the part the review questioned, claims completion |
| Verification #117 | Failed, with three exact reasons |
| Coder turn 43 | Runs those checks again properly; no file changed |
| Verification #119 | Passed |
| Completion review, round 1 | `proceed` |
| Checkpoint | One local commit with the 8 files of the assignment; the audit finding resolved |
| Parent mission | Resumed with its next roadmap assignment: a blocking finding in round 1, corrected, verified, approved in round 2, second local checkpoint |
| The scenario of `tests/mission_e2e.rs` | 3 Coder turns, 2 reviews, 1 Lead decision, 1 checkpoint, no human request |

A second copy was set back to the record from just before the Lead turned to
the human. Asked again by the corrected build, the live Lead chose
`advisor-review`, and the controller dispatched the diagnostic review with no
Coder turn. That copy was stopped there.

## Repeated after the evidence and requirement fixes

2026-12-22, on fresh copies of the same record and workspace, with the Windows
archive that continuous integration built from commit bb10446 (source of
5e55edc). The same agents; no metered spending. The live workspace, its record
and the installed binary had the same checksums before and after.

First copy:

| Step | Result |
| --- | --- |
| `mission decide 85 approve` | Dispatches the diagnostic review, no Coder turn |
| Diagnostic review | Sets the probe aside; one blocking finding |
| The Coder's revision, interrupted twice | Microsoft Defender quarantined the first, locally built binary while it ran, and the process was ended again when the host was short of memory. The same dispatch resumed both times |
| Two failed verifications with the same single reason on unchanged files | To the live Lead at once, which chooses `advisor-review`; dispatched with no Coder turn; the review sets the obsolete check aside |
| Verification and completion review | Passed, `proceed`, on the same digest |
| Checkpoint | **Not made.** The interrupted turns had changed files, and what an unfinished turn changed cannot be told apart from the owner's edits. One clean-up assignment reduced the flagged files from four to two but did not clear them. This ownership rule is older than 3.0.2 |

Second copy:

| Step | Result |
| --- | --- |
| Diagnostic review | Sets the probe aside; no blocking finding this time |
| The Coder's verification turn, interrupted once before it changed a file (short of memory) | The same dispatch resumed |
| Verification and completion review | Passed, `proceed`, on the same digest |
| Checkpoint | Refused by Git: the copy had no author identity, an omission in the set-up. Work preserved, next roadmap assignment dispatched. The identity was then added |
| Next roadmap assignment | One Coder turn, verified, approved in round 1 |
| Checkpoint | One local commit with the files of both assignments |

No pass was withdrawn as outdated and no roadmap change was referred in either
copy, as nothing of the kind happened: the new checks did not get in the way of
ordinary work.

## Limits

One mission, one machine, a few runs. What the models write is not reproducible.
The corrected binary was rebuilt during the work; the later builds differ in
how disputes about a diagnosis are bounded and in when a check counts as not
started. The final build ran the parent mission's correction, its approval and
its checkpoint, and repeated `mission status` and `mission decide 85 approve`
on a fresh copy of the record with the results above. The live mission
itself was not touched.
