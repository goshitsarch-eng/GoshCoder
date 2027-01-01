# Monitor and recover a mission

After [configuring a workspace](../CONFIGURATION.md), open a second terminal in that workspace. Run `goshcoder tui`. The controller continues in the first terminal. You can also start it from the dashboard.

## Navigate the terminal

Press `/` to search commands. Select one with the arrow keys and Enter. Read any confirmation and press Ctrl+Y to approve it, or Escape to return. Confirmation is bound to the displayed mission. Use `/start` for setup, `/step` for planning, then inspect the plan before `/authorize` and `/run`.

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
| q | Exit the dashboard |

Set `NO_COLOR=1` to suppress colors. Use a terminal of at least 42 columns by 12 rows. Some combined characters and emoji can occupy different cells in different terminals. Use CLI panels for copyable text.

The wizard edits simple local policies in a private bare repository with a local main branch. Choose the Lead and Coder first. The Advisor and Arbitrator are optional. In the objective editor, Ctrl+J inserts a newline, Ctrl+P and Ctrl+N browse up to 16 prompts in this session, Escape retains a draft and Enter applies the field. Review the policy and use Ctrl+S to save. Advanced policies are read-only in the wizard. Configure project files and verification in the workspace before setup.

![Editing a two-line objective in a local policy](screenshots/editor.png)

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

## Diagnose a stop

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
