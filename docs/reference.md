# Command reference

## Overview

Run `mission` from the source checkout. Run subsequent commands in the private workspace. Commands without arguments open the dashboard on a terminal and print help otherwise.

In the [interactive terminal](guide.md#navigate-the-terminal), use `/quit` or `/exit` followed by Enter, or press **q**. These commands close the interface and leave the saved mission unchanged.

| Command | Effect |
| --- | --- |
| `help`, `version`, `doctor` | Show commands, build identity or local prerequisites. Doctor does not authenticate clients. |
| `mission WORKSPACE REF OBJECTIVE CHECK LEAD CODER PATH...` | Create a private bare snapshot and policy. See [project setup](../CONFIGURATION.md). |
| `team [--json]`, `providers [--json]`, `models [--json]` | Show configured routes and role reuse. |
| `catalog DATA_DIRECTORY PROVIDER MODEL` | Look up bundled metadata. Availability depends on the service. |
| `wizard`, `tui` | Start [guided setup](guide.md#guided-setup) from committed HEAD or open the dashboard. Press **F** on a client list or review to open full setup. |
| `discover [--json]`, `discover search TEXT [PATH]`, `discover show PATH` | Inspect project files without calling a model. |
| `discover instructions`, `discover attach PATH...`, `discover clear` | Choose [read-only context](discovery.md) before setup. |
| `attach NAME [ABSOLUTE_FILE]` | Copy a small operator-supplied text document into private policy before setup. Without a path, read standard input. |
| `context7 NAME PORT /OWNER/LIBRARY QUESTION` | [Query a local Context7 server](discovery.md#query-a-local-context7-server) and attach the text before setup. |
| `clients [probe [NAME]] [--json]` | List client executables on PATH and in common user installation directories. The [explicit probe](../PROVIDERS.md#inspect-installed-clients) checks flags for a pinned client. The default is `codex`. See [Linux adapters](../PROVIDERS.md#additional-linux-clients) for the additional commands. |
| `clients pin NAME [ABSOLUTE_PATH]` | Record the resolved executable and SHA-256 in an unused draft policy file. |
| `clients test NAME MODEL --live` | [Test a pinned client](../PROVIDERS.md#pin-and-test-a-client) with one synthetic prompt before setup. Charges can apply. |
| `ask QUESTION` | Send a [plan question](guide.md#discuss-the-plan-before-authorization) to the Lead before authorization. Accepts text, `@FILE` or `-` for standard input. |
| `conversation [--json]` | Read exchanges for the current plan without sending anything. |
| `amend OBJECTIVE` | Add a requirement to a project, then replan and authorize again. Accepts text, `@FILE` or `-`. |
| `report`, `sessions`, `session ID` | Read a JSON mission report, list archives or read an archived report. |
| `session ID PANEL` | Inspect `plan`, `conversation`, `verify`, `review`, `baseline`, `source` or `transcript EVENT`. |
| `restore ID` | Move a finished archive back into an empty mission slot. Requires matching policy and target. |
| `setup`, `step`, `plan`, `authorize` | Initialize the record, advance one operation, show the plan or approve it. |
| `run`, `resume`, `pause`, `cancel` | Drive the controller, clear pause and continue, request pause or request cancellation. |
| `status [--json]`, `overview`, `config` | Read a snapshot, mission summary or bound policy. |
| `tasks [--json]` | Show ordered project assignments and their state. |
| `activity`, `transcript EVENT` | Show the last or a selected model exchange. |
| `history`, `events [--json]`, `logs` | Show the journal or its event summary. JSON events print one object per line and exit. |
| `events --follow [--after N] [--mission ID]` | Follow published events until the mission reaches a terminal state. |
| `diff`, `verify`, `review` | Show the candidate diff, latest check or verdict. Verify is an inspection command. |
| `usage [--json]`, `settle EVENT MICROUSD`, `extend-requests COUNT [--at CHAIN]` | Inspect reservations, record a terminal receipt or explicitly add requests. |
| `profile economy\|balanced\|quality\|sustained\|custom` | Choose [review intervals and correction limits](../CONFIGURATION.md#choose-how-often-the-lead-reviews-work) before setup. |
| `discover checks [--json]` | Suggest build and test commands from committed manifests in scope. Never executes them or changes policy. |
| `parallel N DIR1 DIR2 ...` | Run [independent projects](../ARCHITECTURE.md#working-on-independent-assignments) and prepare a combined draft. |
| `criteria [--json]` | Compare [named acceptance checks](../CONFIGURATION.md#check-individual-requirements) with the original baseline. |
| `worktree DIR`, `integrate BRANCH` | After export, open a new detached worktree or explicitly fast-forward the selected, idle local branch. |
| `merge`, `export` | Integrate an approved checkpoint locally or create a branch in the original repository. |
| `reconcile WORKSPACE` | [Prepare an updated draft](../CONFIGURATION.md#when-the-source-advances) after the original branch moves. Requires a new absolute directory. |
| `recover`, `archive` | Reconcile one unpublished event or archive a terminal record. |
| `import PATH PROFILE [TOKEN]` | Preview or confirm import of a profile's maxCalls only, before setup. |

## Inspect configured routes

`goshcoder team --json` reads the workspace policy. The `providers` and `models` commands are aliases. The result includes `mission` (null before setup), the optional `capMicrousd` and a `roles` object keyed by policy role. For the default two-model team, both `advisor` and `arbitrator` use the `lead` connection.

Each entry includes the adapter, physical connection, configured route, header environment variable name, financial allocation, reservation per call and cumulative cap. Missing fields such as charges on an unpriced connection use null. Shell programs, executable paths and header contents are excluded. Use `usage --json` to inspect the actual endpoint after a retry. The command refuses invalid policy, corrupt journals and active missions whose configuration has changed.

## Inspect a plan conversation

`conversation` and `session ID conversation` show the latest plan's exchanges newest first. `conversation --json` emits one object with `mission`, `planEvent` (null without a current plan), `limit` and chronological `turns`. Each turn has the reservation `event`, `question`, `status` and `answer`. Only `reply` includes answer text. For `pending`, `unavailable`, `invalid-answer`, `interrupted` and `cancelled`, the answer is null.

Questions accept 4,096 UTF-8 bytes each. Replies over 16,384 bytes are unusable. The complete prompt must fit 512 KiB and the route's limits. Each reservation counts toward the six attempts per plan and the ordinary Lead and mission limits, even on failure. Inspect charges and reported tokens with `usage --json`.

If the controller dies during `asking`, run `step` to mark the attempt interrupted and return to `planned` without repeating the call. A normal `run` or `resume` stops for authorization with exit code 7. An amendment clears the current conversation. The [finished record](#export-a-finished-record) retains private `question-EVENT` files and any recorded `input-EVENT` and `output-EVENT` across plans. Raw output can include a response that failed validation.

## Monitor an unattended run

Open a second terminal in the private workspace. These commands do not acquire the writer lock, spend a request or change the mission.

```sh
goshcoder status --json
goshcoder tasks
goshcoder events --follow
```

`events --json` reads a snapshot. Both JSON modes write one object per published event with a mission ID, one-based event number, event type, Unix time as a decimal string and a short detail code. They exclude proposal text and transcripts. Use `--after N` to skip the first N events. Supply `--mission ID` using the ID from status to resume a particular stream. The ID and the number of the last event you processed form a cursor.

The follower checks for changes every 200 ms. It waits across operator approval, pause, budget holds and controller restarts. Press Ctrl-C to detach without cancelling the mission. It exits successfully on `merged`, `blocked`, `cancelled` or `diverged`. Inspect that final event before assuming integration. A cursor beyond the head returns 2. A missing mission or broken journal returns 4. A mismatched mission ID on a valid initial snapshot returns 6. Archive only after the observer has read the final event. A crash between writing an event and publishing its head leaves the event invisible to observers until `recover`.

`status --json` includes the following fields in addition to the revision, evidence flags, request totals and charges.

| Field | Meaning |
| --- | --- |
| `detail` | Short reason for entering this phase. Extending requests leaves it unchanged. |
| `blocker` | Current hold such as `paused`, `requests-exhausted`, `call-cap`, `financial-cap`, `token-limit`, a changed evidence or policy code, or the terminal failure reason. Null means no detected hold. Authorization is a separate phase. |
| `remainingRequests` | Unused request count. Other limits still apply. |
| `nextRequestRole` | Logical role at the next dispatch boundary, or null if the next step does not dispatch. An absent Advisor or Arbitrator uses the Lead. |
| `totalAssignments`, `remainingAssignments` | Published project plan counts. Both are null while awaiting a replacement plan. Remaining includes the current task. |
| `activeAssignment` | One-based task number or null while awaiting authorization, before planning and after a terminal event. |

`tasks --json` outputs the same array as `report` under `tasks`. Provisional assignments have passed their checks. Integration requires a final verdict on the whole tree. Amending a plan retains only the verified prefix until replanning. Task text may contain private requirements.

## Error handling

When a command fails, inspect `goshcoder status --json` and `goshcoder events` in the mission workspace. Check the most recent reservation before repeating a model request. For interrupted work, follow the [recovery steps](guide.md#diagnose-a-stop).

### Exit status

Zero indicates success for the requested operation. A successful step can still leave a mission unfinished. Read `phase` from `status --json` and check the current evidence flags.

| Code | Meaning |
| --- | --- |
| 1 | Operation refused, incomplete or out of budget |
| 2 | Invalid arguments or unsupported invocation |
| 3 | Lock, input or child cleanup failure |
| 4 | Missing or inconsistent record |
| 5 | Terminal stop, including cancellation or a blocker |
| 6 | Changed policy, confirmation or target |
| 7 | Plan awaiting authorization |
| 8 | Deadline or operation bound reached |
| 9 | Paused at a boundary |

## Limits

Project mode accepts up to 128 exact writable paths and 16 read-only references. Each writable or reference set has a 256 KiB serialized bound. Use regular non-executable UTF-8 text, with up to 32 path components and 1,024 path bytes. Each component allows ASCII letters, digits, periods, underscores and hyphens. Leading periods or hyphens, trailing periods, spaces and traversal are rejected. Verification refuses changed checkout bytes on scoped files.

One command captures up to 1 MiB. Keep reports and requests smaller to allow for metadata. Verification defaults to 120 seconds per command. Set `policy/check-timeout` to 1 to 3600 seconds before setup. The plan supports 256 ordered tasks. Each proposed snapshot must pass the same full check. Group interdependent work that cannot pass separately. The final review covers the original objective and combined diff. The Coder may query only an explicit [file list](discovery.md#let-the-coder-request-a-small-excerpt). Operators can preselect a [local replica](../PROVIDERS.md#retry-on-a-local-replica). Reconciliation requires a fresh authorization. The controller never pushes, hosts an extension server or switches providers automatically.

## Export a finished record

For an active terminal record use `goshcoder report --jsonl`. For an archive use `goshcoder session ID --jsonl`. Both write one JSON object per line. Redirect the output to a private file outside the project. For example, run `(umask 077 && goshcoder report --jsonl > "$HOME/mission.jsonl")` with an unused filename. The command holds the workspace lock and refuses unfinished missions.

The first line is the summary. Subsequent lines contain the relative record name, SHA-256 digest in unpadded base64url and original text. The last line gives the final event digest and count. Check for that last line and a successful exit before consuming a report. Text can include confidential prompts, source, check output, usage and receipts. Review it before sharing. The record supports inspection only. Keep the complete private repository for recovery.

### Historical completion and current evidence

`report` and `session ID` show the recorded objective, amendments, criteria, task states, decision events and evidence digests. The summary includes `corrections`, `arbitrations`, `baselineEvent` and `verificationEvent`. A zero event means the stage has no recorded result. Reports can contain private text and approved commands.

A completed phase remains in history if someone later changes the workspace. Check `status --json` for a current assessment. A later `run` returns 6 if the target, approval, policy or verification evidence no longer matches. This never rolls back the original merge.

## Repository structure

`src/` contains the Foundation package. The entry points in `src/cli.fn` and `src/navigation.fn` handle command-line and terminal input. `native.c` and `native_windows.c` provide the platform bindings. `unit/` contains Foundation tests, `tests/` contains integration fixtures, and `tools/` contains the package builders.

## Build and test

Use [Foundation 1.7.11](../INSTALL.md#build-from-source) and run `make build` from the source root. Check `./goshcoder version` against `VERSION`. The release packages include the executable, manuals, notices and catalog. The SDK is only required for development.

## Architecture

The [controller](../ARCHITECTURE.md#from-objective-to-branch) records a reservation before a model call. It stages a Coder proposal in a private Git index, verifies the resulting tree and requests an independent review. Integration rechecks the evidence and expected branch head. Leaving the terminal is a local action and does not record a mission transition.

## Data and interfaces

The private workspace contains Git objects, `policy/` settings and a `mission/` journal after setup. Use `status --json` for a snapshot and [the event stream](#monitor-an-unattended-run) for updates. Use `clients --json` for passive discovery. The `available` field indicates an executable, while a pinned probe checks the advertised options. Neither result establishes account access.

## Security boundaries

Only approve a trusted checkout and a reviewed verification command. Model calls may disclose repository content, and logs can contain private data. Review the [sandbox and account boundaries](../SECURITY-REVIEW.md) before choosing a route.

## Testing and verification

Run `make test` for controller and terminal coverage. On a Debian 13 build host, `make local-acceptance` also checks packaging, long missions and repeatable builds. See [test coverage and interpretation](../VERIFICATION.md) for platform-specific commands and offline fixtures.
