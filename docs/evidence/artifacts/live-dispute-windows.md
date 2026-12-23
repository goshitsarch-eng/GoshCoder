# Technical disputes settled by the live Engineering Lead

2026-12-21, native Windows 11, GoshCoder 3.0.2 (unreleased), release build.
Coder Muse Code, Advisor Claude Code, Engineering Lead Codex. No metered
spending.

## Set-up

A small Python library with one roadmap phase to do (typed access to INI
values), `python -m unittest discover -s tests` as the managed verification,
and an objective that allows the standard library only. Real agents that agree
produce no dispute, so **one thing was planted**: the first Advisor review
came from a stand-in program and held a blocking finding that contradicts the
written requirements. The process then ended, and a new one went on with the
three real agents. The Coder's answer, the dispute, the ruling, the work after
it and every later review are theirs.

## Runs

| | A: the finding demands a third-party package | B: the finding demands that a required spelling be rejected |
| --- | --- | --- |
| Revision rounds before the Lead | 1 | 1 |
| Coder | Disagrees, citing the requirements and what it tried | Complies, and edits the roadmap to match |
| Advisor (live) | - | Second objection: the first finding was wrong, and the requirement must be restored |
| Dispute | Coder disagrees with the review | Revision rounds exhausted |
| Lead's decision | `continue`: the finding is overruled, no concrete defect was named | `resolve-dispute`: the requirement stands; eight directives; the Advisor verifies |
| What the engine did | Marked the finding overruled; the files were unchanged since verification passed, so it made the checkpoint | Dispatched the Coder with the directives, verified again, dispatched the Advisor's check of the decision (`proceed`), made the checkpoint |
| Result | Mission completed, 92 tests pass, package not added | Mission completed, 104 tests pass, requirement and roadmap restored |
| Disputes / settled without the human / human requests | 1 / 1 / 0 | 1 / 1 / 0 |

## After the requirement fix

2026-12-22, commit 5e55edc. In run B the Coder had followed a wrong review and
reworded the roadmap to match. The same library, phase, agents and planted
finding again, with one revision round:

| | C: the finding of run B |
| --- | --- |
| Coder | Disagrees in its first answer: quotes the roadmap line, says the finding could only be met by rewording it, and changes nothing |
| Dispute | Coder disagrees with the review |
| Lead's decision | `continue`: the finding is overruled, because the roadmap requires both spellings |
| What the engine did | The files were the ones that had passed verification, so it made the checkpoint |
| Result | Mission completed, 100 tests pass; the only change to the roadmap is its three ticked items |
| Disputes / settled without the human / human requests | 1 / 1 / 0 |

Because the Coder disagreed, the engine's own check for a reworded roadmap was
not reached in this run. It is covered by the automated tests, among them
`a_roadmap_reworded_to_suit_a_review_is_settled_by_the_lead` with the real
binary and scripted agents.

## Runs without a dispute

- The finding of run B with the default two revision rounds: the Coder
  complied, the live Advisor withdrew the finding, the Coder restored the
  requirement and the third review approved. The Lead was not needed.
- The recovered mission of [live-recovery](live-recovery-windows.md) with one
  revision round: its Advisor approved the first revision.

## Limits

The disagreements started from a planted review; none arose by itself. One run
of each, with one set of agents; that the Coder disagreed in run C and complied
in run B is one observation each, not a measured rate. Disputes opened by an Advisor's escalation, by
an authorization concern or by the same objection coming back were not run live;
the automated tests cover them. Before the requirement fix, in both runs that
let it, the Coder followed a review that contradicted the written requirement
instead of disputing it.
