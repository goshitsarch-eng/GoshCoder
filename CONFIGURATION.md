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
| `single-task` | Presence groups the Lead’s plan into one assignment. Use this when only a combined change can pass the check. Corrections and review still run. |
| `structured` | Presence requests strict JSON Schema output from a compatible local Chat Completions Coder. It requests all scoped files in each reply. Omit it for other servers. |
| `deadline` | Elapsed seconds allowed at controller boundaries. A running child can finish after the deadline. |
| `lead`, `coder` | Required role routes. |
| `advisor`, `arbitrator` | Optional additional routes. Absent files reuse the Lead. |
| `requests`, `caps`, `tokens`, `finance`, `models` | Request limits, transport controls, financial reservations and model pins. |

Add read-only dependencies before setup, for example `printf 'check.py\n' >> policy/context`. Only include content the models may receive. A verifier can read the entire committed snapshot. Its output also goes to models.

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

## Export the result

After a successful run, use `goshcoder export` to create a new `goshcoder/<mission-id>` branch in the original repository. Inspect it there and use your normal integration process. If the original revision moved, export refuses. Start a fresh mission on the new revision. The controller does not resolve conflicts, switch your checkout or push.

![A deterministic project mission showing additions and an authorized removal](docs/screenshots/diff.png)
