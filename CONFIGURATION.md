# First project mission

Run these commands from a Git checkout on Linux. Only committed source is copied. Existing remotes, staged changes and untracked files stay in the original checkout. Use an absolute path to the installed executable or put it on PATH.

For an interactive start, run `goshcoder` and press **Enter** to open [guided setup](docs/guide.md#guided-setup). The commands below show how to create a workspace from a script or a branch other than HEAD.

## Configure the team and scope

This example assumes a Python repository on branch `trunk` with `shapes.py` defining `area(width, height)` and a failing `check.py`. It uses two locally served Qwen2.5-Coder-Instruct models, 3B for planning and review and 1.5B for implementation. Configure your servers to advertise these exact aliases or substitute their actual IDs and ports. Use only trusted, unmetered local endpoints.

```sh
parent=$(mktemp -d)
space="$parent/mission.git"
goshcoder mission "$space" trunk \
  'Repair the multiplication bug in shapes.py. Keep the same function signature. Write a new README.md explaining the correct area formula and an example using width 4 and height 3. One task.' \
  'python3 check.py && grep -i area README.md && grep -q 12 README.md && python3 -c "from shapes import area; assert area(0,2)==0 and area(5,4)==20"' \
  '@openai-local qwen-coder-3 18152' '@openai-local qwen-coder-1.5 18151' \
  shapes.py README.md
cd "$space"
printf '%s\n' 'lead @openai-local qwen-coder-3' 'coder @openai-local qwen-coder-1.5' > policy/models
printf '10\n' > policy/requests
touch policy/structured policy/single-task
goshcoder team
goshcoder doctor
```

Start from the main checkout or a linked Git worktree. Supply the literal local branch name, for example `'topic/売上+tax'`, or `HEAD` to take the current committed revision, including a detached HEAD. Tags and revision expressions are excluded. The private repository uses the source object format, SHA-1 or SHA-256. Replace the objective with `@/absolute/path` to read a file or `-` to read standard input.

Use a new absolute workspace path with an existing parent outside **all** worktrees of the source repository. Use the physical path without symlinks or `..` components. Keep the original checkout at its recorded location through export.

The last arguments are exact writable paths. New paths are allowed. Prefix a path with `-` to permit its deletion, for example `-old.txt`. Authorize both the old and new name for a rename. Keep acceptance checks outside the writable set whenever possible.

## Choose how often the Lead reviews work

Run `goshcoder profile balanced` in the private project workspace before setup to choose a preset. The Lead handles the extra reviews unless you have selected a separate reviewer. Every preset requires a fresh review of the final result.

| Profile | Corrections per assignment | Dispute calls per mission | Additional review |
| --- | ---: | ---: | --- |
| `economy` | 2 | 1 | None |
| `balanced` | 6 | 6 | Every third assignment |
| `quality` | 8 | 12 | Every assignment |
| `sustained` | 5 | 24 | Every tenth assignment |

Use `goshcoder profile custom` to remove a preset. Individual settings take precedence and survive profile changes. Without a preset or overrides, the controller requires a final review, allows up to six correction rounds including interrupted attempts and uses the overall budget to limit dispute calls. Explicit correction limits count feedback rounds separately from transport retries and lookups. Repeated identical failures can stop earlier. A zero limit stops the mission when that kind of intervention is needed.

A review at a milestone can request changes before the next assignment. It cannot approve integration. Extra reviews consume ordinary requests and any Lead or reviewer allocation. For example, three assignments need at least five requests in economy mode and seven in quality mode. A final assignment receives one final review in either case, unless the reviewer requests more work or evidence. No profile increases the financial or request budget.

## Inspect and approve

Read the generated files in `policy/` before setup. They specify the objective, verification command, routes, source repository and branch. The default request cap is 24 and the deadline is 14,400 seconds from setup. Review [model and financial controls](PROVIDERS.md) before using any paid account.

| Policy file | Meaning |
| --- | --- |
| `files` | One authorized path per line. A leading minus permits removal. |
| `file` | First path without the removal marker. Keep it consistent with `files`. |
| `context` | Optional read-only paths from the original revision, one per line. Root AGENTS.md is included when eligible. |
| `verify` | Operator-supplied Bash program executed at the repository root in an isolated snapshot. Use explicit failure checks. |
| `library` | Up to 32 exact original paths for [Coder lookups](docs/discovery.md). Requires an unconstrained reply format. |
| `final` | Second mandatory Bash check on the original snapshot and the last candidate of the plan. |
| `confirm` | Optional extra Bash check the reviewer can request once per candidate. |
| `check-timeout` | Per-check deadline in seconds, 1 to 3600. Default 120. |
| `revisions`, `arbitrations` | Optional integer correction limit per assignment (0 to 100) and dispute call limit per mission (0 to 1000). |
| `review-every` | Number of assignments between reviews (1 to 256). Use 0 for final review only. |
| `decisions` | Require structured arbitration from an operator-defined program. Built-in project model routes already require it. |
| `resolve-first` | Require a Coder objection and structured decision before edits. See [conflict handling](VERIFICATION.md#resolving-conflicting-instructions-before-edits). |
| `splice` | Make one exact replacement in a single existing file. Preserves surrounding source. |
| `criteria` | Additional named requirements checked separately on the baseline and final tree. |
| `inference` | Optional per-role HTTP request bytes, output tokens and timeout. A trailing `stream` opts into Chat Completions streaming for that role. See [provider controls](PROVIDERS.md). |
| `local-timeout`, `stream`, `standby` | Local call deadline, Chat Completions streaming and replica selection. See [provider controls](PROVIDERS.md). |
| `single-task` | Presence groups the Lead’s plan into one assignment. Use this when only a combined change can pass the check. Corrections and review still run. |
| `structured` | Presence requests strict JSON Schema output from a compatible local Chat Completions Coder. The initial reply must include every scoped file. A [focused repair](PROVIDERS.md) can narrow one subsequent reply at a time. Omit it for other servers. |
| `deadline` | Elapsed seconds allowed at controller boundaries. A running child can finish after the deadline. |
| `lead`, `coder` | Required role routes. |
| `advisor`, `arbitrator` | Optional additional routes. Absent files reuse the Lead. |
| `lead-fallback` | Empty file authorizing a Lead decision if the separately configured Arbitrator reports a temporary outage. |
| `requests`, `caps`, `tokens`, `finance`, `models` | Request limits, transport controls, financial reservations and model pins. |

Add read-only dependencies before setup, for example `goshcoder discover attach check.py`. Only include content the models may receive. A verifier can read the entire committed snapshot. Its output also goes to models.

```sh
goshcoder setup
goshcoder step
goshcoder plan
```

The first step runs the baseline and calls the Lead. Review the original objective, task list, required check, baseline result and limits. Authorization covers implementation, checking, review, corrections and local integration into the private workspace.

```sh
goshcoder authorize
goshcoder run
goshcoder status --json
goshcoder diff
goshcoder review
```

A working proposal must pass the check and receive an exact approval. The controller can issue corrections without your intervention. A failed baseline is evidence of an existing problem. It never exempts the final candidate from passing.

## Resume an interrupted project

Run `goshcoder resume` from the same private workspace. When a required project check was interrupted, the controller checks the same candidate again under a new event number. It keeps the prior logs and uses no implementation request for this retry. After two retries on the same candidate a further interruption stops the mission.

An interrupted structured arbitration retains the original disputed inputs. The controller reserves a new request before retrying an unpublished decision. After publication the decision and matching model response must still agree with the journal before the Coder can use them.

## Change the objective

Stop at a controller boundary. If a worker is running, request `goshcoder pause` first and wait until it stops. In phases `planned`, `authorized`, `milestone`, `revision`, `verified` or `review-pending`, add a requirement like this.

```sh
goshcoder amend 'Include an example for zero width.'
goshcoder step
goshcoder plan
```

If you paused, use `goshcoder resume` in place of `step`. A stop at the new authorization boundary returns 7. Review the revised plan and use `authorize` and `run` again. The original objective and prior amendments stay visible. Completed provisional tasks and charges remain. An unaccepted candidate can be replaced. Changing the goal never grants new commands, paths, roles or spending authority.

## Compare checks with the original

Read the `comparison` field in `goshcoder verify`. Each required check compares its own exit code and exact captured output with the corresponding baseline. A failure after a pass is new. An identical failure is marked `same-failure`. A different exit or different output is marked `changed-failure`. This can include timestamps or other incidental differences. A pass after failure is marked `passed-after-failure`. A confirmation is an additional check without a baseline.

To distinguish failures within one command, print a stable line such as `GOSH_FAIL invoices.rounding` per failed case. The controller compares `GOSH_FAIL ` and pytest `FAILED ` lines exactly. It ignores unittest summaries starting with `FAILED (` and treats `FAIL: ` and `ERROR: ` for the same test description as one ID. `priorIds` counts current IDs seen in the baseline and `newIds` counts the others. Each run contributes up to 64 unique IDs from lines of at most 256 bytes. These are clues for assessing regressions. Every mandatory check must still exit zero.

## Review a decision

Each check uses a fresh snapshot. `goshcoder verify` displays the summary and the tail of each check. Complete captured output is under `mission/verify-EVENT`, `mission/final-EVENT` or `mission/confirm-EVENT`. Preserve these files. A reviewer can send `VERIFY` to request the configured confirmation check, `REVISE` with corrections, `ESCALATE` with a conflict or `UNABLE` to block acceptance. Only `APPROVE` alone can approve a verified candidate.

When the combined report exceeds 32 KiB, the controller shares that prompt space across checks. Each check keeps its own header and a UTF-8 tail. This keeps a long final log from hiding a failed earlier check. Full retained reports still determine whether the evidence is current.

A bare rejection such as `REVISE` triggers one clarification request to the same reviewer if corrections are enabled. It consumes another request and the usual budget reservation. The controller rechecks the evidence first. A second vague rejection blocks the mission. If the Coder resubmits an unchanged rejected tree, the controller retests it and asks the reviewer to trace the proposed behavior. A repeated finding against that tree can go to arbitration even if the wording changes. The arbitrator can direct a correction. Approval still requires a fresh review. A further rejection of the same disputed tree stops the loop.

Built-in project model routes require a JSON object with exactly five nonempty string fields for every arbitration, including when the Lead serves as arbitrator. Set `policy/decisions` to require the same from a custom script or native program. The field `decision` takes `confirm`, `alternative`, `modify` or `investigate`. The other fields are `reasoning`, `action`, `acceptance` and `uncertainty`. An investigation allows one follow-up decision on new evidence. Another investigation request blocks the dispute. A technical opinion can direct a correction. It cannot approve a merge.

### Optional fallback for a separate Arbitrator

Before setup, create an empty `policy/lead-fallback` file to allow the Lead to resolve a dispute after a transient Arbitrator connection error, rate limit or service outage. This option supports an HTTP Arbitrator or a custom program that signals a temporary failure with exit code 75. Installed clients lack a distinct temporary-failure signal. Both the primary and fallback must produce structured decisions. The authorization plan lists the fallback.

The failed attempt stays charged. The Lead receives the same dispute evidence in a fresh request under its own model, provider and spending limits. Both calls count against the mission dispute limit. The journal records `lead-fallback` and `lead-deciding`. The configured reviewer still conducts the review. A malformed opinion, denied access or exhausted budget cannot trigger this switch.

## Export the result

After a successful run, use `goshcoder export` to create a new `goshcoder/<mission-id>` branch in the original repository. Inspect it there and use your normal integration process. Git verifies the source and creates the destination in one reference transaction. Export refuses a moved source, an existing unrelated branch or a destination checked out in another worktree. The preliminary local fetch can leave unreferenced objects after a refusal. The controller never switches your checkout or pushes.

### Review in a separate Git worktree

After export, run this command from the merged private workspace to open the verified commit for inspection. Choose a new absolute path outside the private workspace and all source worktrees.

```sh
goshcoder worktree "$parent/review"
git -C "$parent/review" status
git -C "$parent/review" show --stat HEAD
```

Git registers a detached worktree in the original repository. GoshCoder checks the recorded approval and exported branch, creates a separate index and populates the checkout without running the source's hooks or configured smudge filters. Files that normally require a filter such as Git LFS can remain in their committed form. This checkout shares Git metadata and configuration with the original. Commands you run here have normal host access and can run repository hooks and filters. Mission checks still run in isolated snapshots.

Save any edits you want to keep. From the original checkout, inspect `git worktree list` and use `git worktree remove "$parent/review"` when finished. If creation was interrupted, inspect both the destination and the worktree list before retrying. GoshCoder leaves partial worktrees in place and refuses to overwrite existing destinations.

### Fast-forward the selected local branch

When starting a mission that should advance an existing branch, supply its literal name as the target. After export and review, run the following from the private workspace, replacing `trunk` with that exact name.

```sh
goshcoder integrate trunk
```

This command is explicit permission to update that one local branch. The branch must be free in **every** worktree, including your original checkout. Keep the repository idle during integration. In particular, do not add, remove or move worktrees concurrently. If your target is checked out or your team requires merge hooks, keep the exported branch and use your normal integration process. GoshCoder disables hooks and never switches, resets or pushes your branch.

The controller checks the verified export and original base under Git reference locks. Any competing target commit requires reconciliation. Detached or symbolic targets, missions started with `HEAD`, inaccessible worktrees and in-progress Git operations are excluded. This operation supports up to eight registered worktrees with Git's file-based ref storage. GoshCoder holds existing worktree HEADs with Git verification transactions and checks the worktree list again before committing. Git has no transaction that also freezes worktree registration.

If interrupted, inspect the target with `git rev-parse refs/heads/trunk` in the source repository. Repeating the same command accepts an already integrated result only when it still exactly matches the verified commit.

### When the source advances

From the merged workspace, run `goshcoder reconcile /absolute/path/to/new-workspace`. Choose an unused path outside both repositories. This checks the previous approval, compares the old base, approved result and new source per writable path, and creates a private draft at the new source revision. If every change is already present, no draft is needed.

Inspect the new workspace's `policy/transfer`, `policy/changes`, objective, check commands, routes and spending limits. The draft copies settings and selected documents. It has its **own budget** and inherits no authorization, approval or receipts. Account for the earlier charges before calling a model. Run `setup` and `step` there, read `plan`, then `authorize` and `run` if satisfied.

If the edits affect separate paths, the controller reapplies the remaining changes without a Coder call. Competing edits to a path go to the Coder with the earlier diff and current files. A mission with `policy/resolve-first` sends all remaining edits through agreement and implementation, even on separate paths. An amended objective also requires implementation. Every result needs fresh verification and review before integration. Use `export` from the new workspace. If paths are no longer suitable or the source moves again before setup, return to the old workspace and start from the current revision.

![A deterministic project mission showing additions and an authorized removal](docs/screenshots/diff.png)

## Check individual requirements

In a new project workspace, optionally give each acceptance requirement its own check. Each line of `policy/criteria` has three tab-separated fields. Supply a unique short identifier, a description and an approved shell command. For example, in a project containing these tests and manual, run the following before setup.

```sh
printf '%s\t%s\t%s\n' \
  calculations 'Tax tests pass' 'python3 -B check.py' \
  manual 'The manual covers rounding' 'grep -i rounding README.md' >policy/criteria
```

Use up to 12 rows, 32 KiB total and 48 bytes per identifier. The normal verification command still runs on each assignment. Each extra command gets an independent clean snapshot during planning and on every proposed final tree. Changes made by one command disappear before the next. A nonzero exit blocks acceptance even if every other check passed.

Run `goshcoder criteria` or `goshcoder criteria --json` to compare baseline and latest outcomes. The `latest` field reports the raw check outcome. The separate `assessment` field tracks progress from `pending` through `awaiting-review`, `approved` and `integrated`. A rejected proposal can still have passing checks. The report marks these `unconfirmed` or `blocked`, identifies a `failed` criterion during repair and marks changed acceptance evidence or a moved integrated branch `stale`. Check the mission `phase`, `verificationCurrent` and `nextAction` before relying on a successful result. Full captured logs are saved as `mission/criterion-ID-EVENT` and included in the JSON Lines report. Keep the original logs intact for review and integration.

## Keep surrounding source intact

For a small fix in one existing nonempty text file, create an empty `policy/splice` before setup. Give the Coder the path as the sole writable file, without a removal prefix. It must return a JSON object containing exactly two strings, `find` and `replace`. For example, `{"find":"a - b","replace":"a + b"}` changes one expression. The model chooses both strings.

The controller requires one exact occurrence in the last verified version. Whitespace-only, missing, repeated and overlapping matches fail. Each repair starts from the same verified source, so a rejected change cannot leak into the next one. The controller verifies and reviews the full resulting tree. Use attachments in place of an on-demand library in this mode. Reconciliation against a moved source requires a new implementation and approval.

## Deployment

Install [GoshCoder](INSTALL.md) under the account that will run the mission. Run `goshcoder version` and `goshcoder doctor` before creating the workspace. Review `goshcoder team` in the new workspace before setup. A controller needs local access to the repository, configured clients and verification tools.

## Monitoring

Run `goshcoder status --json` for a snapshot or `goshcoder events --follow` for progress. Check the mission ID before acting. A second `goshcoder tui` can watch the same workspace. Use `/quit` to close that view without affecting the running controller.

## Backup and restore

Pause the controller and wait for it to stop. Save the complete private repository, including hidden files, refs, objects, policy, mission and archives. Protect the backup like the source code. Retain the matching binary and record the original absolute path. Restore the whole workspace to that path with the controller stopped, then inspect `status --json`, `verify` and `review` before continuing.

## Rollback

An unexported mission leaves the source checkout unchanged. Keep the old installation available when upgrading. If the new controller cannot use a workspace, reopen its intact backup with the matching version. For changes already integrated into the source branch, use the project's reviewed Git revert procedure.

## Incident response

Use `goshcoder pause` for a resumable stop or `goshcoder cancel` to end the mission. Verify the final state, preserve the private workspace and check provider usage. If credentials may have been exposed, revoke them through the provider. Follow the [reporting instructions](SECURITY.md) without publishing private logs.
