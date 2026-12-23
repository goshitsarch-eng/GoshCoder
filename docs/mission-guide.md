# GoshCoder mission guide

This guide explains how GoshCoder 3.0 runs unattended engineering work with
three AI roles and a deterministic Rust engine. It covers the team, the
mission lifecycle, configuration, operation, recovery, and the migration from
GoshCoder 2.3.x and 2.4.x. For installation and everyday interactive use, read
the [user guide](guide.md) first. The [reference](reference.md) has the exact
configuration schema and command surface.

## What a mission is

A mission is one engineering objective the project owner authorizes, kept in a
durable record with a permanent identity that never depends on any provider
session. GoshCoder breaks the objective into assignments, dispatches them to
the Coder, has the Advisor review completed work, settles disputes through the
Engineering Lead, verifies claims itself, checkpoints verified work in Git when
allowed, rotates provider sessions as contexts fill, recovers from provider
failures, and asks the human only for decisions that genuinely need a human.

Every scheduling and lifecycle decision is made by Rust code from the recorded
facts. Models give structured recommendations; they never run the lifecycle.

## The three roles

| Role | Does | Must |
| --- | --- | --- |
| Coder | Implements, tests, documents, fixes, and reports completion or blockage | Follow the brief and report honestly with the markers described below |
| Advisor | Reviews completed assignments and audits the workspace independently | Be a different model from the Coder |
| Engineering Lead | Settles disputes, directs recovery, decides when the engine is stuck | Be a different model from the Coder |

There is no fourth AI role. The Lead is the dispute-resolution authority as
well as the senior technical decision maker. Audits, specialist work, and
hardening are ordinary assignments given to the Coder and reviewed by the
Advisor.

The Advisor answers with one of: proceed, revise, escalate, authorization
concern, or unavailable, plus findings with a severity and whether each one
blocks. The Lead answers with one action, and the engine carries it out:

| Action | What happens next |
| --- | --- |
| `corrective-work`, `alternative`, `continue`, `resolve-dispute`, `gather-evidence` | The Coder works as directed |
| `advisor-review` | The Advisor reviews the unchanged candidate, with no Coder turn first |
| `repeat-verification` | The unchanged candidate is verified again |
| `recover` | The Coder goes on in a fresh session |
| `request-human` | You are asked, for something only you can authorize |
| `stop` | The mission ends as failed |

A review the Lead asks for is a diagnosis. It may look at work whose
verification failed or never ran, and it can find defects. It approves and
commits nothing: verification still has to pass, and the review after it still
has to approve.

Taking the same step on the same files and evidence gives the same result, so
the engine does not repeat it. It takes the next step not yet taken
(independent review, fresh verification, a fresh session) and asks you when
none is left.

### Coder markers

The Coder reports with plain markers in its final message:

| Marker | Meaning |
| --- | --- |
| `<promise>COMPLETE</promise>` | The assignment is complete and ready for verification and review |
| `<promise>BLOCKED</promise>` | The Coder cannot proceed and says why |
| `<disagree>…</disagree>` | The Coder disagrees with a review finding and states its position, which opens a dispute for the Lead |
| `<phase-complete>id</phase-complete>` | A roadmap phase is complete |

A completion claim is never trusted on its own. Verification runs first; the
Advisor reviews the verified result afterwards.

## Lifecycle

A mission is in exactly one phase:

| Phase | Meaning |
| --- | --- |
| Working | The Coder has an assignment |
| Verifying | GoshCoder runs the configured verification commands under its own monitoring |
| Reviewing | The Advisor reviews a verified completion claim or performs an audit |
| Resolving dispute | The Lead settles a disagreement between the Coder and the Advisor |
| Recovering | A provider or process failure is being recovered from |
| Awaiting human | A genuine authorization decision is outstanding |
| Completed, Failed, Abandoned | Terminal phases |

Transitions are deterministic. Verification precedes review. A review that
returns revise sends the Coder back with the blocking findings. The same
blocking finding repeated, exhausted revision rounds, an Advisor escalation, a
Coder disagreement, or a roadmap reworded to suit a review opens a dispute, and
the Lead settles it. The Lead's
decision is carried out as corrective work and then verified and reviewed
again when the settings say so.

### Temporary assignments

Audits, Lead-directed corrective work, and checkpoint remediation are
temporary assignments. When one finishes, the mission returns to the parent
assignment it interrupted. A temporary assignment never replaces the parent
mission, which was one of the production failures 3.0 was built to remove.

### The work loop and roadmaps

Each assignment is a bounded work loop: Coder turns run until the Coder claims
completion or blockage, or until a bound is reached, at which point the Lead
is asked rather than the loop spinning. When the mission has an authorized
roadmap, finishing one phase moves to the next pending phase without asking
anyone, within the scope policy.

### Requirements and reviews

The authorized roadmap documents are the requirements, and they outrank the
Advisor's judgment. The Coder may mark progress in them. When it rewords one in
answer to a review, the engine keeps the authorized text in force and asks the
Lead, who sees both:

