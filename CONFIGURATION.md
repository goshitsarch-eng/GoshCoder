# First project mission

Run these commands from a Git checkout on Linux. Only committed source is copied. Existing remotes, staged changes and untracked files stay in the original checkout. Use an absolute path to the installed executable or put it on PATH.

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

Use `HEAD` instead of a branch name to take the current committed revision, including a detached HEAD. Replace the objective with `@/absolute/path` to read a file or `-` to read standard input. Choose a fresh workspace outside the project.

The last arguments are exact writable paths. New paths are allowed. Prefix a path with `-` to permit its deletion, for example `-old.txt`. Authorize both the old and new name for a rename. Keep acceptance checks outside the writable set whenever possible.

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
| `check-timeout` | Per-check deadline in seconds, 1–3600. Default 120. |
| `decisions` | Require structured technical guidance when resolving a dispute. |
| `local-timeout`, `stream`, `standby` | Local call deadline, Chat Completions streaming and replica selection. See [provider controls](PROVIDERS.md). |
| `single-task` | Presence groups the Lead’s plan into one assignment. Use this when only a combined change can pass the check. Corrections and review still run. |
| `structured` | Presence requests strict JSON Schema output from a compatible local Chat Completions Coder. It requests all scoped files in each reply. Omit it for other servers. |
| `deadline` | Elapsed seconds allowed at controller boundaries. A running child can finish after the deadline. |
| `lead`, `coder` | Required role routes. |
| `advisor`, `arbitrator` | Optional additional routes. Absent files reuse the Lead. |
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

To distinguish failures within one command, print a stable line such as `GOSH_FAIL invoices.rounding` per failed case. The controller also recognizes lines starting with `FAIL: `, `ERROR: ` and `FAILED `. The diagnostic counts `priorIds` and `newIds` use exact lines, up to 64 unique entries of at most 256 bytes per run. These are clues for assessing regressions. Every mandatory check must still exit zero.

## Review a decision

Each check uses a fresh snapshot. `goshcoder verify` displays the summary and the tail of each check. Complete captured output is under `mission/verify-EVENT`, `mission/final-EVENT` or `mission/confirm-EVENT`. Preserve these files. A reviewer can send `VERIFY` to request the configured confirmation check, `REVISE` with corrections, `ESCALATE` with a conflict or `UNABLE` to block acceptance. Only `APPROVE` alone can approve a verified candidate.

When `policy/decisions` exists, the decision maker must return a JSON object with exactly five nonempty string fields. The field `decision` takes `confirm`, `alternative`, `modify` or `investigate`. The other fields are `reasoning`, `action`, `acceptance` and `uncertainty`. A technical opinion can direct a correction. It cannot approve a merge.

## Export the result

After a successful run, use `goshcoder export` to create a new `goshcoder/<mission-id>` branch in the original repository. Inspect it there and use your normal integration process. If the original revision moved, export refuses. The controller never switches your checkout or pushes.

### When the source advances

From the merged workspace, run `goshcoder reconcile /absolute/path/to/new-workspace`. Choose an unused path outside both repositories. This checks the previous approval, compares the old base, approved result and new source per writable path, and creates a private draft at the new source revision. If every change is already present, no draft is needed.

Inspect the new workspace's `policy/transfer`, `policy/changes`, objective, check commands, routes and spending limits. The draft copies settings and selected documents. It has its **own budget** and inherits no authorization, approval or receipts. Account for the earlier charges before calling a model. Run `setup` and `step` there, read `plan`, then `authorize` and `run` if satisfied.

If the edits affect separate paths, the controller reapplies the remaining changes without a Coder call. Competing edits to a path go to the Coder with the earlier diff and current files. An amended objective also requires implementation. Every result needs fresh verification and review before integration. Use `export` from the new workspace. If paths are no longer suitable or the source moves again before setup, return to the old workspace and start from the current revision.

![A deterministic project mission showing additions and an authorized removal](docs/screenshots/diff.png)
