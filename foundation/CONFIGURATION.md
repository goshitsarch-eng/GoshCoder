# Local policy and providers

Create policy/ outside tracked source in a fresh bare clone. Restrict the directory to its owner. Start from tests/policy. Use only non-sensitive fixtures. Setup pins the working directory and policy contents. A change requires a fresh assignment.

| File | Meaning |
|---|---|
| objective | Requirements and acceptance criteria for the operator and Lead |
| file | Existing regular Git blob, mode 100644. Nested paths such as `Sources/Math/Result.fn` are allowed |
| context | Optional list of 1 to 16 additional read-only paths, one per line. The quoted reference block must fit in 256 KiB |
| requests | Mission cap from 3 through 100, including unsuccessful role dispatches |
| caps | Optional lines such as `coder 3` or `sandbox 5`. Accepted groups include lead, coder, advisor, specialist, sandbox, @native, @ollama and @openai-local |
| lead | Returns a plan proposal |
| coder | Returns the full replacement file on stdout |
| verify | Operator-owned check. Receives only proposed content. Exit zero means pass |
| advisor | Receives plan, before and after text and engine evidence. Return only APPROVE on success, otherwise findings |

Use relative Git paths up to 1,024 bytes and 32 components. Each component accepts up to 255 ASCII letters, digits, dots, underscores or hyphens. Leading dots or hyphens and trailing dots are reserved. References must be distinct from both assignments and each other. Review the names in `plan` before authorization. Workers, Advisor and optional Arbitrator receive the referenced base contents. The verifier receives only the candidate.

Use a distinct verification command or binary. Model adapters cannot verify code. Ordinary entries run as confined Bash fragments using macOS sandbox-exec or Debian ARM64 bubblewrap. Read the context file using `"$1"`. Allowlisted children include cat, grep and sleep. The deadline is five seconds. Captured text and files are bounded at 1 MiB. Output beyond the bound can stop the operation. Programs must handle exact text, including newlines.

## Local model adapters

Replace a role entry with `@ollama MODEL PORT` for /api/chat or `@openai-local MODEL PORT` for /v1/chat/completions. Supply an explicit model and a port between 1024 and 65535. Use separate Coder and Advisor models. Names cannot establish actual model independence.

The controller uses a non-streaming POST to 127.0.0.1 via system curl. Use only dedicated trusted local servers with no external forwarding or billing. Model calls send the full role context. They time out after 60 seconds. Local fixtures exercise all nine formats below. Live subscription coverage is limited to the separate synthetic test below. Streaming, pricing and capability discovery remain unverified. There is no automatic provider switch. Model syntax is unavailable for verification.

### Additional loopback protocols

Each adapter uses `ADAPTER MODEL PORT`. The seven extended adapters require policy/models. A loopback gateway must return the exact model in a top-level `model` field, including on protocols that normally omit it. An optional fourth pin field binds the provider, as in `coder @responses-local worker openai`. The gateway must then echo that provider in `provider`. The engine sends it in X-GoshCoder-Provider. No fallback is attempted.

| Adapter | Local endpoint |
|---|---|
| @ollama | /api/chat |
| @openai-local | /v1/chat/completions |
| @responses-local | /v1/responses |
| @azure-local | /openai/v1/responses |
| @anthropic-local | /v1/messages |
| @google-local | /v1beta/models/MODEL:generateContent |
| @vertex-local | /v1/publishers/google/models/MODEL:generateContent |
| @bedrock-local | /model/MODEL/converse |
| @mistral-local | /v1/conversations |

Extended adapters read one text result. The local gateway owns protocol-specific authentication, regional routing and required vendor headers. These are offline-tested subsets. No direct cloud authentication, general tool execution, streaming or provider discovery is enabled.

Run `./goshcoder catalog ../data amazon-bedrock anthropic.claude-opus-5` from foundation/ for historical metadata. Lookups apply the generated catalog, overrides, extras and retirements, exclude removed login routes and require exact provider and model IDs. Prices describe the historical snapshot. Catalog lookup cannot authorize spending or indicate current availability.

## Financial reservations

Optional policy/finance uses integer millionths of a US dollar. The following example reserves at most $0.01 for a Coder attempt and $0.005 for an Advisor attempt.

```text
mission 30000
lead 0 0
coder 10000 20000
advisor 5000 10000
@responses-local 20000
provider.openai 20000
warn 80
```

Include a row for every enabled role giving the per-attempt reservation and total cap. Mission cap is required. Adapter and provider caps are optional. Use the provider row only with a corresponding fourth model pin. Warning percentage is optional (1 to 100). Values up to 10¹² micro-USD are accepted. Enter zero only for a known zero-cost operation. Request caps apply independently.

Before dispatch, the controller journals the full reservation and sends X-GoshCoder-Max-MicroUSD to the local endpoint. An interrupted or failed call retains its reservation. This bounds the controller ledger. A server can ignore that header. Use only trusted unmetered fixtures until enforceable upstream billing limits exist.

