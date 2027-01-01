# Choose a team and control spending

Start with two models. Give the Lead planning, review and technical decisions.
Choose a lower-cost Coder for implementation and revisions. Each review uses a
fresh request with the mission evidence. A shared Lead and Reviewer give one
model's judgment.

Inspect the objective, selected source files, project instructions, test
commands and output before allowing them to leave the machine. Planning
already sends context and can incur a charge. The subsequent authorization
covers implementation and integration. Never put credentials in policy text,
source context, prompts or test output.

## Use a local server

In the private mission workspace, configure routes **before** running
`goshcoder setup`. The following example uses the two model IDs from the
offline protocol tests. Substitute IDs and ports served by your own trusted
loopback server.

| File | Example content |
| --- | --- |
| `policy/lead` | `@openai-local planner 11434` |
| `policy/coder` | `@openai-local builder 11434` |
| `policy/requests` | `12` |

Leave `policy/advisor` and `policy/arbitrator` absent to reuse the Lead.
For a separate Reviewer, set `policy/advisor` to a third route. For an
independent tie-breaker, give `policy/arbitrator` a distinct route. A blank
file is invalid. The Coder cannot serve as Lead or Reviewer. Using the
same model name on another port still fails the identity check. A server
can alias models, so verify that your two IDs refer to distinct models.

To require a matching model in every reply, add `policy/models`.

```text
lead @openai-local planner
coder @openai-local builder
```

Each explicit HTTP role needs exactly one row when this file exists. Omit
rows for inherited roles. A fourth field names a gateway provider. The
gateway must echo that value in `provider` and the model in `model`.
Without a pin file, nonstreaming Chat Completions and Ollama accept missing model
metadata but reject an explicit mismatch.

The controller posts to `127.0.0.1` on the selected port (1024–65535).
Use dedicated, unmetered local servers. A loopback server could forward
requests elsewhere. Check its operator and routing configuration.
Loopback calls default to 60 seconds. Set `policy/local-timeout` to the
per-call deadline in seconds (1–600) before setup for slower local models.

| Adapter | Path | Pin file required |
| --- | --- | --- |
| `@ollama` | `/api/chat` | Optional |
| `@openai-local` | `/v1/chat/completions` | Optional |
| `@responses-local` | `/v1/responses` | Yes |
| `@azure-local` | `/openai/v1/responses` | Yes |
| `@anthropic-local` | `/v1/messages` | Yes |
| `@google-local` | `/v1beta/models/MODEL:generateContent` | Yes |
| `@vertex-local` | `/v1/publishers/google/models/MODEL:generateContent` | Yes |
| `@bedrock-local` | `/model/MODEL/converse` | Yes |
| `@mistral-local` | `/v1/conversations` | Yes |

The gateway supplies regional routing and any vendor-specific headers.
Azure, Vertex and Bedrock require such a gateway. A local provider
assertion cannot prove the identity of a remote service.

## Retry on a local replica

For a project with `policy/models`, you may list a second loopback port for the same pinned model on a role's existing adapter. Put one role and port per line in `policy/standby` before setup. For example, `coder 18153` routes eligible retries to port 18153. Use a different port from the primary, between 1024 and 65535. Allowed roles are `lead`, `coder` and a separately configured `advisor`. Shared review uses the Lead route.

A retry after a transient connection or transfer failure, HTTP 408, 429, 500, 502, 503 or 504 can use this port. Each attempt reserves another request. Access denial, malformed results and model mismatches never authorize a route change. Keep account and cost terms identical on both ports.

## Stream local Chat Completions

Create an empty `policy/stream` file before setup to enable server-sent
events for every `@openai-local` call, including retries on authorized
standbys. Other adapters retain their existing request format.
GoshCoder requests `stream: true` and `stream_options.include_usage: true`.
Check that your server implements this subset before opting in.

- Send one UTF-8 `data:` line per event, separated by a blank line. LF,
  CRLF and comment lines are supported. The limits are 64 KiB per line,
  16,382 response lines and 1 MiB of response data per request.
- Include a stable, nonempty completion `id`, the requested `model` and
  any configured `provider` pin in every JSON event. Send one text choice
  at index zero, with assistant deltas and a final `finish_reason` of `stop`.
- Then send an event with empty `choices` and `usage` containing integer
  `prompt_tokens`, `completion_tokens` and their sum in `total_tokens`.
  Finish with `data: [DONE]` and a blank line.