- `resolve-dispute`, or any decision that directs work: the requirement stands
  and the Coder puts the text back.
- `continue`: the new wording means the same and is accepted. Nothing else is
  approved by it.
- `request-human`: the requirement itself would change, which only you can
  authorize.

Until then the assignment cannot finish. A rewording made before any review is
listed for the Advisor. Edits you make to the documents between Coder turns are
yours and are taken as the new text.

### Verification

Set `verification.commands` to the commands GoshCoder should run itself (for
example `cargo test`). They run as monitored background jobs with honest
statuses: running, completed, failed, cancelled, timed out, or unverifiable.
A job that was running when the process stopped is rerun under fresh
monitoring; nothing is assumed to have passed. Without configured commands,
the Coder's own foreground runs are the evidence, and `verification.required`
still demands that evidence before an assignment completes.

Evidence is about the files it was made on. When they change afterwards,
during a review, while the mission is paused or right before the checkpoint,
the pass no longer counts: the files as they are now are verified again, and
reviewed again unless they are the ones the Advisor approved. Notes under
`.ralph/`, files Git ignores, and committing do not count as changes. If the
files keep changing, the Lead is asked what is writing to them. The workspace
has to be a Git repository for this; see the
[limitations](limitations/index.md#missions).

### Git

Git mode is `manual` (the team never runs Git), `local-checkpoints` (verified
work is committed locally after each assignment), or `verified-publish`
(verified work is committed the same way, and `goshcoder git publish` sends it
to an explicitly authorized remote and branch when you ask). Checkpoints only include paths the team changed, scan diffs for
secrets, and never force-push. Publication requires an authorization recorded
with `goshcoder git authorize`, and publishes only a verified checkpoint that
the Advisor approved when each assignment is reviewed.

Files you save in the workspace while a mission runs count as the team's
work. Pause the mission and commit your own edits first to keep them apart.

### Budgets and limits

The mission's budget is the one the human set: an optional total metered spend
and optional per-role call and spend limits. Subscription and coding-agent
logins are never metered, and a role may not incur metered charges unless its
`meteredAllowed` is true: a model billed per token is refused before it is
called. Raising a budget in `team.json` reaches the mission under way. The Lead cannot raise budgets. Reaching a budget
pauses the mission safely and reports it. A `maxSpendUsd` of `0` authorizes
no metered spending: a model marked `meteredAllowed` is refused (its role
moves to an unmetered fallback when one is configured, otherwise the mission
asks you), while a team on subscriptions or coding-agent logins runs under it
without a limit. No `maxSpendUsd` at all means no metered limit; the
validator warns when a role may incur charges without one.

Bounds on autonomous behavior (Coder turns per assignment, idle turns,
verification failures, identical recovery attempts, dispatch retries) are
settings, not budgets. Reaching one asks the Lead. An assignment the Lead has
decided on eight times is brought to you instead.

### Human escalation

The human is asked only for scope expansion beyond the authorization, spending
beyond the budget, external or destructive actions, credentials, infrastructure
the team cannot touch, and failures the engine cannot recover from. Each
request says what the team already tried. Answer with `/mission decide`.
Ordinary engineering decisions never reach the human.

### Why verification did not pass

`goshcoder mission status` lists every reason under the last verification:

```text
  Last verification: #41 failed
    held up by `sh probe.sh`: FAILED on its last run, before the last 12 file change(s), and has not passed since
```

A check that failed and has not passed since holds the work up, even when
every other check passes. It clears when it passes. When it failed before the
last file changes, or the shell could not run its command line at all, a
diagnostic review can also set it aside with a stated reason, which the status
then shows. A check that fails on the files as they are now has to pass.

### Recover a stuck mission

For a mission that 3.0.0 or 3.0.1 left waiting for you, such as one whose Lead
asked for a review it could not start. The mission, its uncommitted work and
its history are kept; do not start it again and do not run `mission migrate`.

1. End the GoshCoder session that has the mission open.
2. Copy the directory `~/.goshcoder/agent/missions` somewhere safe.
3. [Install the new version](../README.md#prebuilt-installers), and check it
   with `goshcoder --version`.
4. In the workspace, run `goshcoder mission status`. It names what holds
   verification up and the request that waits for you.
5. Answer the request, for example `goshcoder mission decide 85 approve`. For
   a request about unavailable infrastructure or credentials this authorizes
   nothing new: the review or dispatch that could not happen is what happens
   next.
6. Open `goshcoder` in the workspace, or use `goshcoder mission run`.

To go back, end the session, install the earlier version, and restore the
copied directory. Without the copy, 3.0.1 warns that the record is unreadable
and reports no mission once a diagnostic review has been dispatched. The
mission is not lost, so do not start another one over it: install 3.0.2 again
or restore the copy.

## Configure the team

Run the wizard:

```sh
goshcoder setup
```

![Step 4 of 9: mission authorization with the scope policy, roadmap files, workspace boundaries and exclusions](screenshots/wizard-step4-authorization.png)

![Step 7 of 9: review and audits, with the managed verification command](screenshots/wizard-step7-review-audits.png)

![Step 9 of 9: review and save, showing the three roles, the validation result and the destination file](screenshots/wizard-step9-review.png)

Its nine steps are the Coder, the Advisor, the Engineering Lead, mission
authorization, budgets, Git permissions, review and audits, fallbacks, and
review and save. Press `a` for the advanced bounds. The wizard writes
`~/.goshcoder/agent/team.json`; a trusted project may add
`.goshcoder/team.json` with its own roles and preferences, but a project never
widens budgets, Git permissions, or billing authorization. It changes only the
settings it names, and applies in every directory of the project. Inside a session,
`/setup` opens the same wizard.

Pick the Coder from an installed coding agent (Claude Code, Codex, Muse Code,
and the others `goshcoder providers` lists) or any configured API provider.
The Advisor and the Lead must be different models from the Coder; the wizard
refuses to save otherwise.

### Fallbacks

Each role may list authorized fallback models. A fallback replaces a role
whose model is confirmed unavailable or exhausted; it never adds a role, and
the independence rule still applies. Temporary rate limits are waited out with
bounded backoff before any fallback is used. Nothing selects an expensive
provider or a new billing method on its own.

## Run a mission

Start one from the workspace root:

```sh
goshcoder mission start --objective "Implement the parser phase of ROADMAP.md" \
  --roadmap ROADMAP.md --policy approved-roadmap-progression \
  --git local-checkpoints --budget 25
```

On Windows PowerShell enter the command on one line. Then open GoshCoder in
the same workspace and the mission runs in the fullscreen session, with the
sidebar showing the three roles, the phase, the current assignment,
verification jobs, checkpoints, and provider usage. To run without a terminal:

```sh
goshcoder mission run --max-turns 200
```

The headless run ends when the mission completes, fails, is paused, needs the
human, or hits the turn or minute limit you gave it. Restart it at any time
with the same command; the mission is where the record says it is.

### Operate

| Command | Effect |
| --- | --- |
| `goshcoder mission status` or `/mission status` | Team, phase, assignment, progress, findings, accounting |
| `/mission pause [note]` | Hold the mission; in-flight work stops and nothing is lost |
| `/mission resume` | Continue |
| `/mission decide <id> <approve\|deny\|direct\|abandon> [--note …]` | Answer an outstanding human request |
| `/mission abandon [note]` | End the mission without completing it |
| `/mission log [count]` | The most recent journal events, with the full Advisor and Lead texts |
| `/mission archive` | Move a finished mission to the archive |
| `goshcoder mission team` | The configured roles |

While a mission is running it owns the Coder's session. Typing a prompt is
refused with a notice, and so are the commands that would change or replace
that session. Esc pauses the mission, and you can take over.

One GoshCoder process runs a mission at a time. The commands above also work
from another terminal: they are passed to the process that runs the mission,
which acts on them within a second or two. A second `mission run` is refused.

## Recovery

The mission record (`mission.json`) and its append-only journal
(`events.jsonl`) live under `~/.goshcoder/agent/missions/<workspace key>/`.
Writes are atomic with a previous-version fallback, and a torn journal line is
quarantined on load rather than losing the record. On restart, GoshCoder
re-dispatches the work that was in flight, bounded to three restarts per
dispatch, reruns verification that was running, and never counts Coder
transcript messages twice.

Provider failures are classified deterministically (authentication, revoked
authorization, unsupported model, metered budget exhaustion, model quota,
subscription exhaustion, temporary rate limit, outage, network, unknown). A
transient failure is retried with backoff; a confirmed exhaustion switches to
the next authorized fallback; repeated identical recovery attempts ask the
Lead instead of spinning.

## Migrate from 2.3.x and 2.4.x

```sh
goshcoder mission migrate
goshcoder mission migrate --apply
```

The preview maps the 2.x executor, advisor, and arbitrator to the Coder,
Advisor, and Lead, shows every conflict between `auto.json` profiles and
`advisor.json`, and shows the budgets it will carry over. Applying writes
`team.json` (keeping a backup of any existing file) and, when the workspace
has a 2.x state file, converts it into a mission: the full objective (never
the truncated copy), the roadmap, the authorization, unresolved blocking
findings as the first corrective assignment, the accounting, the inherited
iteration count, sessions, jobs, and Git state. Obsolete fields are archived
inside the records so nothing is lost. The 2.x files are not modified or
deleted; 2.4.3 stays available as the rollback.

`--legacy-state <file>` migrates from a copy of a state file, which is how
production state is tested on an isolated copy before touching the live one.

## Limitations

- Model quality decides the quality of reviews and decisions; the engine makes
  the process deterministic, not the judgment.
- Verification is only as good as the configured commands. Without them, the
  Coder's own runs are the evidence.
- Coding agents have their own permission and sandbox behavior; GoshCoder
  cannot grant them more than their sign-in allows.
- The interactive advisor configured in `advisor.json` stays out of mission
  turns; it reviews only the work you do yourself in a session.