After the mission reaches a terminal state, inspect `usage`. Record an operator-confirmed amount once per reservation using `goshcoder settle EVENT MICROUSD`. Receipts reference the mission and event digest and are archived with the mission. A charge above the reservation is recorded and flagged. No receipt can authorize more work. `status --json` reports `reservedMicrousd` separately from `actualMicrousd`. Actual stays null until every reservation has a valid receipt. The legacy cost field stays null. No invoice retrieval or shared account balance is implemented.

## Legacy import

Before setup, leave policy/requests absent. Run `goshcoder import /path/to/auto.json simple`. It reads profiles.simple.budget.maxCalls and prints an import token. Repeat with the token as the last argument to create the request limit. A changed limit needs a fresh preview. Existing limits and historical files are preserved. No other fields, including credentials, authorization and billing settings, are imported.

## Native subprocesses

Set a role file to `@native` and place its executable next to it, for example policy/coder.bin. Use an owner-controlled, non-symlink binary up to 32 MiB. The policy digest includes its SHA-256. The binary receives an absolute UTF-8 input filename as its sole argument. It returns UTF-8 stdout and an exit status within five seconds. It has no shell, process creation, network, project write access or home access under the native sandbox. The same interface supports an operator-provided verifier. See tests/probes/worker.fn for the contract.

Installed subscription CLIs that require account state or network access cannot use this isolated adapter directly. Do not weaken the sandbox to run them.

## Two assignments

Add policy/second-file with another permitted filename and policy/specialist with a second worker command or adapter. Each worker receives the plan, source, prior proposal, feedback and its own assigned filename. Both calls are reserved before the pair starts. Allow at least four total requests.

For paired work the original and proposal are JSON objects keyed by filename. Each worker returns just its own file contents. The controller builds the envelope, passes it to the verifier, and independently presents before and after envelopes to the Advisor. Write the verifier for this format. Both files enter one commit or neither does. A rejected pair reruns together.

## Optional arbitration

Add policy/arbitrator with a distinct program or model. Include its calls in the mission request limit. An optional `arbitrator N` line in policy/caps bounds second opinions. When the Advisor exits successfully with findings instead of APPROVE, the controller passes the original, proposal, evidence and findings to the Arbitrator. Its answer is feedback for the next implementation. The Arbitrator has no approval transition. An Advisor process error returns directly to revision.

## Foundation check

For a single .fn assignment, policy/verify can contain `@foundation-check ABSOLUTE_COMPILER_PATH SHA256`. Use the canonical path to the native foundationc executable, with no spaces, and its lowercase SHA-256 from `shasum -a 256`. A wrapper script is unsuitable. Verify the compiler's provenance before pinning it.

The engine checks the digest, then runs foundationc check against an isolated copy of the proposal under the native sandbox. This supports self-contained source without project dependencies. It does not run the proposal or test its behavior. Diagnostics enter the report and correction context. For the integration suite set FOUNDATIONC_NATIVE if your compiler is installed outside the default 1.7.10 macOS arm64 SDK and foundationc is a wrapper.

## Model pins and usage

To require an explicit model in every loopback reply, add policy/models before setup. Give each configured model role exactly one line containing the role, adapter and model, separated by spaces. For the opt-in test the pins are

```text
coder @openai-local gpt-6-luna
advisor @openai-local gemini-helium-low
```

These lines restrict model selection. The role files still supply the endpoint ports. A missing pin, changed route, absent response identifier or mismatched identifier stops that dispatch. The controller never tries another provider. Without a pin file it accepts a missing model field for compatibility but still rejects an explicit mismatch. Model metadata is a server assertion, not attestation.

Use `goshcoder usage` or panel 9. Request limits count reservations even after timeout. Token counts are optional reports from the server and may include cached or reasoning tokens. An unavailable count stays unknown. Per-dispatch token reports are derived data, never authorization or a currency ledger.

## Subscription test

The opt-in test requires an existing Codex ChatGPT sign-in and Antigravity login. It consumes account quota. Run only when authorized.

```sh
GC_LIVE_TEST=luna-helium python3 tests/live/fixture.py
```

For a four-call rejection and repair run, set `GC_LIVE_TEST=luna-helium-recovery` instead. It requests a controlled incorrect initial result, checks the real rejection and unchanged target, then retries with the original objective.

A short-lived loopback fixture invokes Codex CLI with gpt-6-luna and Antigravity CLI with gemini-helium-low. Both use low effort. Each round accepts one Coder and one Advisor request, checks each against the engine's request file and sends only a fixed synthetic task, validated source and a verification result. It cannot relay arbitrary repository data. The Advisor decides whether the literal matches the task. The engine alone updates a temporary main branch. Vendor sessions can retain data under vendor settings. No API key is accepted by the fixture.