The client validates events as they arrive and buffers the assembled text
privately. A complete response, HTTP 200 and a clean transport exit are
required before any text can become a plan, patch or review. Interrupted
streams, tool requests, refusals and identity changes fail the attempt.
A failed attempt still consumes its reservation and can lack usage data.
There is no live display of partial tokens.

## Opt in to direct HTTPS

These adapters are experimental. Offline tests cover request encoding,
response validation and policy checks. Live vendor accounts and pricing
have not been verified. Set an account-side spending limit first.

| Adapter | Exact origin | Header file uses |
| --- | --- | --- |
| `@responses`, `@chat` | `https://api.openai.com` | Bearer authorization |
| `@anthropic` | `https://api.anthropic.com` | `x-api-key` |
| `@gemini` | `https://generativelanguage.googleapis.com` | `x-goog-api-key` |
| `@mistral` | `https://api.mistral.ai` | Bearer authorization |
| `@openrouter` | `https://openrouter.ai` | Bearer authorization |

For example, to change only the Lead to OpenAI Responses, set
`policy/lead` to `@responses MODEL https://api.openai.com`. Replace
`MODEL` with your exact model ID in both files. Keep the local Coder
from the example above. Set `policy/models` to the following.

```text
lead @responses MODEL api.openai.com
coder @openai-local builder
```

1. For direct routes, the fourth pin field is the exact hostname. OpenRouter
   instead requires the allowed upstream provider slug and a provider-prefixed
   model ID. Requests restrict upstream routing to that slug and disable
   fallback. These settings depend on the service honoring them.
2. Set `policy/tokens` to two integers such as `262144 4096`. The first
   bounds the entire serialized HTTPS request in bytes (1–1,048,576).
   The second bounds generated tokens per HTTPS request (16–131,072).
   Choose values supported by the model. These limits do not count input
   tokens or govern loopback or installed clients.
3. Set `policy/finance` as described below. Every direct route requires a
   positive per-call reservation.
4. Use a trusted credential manager to supply a regular file containing the
   required HTTP header outside the project and mission workspace. Use a
   canonical absolute path without symlinks, mode 400 or 600. Set
   `GOSHCODER_LEAD_RESPONSES_HEADERS` to that path. For other routes use
   `GOSHCODER_ROLE_ADAPTER_HEADERS`, with uppercase role and adapter names
   and no `@`. Inherited roles use the Lead's variable. Only curl needs
   the header contents. Keep that file private and unchanged during a mission.

The controller runs system curl without proxies, user configuration or
redirects. It accepts one complete text reply, with a 60-second HTTP deadline
and bounded capture. It does not stream, execute model tool calls or change
providers automatically. A stop request may wait for the in-flight call.
Use a model ID that the provider returns unchanged. Aliases that resolve to a
different snapshot and Gemini replies with a different `modelVersion` fail
validation. An HTTP 401 or 403 means the service denied access. A 429 means
the service rate-limited the request.

## Inspect installed clients

Run `goshcoder clients` or `goshcoder clients --json` outside or inside
a workspace. This reads file metadata without starting any client.
It checks absolute directories on `PATH`, following up to eight launcher symlinks,
and skips empty, relative and overlong entries. The inventory accepts
up to 256 entries and 32 KiB of PATH text. In JSON, `installed` means a
regular file matched the command name. `available` means the operating
system also reports it executable. Check the reported canonical path
before trusting a match. A launcher can still lack dependencies.

The inventory looks for Codex (`codex`), Claude Code (`claude`), Muse Code
(`muse`), Gemini CLI (`gemini`), GitHub Copilot CLI (`copilot`), Antigravity
(`agy`), OpenCode (`opencode`), Kimi Code CLI (`kimi`), Mistral Vibe (`vibe`),
Kiro CLI (`kiro-cli`), Devin CLI (`devin`) and Grok Build (`grok`).
Only Codex has a dispatch adapter in this build.
Other entries show `no-adapter` even when installed. Authentication remains
unknown for all clients. Neither inventory nor inspection checks sign-in.

After reviewing the client **and the policy in a trusted workspace**,
use `goshcoder clients probe` or `goshcoder clients probe --json`.
This replaces the Codex row with an inspection of the program pinned
in `policy/codex`, even if another executable appears first on PATH.
The probe runs only `--version` and `exec --help`, each with a three-second
timeout and 64 KiB capture limit. It supplies an empty temporary home
and a system PATH. The pinned program runs as your user. Use a trusted
installation that others cannot modify.

