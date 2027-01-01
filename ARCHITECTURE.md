# Controller and evidence

The native program is one Foundation package. CLI commands and dashboard workers use the same transition table and event store. The POSIX shim in `native.c` handles the workspace lock, input detachment, process cleanup, platform selection and terminal signals. It makes no engineering decisions.

## From objective to branch

1. The controller resolves a local source revision, imports reachable Git objects and prepares an isolated bare repository. The workspace path and policy contents contribute to a fingerprint. Setup binds the base and original input to a randomly seeded journal.
2. A disposable checkout establishes the baseline. The Lead receives selected files, read-only references, the objective, check and diagnostic excerpt. Lines starting with `TASK ` or `TASK: ` define ordered assignments. A plain plan becomes one assignment. With `policy/single-task`, the controller groups all steps into one assignment and keeps the entire plan. The operator approves the stored plan digest.
3. Each worker call has a prior reservation. The Coder proposes a JSON object keyed by path with full text values. Omitted files stay unchanged. Null requests a permitted deletion. The controller stages proposed blobs using a private index. It rejects paths outside policy and checks the actual Git diff.
4. Verification checks the materialized scoped files and runs the operator command in a disposable snapshot. A successful intermediate tree is retained under `refs/gosh/tasks/`. Every subsequent task receives the previous checkpoint and the original plan. A later task can confirm an already implemented change, but the controller runs the check again. These milestones are provisional until the combined review.
5. The reviewer sees the original content, combined candidate, Git diff and verification evidence. Only a successful response containing exactly `APPROVE` after trimming permits checkpointing. Corrections return to the Coder. An `OBJECT ` response or repeated failure can request a decision. A decision only supplies guidance. It cannot approve a candidate.
6. The controller checks the plan, policy, verification and review digests, tree and parent again before moving local main with a compare-and-swap. Export verifies the original revision and creates a new branch without changing the source index.

## Persistence and concurrency

Each numbered event includes the previous digest. The controller publishes the event before replacing the head. Replay checks the sequence, transitions and hashes. A complete single pending event can be reconciled. The read-only JSON event observer uses the same transition and digest checks. It replays only on a published head change, checks continuity against its previous head and buffers each new batch until the final digest matches. A pending entry cannot become a notification or a grant. The controller and status projection share the reservation calculation. Inspection never books a request. Reservation events survive interruption. The sequence identifies each dispatch and its input, output and available usage. Separate process calls rebuild context from the policy, approved plan, current assignment, checkpoint and feedback. The latest report and review are views of current work. A revision invalidates earlier acceptance.

Before project authorization, an `asking` event reserves a Lead call and binds the operator question by digest. An `answered` event restores the same plan digest and records either the reply digest or a failure. Replay verifies the private question and successful answer, then returns to `planned`. Only subsequent questions on this plan receive successful turns as context. An amendment resets that context. No discussion event grants authority.

Tasks within a project journal run in order. Separate authorized projects can run concurrently as described below. The simple paired-file policy can run two workers in a bounded pool before combined verification. A terminal worker dispatches the same CLI under the controller lock. Read-only panels do not own transitions. Stop and pause requests are cooperative.

A project revision binds the proposed files, baseline, current test summary, review and feedback. A request extension preserves the binding. A mismatch stops the next retry before dispatch. Older journals lack this additional check. Restore the original files before resuming. A fresh proposal still needs verification and review.

## Assurance

The compiler enforces ownership and distinguishes candidate, verified and reviewed values. Trusted package code can construct those values. The controller must validate provenance and current evidence. The runtime reports process results. The OS enforces filesystem and network isolation for sandboxed children. Provider identity, response truth and service charges still depend on external systems. See [security boundaries](SECURITY-REVIEW.md).

## Context and review

Project review starts with the objective, amendments, assignment lines, approved checks, relevant files, combined diff and controller evidence. It excludes the free-form planning conversation. The Lead normally performs review on a fresh call. This separation provides another assessment by the same model. A separate reviewer is optional.

For each passing project candidate, replay locates its testing and optional confirmation events. The controller reconstructs the accepted summaries from complete gate logs before review, checkpoint, integration and export. Amendments invalidate the candidate verdict and require new authorization. Archived JSON reports are read-only summaries. Their hashes record earlier decisions. Use `status --json` for current validity.

Optional [profiles](CONFIGURATION.md#choose-how-often-the-lead-reviews-work) schedule interim reviews. The controller records an intermediate result separately from final acceptance. Approval at this point creates a provisional task reference, clears the temporary verification status and advances one assignment. The final gate and cumulative review remain mandatory when configured. A failed check or rejected review leaves the previous provisional reference in place.

## Reusing work after the source advances

Reconciliation checks the merged record and compares Git entries at the old base, accepted tree and current source. Identical incoming edits and untouched paths drop out. Any overlap requires fresh coding with the previous diff and new source. Otherwise a journaled transfer plan can move directly from authorization to a generated tree. Verification, review, checkpoint and integration still apply. The new workspace has separate spending limits and a separate journal. An amendment invalidates the shortcut.

## Working on independent assignments

A single journal orders dependent tasks. For independent work, create one project workspace per assignment from the same source and base. Give each a disjoint writable scope, its own acceptance checks and its own limits. Inspect each plan and authorize it. Separately, create an integration workspace with the combined objective, a scope covering those paths and a check for the whole change. Leave that workspace at the draft stage.

Run these commands in the integration workspace, substituting the actual absolute paths.

```sh
goshcoder parallel 2 /work/fees /work/discounts
goshcoder setup
goshcoder step
goshcoder plan
```

The worker count ranges from 1 to 4 for 2 to 16 projects. The controller checks each base, repository and scope before launch. Each worker invokes the same controller under its normal lock at the observed journal head. All projects retain separate budgets. Allow for their **sum** plus the integration mission. Inspect progress in each child's workspace. Pause or cancel individual children there. If one stops, the other submitted jobs can finish. Correct the blocker and repeat the command. A completed child incurs no further model requests.

The controller gathers verified changes in argument order. Changes stay in a draft until you inspect and authorize the combined plan. Run `goshcoder authorize` and `goshcoder run` in the integration workspace. The controller builds a single tree, runs the integration checks and requests a fresh review. Only the integration result should be exported. If paths overlap, use ordered assignments in one workspace instead. A pre-edit conflict must be resolved within the relevant child before combining results.
