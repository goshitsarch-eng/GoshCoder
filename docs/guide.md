# Monitor and recover a mission

## Introduction

GoshCoder works in a private copy of a committed Git revision. Use the wizard to choose a team and limit which files it can change. Review the plan before authorizing implementation, then inspect the verified result before exporting it.

## Installation

[Install GoshCoder](../INSTALL.md) and run `goshcoder version` to confirm version 4.1.0. Use `goshcoder doctor` to check local prerequisites. The command line interface (CLI) and the dashboard use the same mission records.

## Common tasks

To get started, [create a workspace](#create-a-workspace-from-a-checkout). For direct HTTPS, [choose a connection](#choose-a-connection) and [set spending limits](#set-spending-limits). For an existing mission, [inspect decisions](#inspect-decisions-and-evidence), [pause and resume](#pause-and-resume) or [browse archived missions](#browse-archived-missions).

## Create a workspace from a checkout

Run `goshcoder` from a Git checkout with at least one commit. Press **Enter** on Overview. You can also use `goshcoder wizard` or `/setup`. The wizard copies committed HEAD when you save. Staged changes, unstaged edits and untracked files stay in the checkout.

![GoshCoder shows the checkout and committed revision before starting setup](screenshots/checkout.png)

### Guided setup

Use the arrows to choose an app, **Enter** to continue and **Esc** to go back. Press **Ctrl+U** to reset a field. **Page Up** and **Page Down** reveal long paths and messages.

1. Choose the app that will plan and review as your **Lead**. Check the executable path before accepting it. Press **Tab** to see its fingerprint. Accept the suggested model with Enter or type a model ID that your account supports.
2. Pick a different model for your **Coder**. If prompted, confirm the profile directory or enter a local port. Sign in through the app itself. Keep passwords and tokens out of the wizard.
3. Describe the change under **Task**. Use **Ctrl+J** for a new line and **Enter** to finish.
4. List the **Files** that may change. Enter paths relative to the checkout, separated by spaces. Type a prefix and press **Tab** to complete a unique committed filename. You can also name new files. A leading minus allows removal.
5. Define a **Check**. Enter a test command such as `make test`. For a single file, press **Tab** to choose a content check. With a JSON file, enter a top-level key and a value such as `3`, `true` or `"ready"`. Press Tab again from the empty key field to check the entire file as exact text. Exact text includes any final newline. To require a newline, enter `@text notice.txt "Ready.\n"` in the command field.
6. **Review** the draft. Press **1** through **7** to edit the corresponding row. **6** changes the request limit, initially 24 including retries. **7** changes the suggested folder beside your checkout. **Tab** reveals the complete policy details. Verify the read-only context as well as the files that may change.

![Checking the retries field in settings.json without a shell command](screenshots/guide-key.png)

Press **Ctrl+S** to save. The wizard checks the executable again before importing. It leaves existing folders alone and makes no model requests. Copy the printed command to open the private workspace and [review the next action](#navigate-the-terminal).

![The six-step review lists both models, allowed files, verification rule and workspace](screenshots/project-draft.png)

### Full setup

Press **F** on either client list or the final review to keep your draft and open the numbered editor. Use it for direct HTTPS, additional roles, spending controls, read-only references and manual executable paths. To start from a different branch or supply a larger scope, use the [project command](../CONFIGURATION.md).

On Windows x64, use local HTTP servers or direct HTTPS. The inventory can locate installed launchers. Windows cannot dispatch them. Step 6 accepts a drive path such as `C:\Work\private.git` or `C:/Work/private.git`. Enter the path without quotes, even when it contains spaces. In step 7, use a content check without WSL or [configure Debian on WSL 2](../INSTALL.md) for Bash checks. Native console editing still needs validation on Windows hardware.

On macOS the wizard requires `/usr/bin/sandbox-exec`. Project verification is experimental and uses read-only snapshots. Importing a workspace leaves verification disabled. Read the [macOS limitations and consent instructions](../INSTALL.md) before enabling checks. Finish configuring the wizard first. Adding the consent file makes the advanced policy read-only in the wizard.

Use Tab and Shift+Tab to change steps, or jump with a number. Page Up and Page Down move one screen. Home and End jump to the first and last rows, including in the provider picker. Press Enter to edit and Enter again to apply a field. **Two models are the recommended default.** Tab skips the two optional roles at steps 3 and 8. You can press **a** in the wizard to see both in Advanced team.

1. **Engineering Lead**. Choose a [connection](#choose-a-connection). For a local server, enter its model ID and port separated by a space, such as `qwen-coder-3 18152` for a local OpenAI Chat server advertising that alias.
2. **Coder**. Choose a different model, such as `qwen-coder-1.5 18151`. Ctrl+G requests strict JSON from a compatible local OpenAI Chat server, Codex, Muse or Grok. Use only trusted, unmetered local endpoints.
3. **Advanced reviewer**. The Lead reviews in a fresh context by default. A separate Reviewer uses the `advisor` policy slot.
4. **Mission**. Enter exact writable paths separated by spaces, such as `shapes.py README.md`. A leading minus permits deletion. Ctrl+T groups dependent changes into one assignment. Use Ctrl+E to [select read-only references](discovery.md#select-read-only-references). Press Down to edit the objective.
5. **Budget**. Set the request limit, including retries. The default is 24. Use Ctrl+B for spending and Ctrl+L for [HTTPS limits](#set-spending-limits). The project deadline is four hours from setup. Before importing, Ctrl+P cycles through economy, balanced, quality, sustained and the original policy defaults. Inspect the revision limits and review frequency. Selecting a profile leaves the request cap unchanged.
6. **Git permissions**. Enter a new absolute directory outside the checkout. Its parent must exist.
7. **Verification**. For a writable file, enter an exact content check such as `@text notice.txt "Ready.\n"` or `@json-field settings.json retries 3`. Use forward slashes for Git paths in checks. You can also enter a Bash check such as `python3 check.py && grep -qi area README.md`. It runs from the root of each isolated snapshot. Use nonzero exits for failures. Keep secrets out of commands and diagnostics.
8. **Advanced arbitrator**. The Lead resolves technical disagreements by default.
9. **Review and save**. Inspect paths, models, verification and limits. Press Enter, then Ctrl+S separately. Saving makes no model requests and grants no authorization.

Open the printed workspace and run `goshcoder tui`. Review the generated policy, including read-only context, before starting. An eligible root `AGENTS.md` is preselected unless it is writable. In step 4, Ctrl+E replaces the selection. Enter a single `-` to clear it, including the root guide. Before setup, the wizard can change references, local roles, objective or request cap in a simple project policy. Source, path permissions and verification are fixed in the wizard after import. Active missions and advanced policies, including financial controls, are read-only there.

### Choose a connection

In [full setup](#full-setup), press Enter on a role. Use the arrows, **j** and **k**, or jump to local servers with **l**, HTTPS with **h** and installed clients with **i**. Press Enter on the adapter, then enter the fields in order, separated by spaces. Use the model ID that the service actually supports. Never enter a credential in the wizard.

| Connection | Fields |
| --- | --- |
| Local server | Model and loopback port |
| OpenAI Responses or Chat, Anthropic, Gemini or Mistral over HTTPS | Model |
| OpenRouter | Vendor/model and provider slug |
| Azure | Model, resource name and deployment |
| Vertex | Model, region and project ID |
| Bedrock | Regional model ID and region |
| Codex or Claude Code | Model, absolute executable path and lowercase SHA-256 |
| Gemini CLI on Linux | Model, path to `bundle/gemini.js`, SHA-256 and absolute path to `.gemini` |
| GitHub Copilot CLI on Linux | Model, executable path, SHA-256 and absolute path to `.copilot` or a loopback server port |
| [Additional Linux clients](../PROVIDERS.md#additional-linux-clients) | Model, executable path, SHA-256 and the supported vendor directory or port. OpenCode accepts `local/MODEL` and a port. OpenCode 2 also supports `openrouter/VENDOR/MODEL` and a profile. |

### Choose an installed client

In [guided setup](#guided-setup), GoshCoder finds installed clients and fills in the executable path and SHA-256 fingerprint. Together they identify the copy you reviewed. Select only an app you trust. Choosing a different model never requires typing a fingerprint.

If Codex and OpenCode are both available, Codex comes first for Lead and OpenCode is highlighted for Coder. The editable suggestions are `gpt-6-luna` and `openrouter/amazon/ergo-1.0`. The OpenCode suggestion requires OpenCode 2 and an OpenRouter account. For a local OpenCode model, use `local/MODEL` and the port when asked.

In **full setup**, press **i** in the provider list. Select a client marked **found**, type just the model ID and press **Enter** to find it. Review the path and fingerprint. Add any requested profile path or local port, then press Enter again to apply. **Ctrl+F** also starts lookup. If the client is missing, run `goshcoder clients` to check the path. Manual entries follow the table above and need canonical, absolute paths without spaces.

If version 4.0.0 asks you to pin an executable after you type the model, press **Ctrl+F** and then **Enter**, or [upgrade with curl](../INSTALL.md#install-or-upgrade-with-curl).

Looking up the executable does not run the client. **Ctrl+S** checks the fingerprint again before importing. Use the same executable and profile for every role that uses that client. Sign in with the vendor directly if required. The picker cannot verify account access, model availability or subscription terms. Consult the [client requirements](../PROVIDERS.md) before planning.

### Set spending limits

Direct HTTPS adapters are experimental. Set an account-side spending limit, then press **Ctrl+B** in step 5 of [full setup](#full-setup). Enter a mission cap followed by a reservation per call for the Lead, Coder and any separate Reviewer or Arbitrator. The editor shows the roles in order. Amounts are integer millionths of a US dollar. Give each HTTPS role a positive reservation. The default Reviewer and Arbitrator share the Lead's allocation.

For example, `200000 50000/150000 0` allows $0.20 for the mission. Each Lead call reserves $0.05 against a $0.15 Lead cap. The local Coder is unmetered. A role without a separate cap uses the mission cap. Choose conservative amounts for your services. A reservation does not measure a vendor charge. Reconfirm reservations after changing roles. Enter `none` to clear them when no role uses direct HTTPS.

**Ctrl+L** sets the HTTPS request byte limit and output token limit, initially `262144 4096`. After saving, run `goshcoder team --json` in the workspace to see which environment variables need [private header file paths](../PROVIDERS.md#opt-in-to-direct-https). Configure them before planning. Saving a draft and running setup make no model requests.

### Advanced team

Press **a** in [full setup](#full-setup). Tab switches between Reviewer and Arbitrator. Enter opens the provider picker for that role. Ctrl+U assigns the selected role back to the Lead. Press Esc to return, then 9 to review the full draft.

| Configuration | Reviews changes | Resolves disputes |
| --- | --- | --- |
| Two models | Lead in a fresh context | Lead |
| Three models with a separate Reviewer | Reviewer | Lead |
| Three models with a separate Arbitrator | Lead in a fresh context | Arbitrator |
| Four models | Reviewer | Arbitrator |

The Coder cannot review its own implementation. Changing provider or port while keeping the same model ID does not create a different model. A separately configured Arbitrator must differ from every other participant. All teams use the same controller checks.

For a known technical conflict, press **Ctrl+R** in Advanced team before importing the checkout. This requires a Coder objection and a structured decision before the first edit. It consumes additional requests. Press Ctrl+R again to return to resolving disputes as needed. The setting is fixed after import and cannot be combined with the project library or automatic transfer of a previous change.

![Choosing separate models for review and technical decisions](screenshots/advanced.png)

## Navigate the terminal

On **Overview**, press **Enter** to preview the suggested action. **Ctrl+Y** confirms it. **Esc** cancels it. Go to the plan or diff panel to inspect the work before approving or exporting. Press `/` to search commands. Select one with the arrow keys and Enter. Confirmation is bound to the displayed mission. Use `/start` for setup, `/step` for planning, then inspect the plan before `/authorize` and `/run`.

| Key | Action |
| --- | --- |
| 1 through 5 | Overview, plan, diff, tests, review |
| 6 through 9 | Events, config, activity, usage |
| Tab or Shift+Tab | Next or previous panel |
| j, k, arrows, Page Up, Page Down | Scroll without following new output |
| Home, End | Top or latest output |
| [ and ] | Browse earlier and later exchanges in Activity |
| b, r, ? | Toggle sidebar, refresh, show help |
| w or F3 | Open team setup |
| m | Amend a project objective |
| d | Inspect review and arbitration decisions |
| a | Browse archived missions |
| q, `/quit` or `/exit` | Close GoshCoder. Press Enter after a slash command. |

You can leave from the dashboard, help or a wizard step. If you are typing in a field, press Esc first. Closing discards unsaved edits and leaves the saved mission intact. In the command list, Esc returns to the previous screen.

When this dashboard is running a command, it stays open. Wait for the command to finish or use `/pause` to keep the mission resumable. Use `/cancel` to stop it. Confirm the operation and wait for the controller to stop before quitting. Closing a separate monitoring dashboard has no effect on the running controller.

Set `NO_COLOR=1` to suppress colors. Use a terminal of at least 42 columns by 12 rows. Some combined characters and emoji can occupy different cells in different terminals. Use CLI panels for copyable text.

The dashboard marks direct connections with HTTPS and installed client routes with CLIENT. A mixed team shows HTTPS + CLI. Inspect Config to see which roles receive project data.

Overview and Plan show assignment progress and any reason work is on hold. The remaining count includes the current assignment. A verified assignment remains provisional until integration. After an amendment, Plan labels the earlier plan separately until the Lead publishes its replacement.

The objective editor accepts multiline UTF-8 prompts up to 32 KiB. Ctrl+J inserts a newline, Esc retains a draft and Enter applies the field. Other fields take a single ASCII line up to 512 bytes. Ctrl+U clears the current field.

### Recall a prompt

Use Up or Ctrl+P for older entries and Down or Ctrl+N for newer ones. Move past the newest entry to return to the draft you were typing. The objective and amendment editors keep up to 16 entries each. History combines consecutive duplicates.

- The wizard starts with the saved objective, if present, and adds objectives you apply during this session.
- The amendment editor recalls only recorded changes for the active mission, including those made before restarting the dashboard. Recalling a note leaves the journal unchanged. Confirming it again appends a new amendment.
- The question editor recalls only questions sent about the current plan.

Unsaved drafts disappear when you close the dashboard. GoshCoder reads saved history from the workspace policy and journal without creating a separate history file.

Use a second dashboard to monitor an active controller. After integration, `/export` creates a new local branch in the source repository without switching the checkout. Confirm the named branch and commit. Use `/archive` only after exporting wanted changes.

![Editing a two-line objective in a local policy](screenshots/editor.png)

## Discuss the plan before authorization

When a project reaches `planned`, inspect `/plan`. Use `/ask` to ask the Engineering Lead about scope, risks or missing checks. Questions can cost money and use requests you may need for implementation and review. Check `/usage` first.

1. Enter your question. Ctrl+J inserts a newline. Esc keeps a draft for this plan until you exit.
2. Press Enter to review the question, route and reservation. Esc returns to editing. Press Ctrl+Y separately to send it. If the journal changed, reopen `/ask` and check the plan again.
3. Read the newest reply at the top of `/conversation`. Use Page Down to inspect older replies. Ask a follow-up with `/ask`. Reopening the conversation costs nothing.

In the private workspace, the CLI sends a question immediately.

```sh
goshcoder plan
goshcoder ask "Which check covers zero input?"
goshcoder ask "What would that check miss?"
goshcoder conversation
goshcoder usage
```

The Lead receives the published plan, the successful exchanges about that plan and your question. Keep secrets out of the conversation. Replies are advisory. A suggested task, command or approval changes nothing and stays out of later Coder and Reviewer prompts. Use [an amendment](#change-the-objective-during-a-project) to change the instructions and start a fresh plan. To proceed with the existing plan, inspect it and use `/authorize` explicitly.

You can send up to six questions per plan. [Question limits and recovery](reference.md#inspect-a-plan-conversation) also apply to interrupted requests.

## Inspect decisions and evidence

Press **d** or use `/decisions`. The panel shows the latest Reviewer or Arbitrator request, its event number, the controller outcome and the model reply. While a request is outstanding, the outcome stays pending. A model reply alone grants no approval.

- Use `[` and `]` for earlier and later decisions.
- Press **e** to switch between the input sent to that model and its reply. This holds the selected event while work continues.
- Press **l** to follow the latest decision. Esc returns to Overview.

For a recorded arbitration, the panel checks the saved opinion against the event digest and verifies the reply against the end of that opinion. It withholds mismatched replies. Records without the saved opinion show an unverified transcript. Raw prompts and reviewer responses are provided for inspection only.

![Inspecting a scripted technical decision and its recorded outcome](screenshots/decision.png)

## Increase the request cap

Inspect `/usage` first. If the controller is running, request `/pause` and wait for a supported boundary. Choose `/extend-requests`, enter the number of **additional** requests, then press Enter. Review the old and new caps and the mission ID. Esc cancels. Only a separate Ctrl+Y confirms the increase. If the mission advances, reopen the command and check the new totals.

An increase is permanent for the mission and can allow additional charges. The total cannot exceed 1,000 requests. Existing financial limits, other call caps and the deadline still apply. The command does not start any work. Resume explicitly when ready.

![Reviewing a two-request increase before confirmation](screenshots/extension.png)

## Change the objective during a project

Use **m** or `/amend` in the private workspace. You can add instructions after planning, after authorization, at a milestone, during revision, after verification or while waiting to retry review. If the controller is running, use `/pause` and wait for it to stop at a supported phase. The original objective and earlier amendments stay in the journal.

1. Write the additional requirement. Ctrl+J adds a line. The editor accepts multiline Unicode paste and up to 16 KiB per change. Ctrl+U clears the editor. Esc keeps a draft for this mission until the dashboard exits.
2. Press Enter to review the addition alongside the current goal and writable files. Esc returns to editing. Press Ctrl+Y separately to record the change. If another operator advanced the journal, reopen `/amend` and review the updated mission.
3. Use `/step` to request a new plan, or `/resume` if paused. Inspect `/plan`, then use `/authorize` and `/run` when ready.

Recording the amendment uses no model requests. Replanning counts against the existing budget. Completed assignments remain provisional. Prior authorization and verification expire. To change writable paths, checks, models or spending policy, use a new workspace.
![Confirming an amendment while keeping the original objective visible](screenshots/amend.png)

## Follow a correction

In the offline retail exercise, the first proposal has a Python syntax error. The controller sends the compiler diagnostic to the Coder. The corrected code passes but its documentation omits an example. The reviewer asks for that example. The Coder raises an objection about currency units. The Lead keeps whole cents and specifies the example. The next change passes verification and review.

Reproduce this from the checkout after building with `python3 tests/projects.py Project.test_two_roles_compiler_repair_review_dispute_and_dirty_export`. This exercise uses two deterministic programs.

## Pause and resume

Use `goshcoder pause` while the controller is running. The active operation can finish first. Wait for the controller to return, then inspect the journal and continue in the same workspace.

```sh
goshcoder status --json
goshcoder history
goshcoder resume
```

An interrupted controller also resumes from this record. A reserved but unfinished call stays charged. Another attempt needs its own reservation. Interrupted checkpoint and integration operations reconcile the expected Git object. Do not move the private workspace or edit the policy mid-mission.

## Troubleshooting

If a client is missing, inspect `goshcoder clients` and check the [installation paths and pinning instructions](../PROVIDERS.md#pin-and-test-a-client). A failed probe can name the first missing option. Confirm the account and model with the vendor before a live test.

### Diagnose a stop

| Symptom | Action |
| --- | --- |
| Planning stopped at `planned` | Read `plan` and authorize it explicitly. |
| Workspace busy | Wait for the other writer. Read status or request pause from a second terminal. |
| Request cap reached | Inspect `usage`. To approve two more requests use `goshcoder extend-requests 2`, then resume. Role and spending caps remain unchanged. |
| Policy changed | Restore the exact original policy. Use a fresh mission for different settings. |
| Baseline cannot run | Check namespaces, tool availability, checkout filters, permissions and the command. |
| Repeated rejection or unavailable provider | Inspect `events`, `review` and the relevant transcript. A terminal blocked mission needs a new plan. |
| Invalid journal | Stop writers and back up the entire private repository. Use `recover` only for a complete event just beyond the published head. Restore a complete backup for corruption or missing records. |

Use `cancel` for a permanent stop. If no controller is active, use `run` to record the cancellation. A branch update that already happened is reconciled first. Export any accepted work before using `archive`. Archival moves terminal mission records to `archive/<id>` inside the private repository. Keep the complete repository, including its objects and refs, for inspection.

![Paused mission with two assignments and a retained amendment](screenshots/progress.png)

## Browse archived missions

In the private workspace dashboard press **a**. Use Up or Down to select a saved mission, then Enter to inspect it. The list of mission IDs stays fixed until you press **r** to refresh. Press Esc to return.

Press **/** in the archive list to search by ID, state, saved objective or amendment. The search includes text beyond the preview. Type or paste a single line up to 128 bytes and press Enter to apply it. Esc cancels an edit. To show all records again, press **/**, Ctrl+U and Enter. Refresh keeps the current filter.

| Key | Archived evidence |
| --- | --- |
| 1 | Original objective, amendments, mission ID, state and request count |
| 2 | Last plan |
| 3 | Verification report |
| 4 | Review |
| 5 | Latest model exchange. Use `[` and `]` for older and newer exchanges. |
| 6 | Baseline report |
| 7 | Decisions. Use `[` and `]` to browse, **e** to inspect evidence and **l** for latest. |

Tab cycles through views. Use j and k or Page Up and Page Down to scroll. You can inspect an archive while another mission is active. For older records without a saved objective, GoshCoder shows the current objective only if the policy matches. Otherwise check the archived plan.

To restore a finished record, press **Shift+R**, verify the full mission ID and commit, then press **Ctrl+Y** separately. Restore requires an empty mission slot, a valid journal, the original policy and the expected local target. It moves the selected record back to `mission/`. The mission remains finished. No model runs and no Git branch moves.

A merged record also needs its accepted source, check and verdict. Keep the complete archive intact.

![Reading the original input to a scripted reviewer in an archived mission](screenshots/archive-transcript.png)