- `invalid-pin` means the executable or digest could not be verified.
- `probe-failed` means inspection failed or the version did not match
  `codex-cli MAJOR.MINOR.PATCH`. Numbered prereleases such as
  `0.172.0-alpha.2`, `-beta.1` or `-rc.1` are also recognized.
- `unsupported-version` means the advertised options lack a required flag.
- `flags-advertised` means the help lists the base options. Schema support
  is reported separately. Check for `structured: advertised` before
  enabling structured Coder requests.

The probe exits with status 1 if it cannot establish base flag support.
Help text cannot verify runtime behavior or read-only enforcement.
The adapter requests read-only execution, uses ephemeral sessions, has a
deadline without immediate cancellation and counts usage when reported.

## Use an installed client

For Codex, use `@codex MODEL`. Supply the canonical absolute executable
path and its 64-character SHA-256 digest, separated by a space, in
`policy/codex`. Use a path without whitespace. Review and pin the installed
client before use. Sign in using the client's own supported login. Omit
installed clients from `policy/models`. The dashboard forwards `HOME`
and a configured `CODEX_HOME` to the pinned client. Use absolute paths.

The controller asks Codex for an ephemeral, read-only JSON session with
shell, plugins, web search and delegation disabled. This requires a compatible
client. The operator trusts the client, its sign-in, account selection and
enforcement of those settings. GoshCoder does not independently confine the
client or certify the model behind its replies. Subscription quotas and
actual charges remain with the client. A failed invocation never selects an
API account instead. An `@native` policy executable runs in a different,
confined environment without access to a subscription login.

For project missions, an empty `policy/structured` file enables JSON Schema
requests for the Coder on `@openai-local` and `@codex`. The latter requires
a Codex CLI supporting `exec --output-schema`. Every scoped path becomes a
required field. Only paths authorized for removal can have null values.
The controller still validates the response before applying changes.

## Set limits and reconcile charges

`policy/requests` allows 3–1,000 calls including planning, reviews, arbitration,
failures and retries. Verification runs separately. Optional `policy/caps`
rows contain a key and a request count. For example, `model.planner 4`
covers every use of that model and `advisor 2` covers the review role alone.
Other keys include `coder`, `lead`, `arbitrator`, adapter names and
`provider.NAME` from a matching provider pin.

Use integer millionths of a US dollar in `policy/finance`. The example
reserves up to $0.05 per Lead call and assumes an unmetered Coder.
Replace the numbers with conservative bounds for your actual services.
The warning percentage is optional.

```text
mission 200000
lead 50000 200000
coder 0 0
warn 75
```

Each explicit role needs a per-call reservation and cumulative ceiling.
Inherited roles share the Lead's allocation unless given a separate row.
Add optional cumulative limits such as `provider.api.openai.com 150000`,
`model.planner 100000` or `@responses 150000` when those routes exist.

GoshCoder checks the reservation ledger before dispatch. Vendor rates,
cache billing, prompt size and additional account charges can differ from
your estimate. **An inaccurate reservation can understate actual spend.**
Include interrupted attempts when estimating usage. Reservations remain
charged after failure. Missing token reports stay unknown.

### Reserve tokens and estimate model costs

To cap cumulative token reservations, add a `tokens` row to `policy/finance`.
For example, the following rows extend the example above.

```text
tokens 20000 240000
rate.lead 1000 2500
```

The controller reserves 20,000 input and output tokens combined for every
dispatch, with a mission ceiling of 240,000. Failed or interrupted requests
also count. The controller refuses the next call if its reservation would
exceed the ceiling or a provider reported an earlier overrun. This cannot
cancel an already-running request or enforce a provider's internal token
accounting. Choose a conservative amount for every role, including the Coder.

The optional `rate.ROLE` row gives input and output prices in micro-USD per
1,000 tokens. In the example, the Lead's per-call dollar reservation must
cover 20,000 tokens at the higher rate, or 50,000 micro-USD. Estimates use
reported input and output counts and round up per event. The usage report
shows how many events had enough data for an estimate. Missing or inconsistent
breakdowns stay unpriced. Codex usage comes from its completed turn and
includes cached input in the input count. Rates do not model discounts,
subscription pricing or separate charges for other services.

### Record confirmed charges

Use `goshcoder usage` to inspect events and `goshcoder status --json` for
reserved totals. Once a mission reaches a terminal state, record each
operator-confirmed charge with `goshcoder settle EVENT MICROUSD`.
For example, `goshcoder settle 2 5000` records half a cent for reservation
event 2. A receipt cannot be replaced or used to fund another dispatch.
The actual total stays null until every reservation has a receipt.
