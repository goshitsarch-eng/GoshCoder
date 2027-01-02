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

A non-streaming answer with a top-level error or a conflicting message
role cannot become a proposal or review verdict. Some local gateways omit
the role. If supplied it must match the adapter, including `model` for
Gemini and Vertex. Only completed assistant text can supply a verdict.

After a `resolve-first` decision, the local Chat Coder receives a complete
proposal schema even if `policy/structured` is absent. It must return every
requested path. A literal splice still uses its own find and replace schema.

The controller posts to `127.0.0.1` on the selected port (1024 to 65535).
Use dedicated, unmetered local servers. A loopback server could forward
requests elsewhere. Check its operator and routing configuration.
Loopback calls default to 60 seconds. Set `policy/local-timeout` to the
per-call deadline in seconds (1 to 600) before setup for slower local models.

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
Vertex, Bedrock and Azure also support direct
connections as described below. A local provider assertion cannot prove
the identity of a remote service.

## Retry on a local replica

For a project with `policy/models`, you may list a second loopback port for the same pinned model on a role's existing adapter. Put one role and port per line in `policy/standby` before setup. For example, `coder 18153` routes eligible retries to port 18153. Use a different port from the primary, between 1024 and 65535. Allowed roles are `lead`, `coder` and a separately configured `advisor`. Shared review uses the Lead route.

A retry after a transient connection or transfer failure, HTTP 408, 429, 500, 502, 503 or 504 can use this port. Each attempt reserves another request. Access denial, malformed results and model mismatches never authorize a route change. Keep account and cost terms identical on both ports.

## Set limits by role

An optional `policy/inference` file gives each HTTP role a request byte
limit, output token limit and timeout in seconds. Add `stream` as the
last field to request streaming Chat Completions. For a local Chat
Completions Lead and an Ollama Coder, an example is

```text
lead 262144 2048 120
coder 131072 8192 180
advisor 65536 512 45 stream
```

The Reviewer still uses the Lead's connection when `policy/advisor` is
absent. Its explicit `advisor` row gives it a smaller response budget.
Omit that row to inherit the Lead's settings. The same rule applies to
the shared Arbitrator. Roles with their own connection and no row keep
their normal defaults. Configure these settings before setup.

- Request sizes range from 1 to 1,048,576 bytes. The check covers the
  final JSON body, including instructions, escaping and any schema.
  Set a conservative limit for the model's context window. This measures
  bytes, which can differ considerably from the model's token count.
- Output limits range from 16 to 131,072 tokens. The controller sends the
  protocol's generation limit, such as `max_completion_tokens` for Chat
  Completions or `options.num_predict` for Ollama. It requires the selected
  model identity, successful completion and consistent usage from roles
  with an explicit or inherited row. Missing counts, an overrun or a
  partial response cannot become a patch or approval.
- Timeouts range from 1 to 600 seconds and replace the connection's normal
  request deadline. A paid role cannot exceed either global size limit in
  `policy/tokens`. A rejected request can consume its reservation even
  when a size check prevented network access.
- Rows are supported for HTTP adapters except `@mistral-local` Conversations.
  Do not add rows for installed clients or shell commands. The optional
  `stream` field is supported only by `@openai-local` and direct `@chat`.
  Use a server that implements the corresponding protocol fields.

The controls follow the [OpenAI Chat Completions API](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)
and [Ollama API](https://github.com/ollama/ollama/blob/main/docs/api.md),
checked via Context7 libraries `/websites/developers_openai_api` and
`/ollama/ollama`.

## Stream Chat Completions

Create an empty `policy/stream` file before setup to enable server-sent
events for every `@openai-local` call, including retries on authorized
standbys. To enable only one role or stream a paid OpenAI Chat
Completions request, use the `stream` field in `policy/inference`. The
local flag alone cannot enable streaming for a paid connection.
GoshCoder requests `stream: true` and `stream_options.include_usage: true`.
Check that your server implements this subset before opting in.

- Send one UTF-8 `data:` line per event, separated by a blank line. LF,
  CRLF and comment lines are supported. The limits are 64 KiB per line,
  16,382 response lines and 1 MiB of response data per request.
- Include a stable, nonempty completion `id`, the requested `model` and
  any local gateway `provider` pin in every JSON event. Send one text choice
  at index zero, with assistant deltas and a final `finish_reason` of `stop`.
- Then send an event with empty `choices` and `usage` containing integer
  `prompt_tokens`, `completion_tokens` and their sum in `total_tokens`.
  Finish with `data: [DONE]` and a blank line.

The client validates events as they arrive and buffers the assembled text
privately. A complete response, HTTP 200 and a clean transport exit are
required before any text can become a plan, patch or review. Interrupted
streams, tool requests, refusals and identity changes fail the attempt.
A failed attempt still consumes its reservation and can lack usage data.
There is no live display of partial tokens. A separate watcher aborts the
streaming curl process when a stop request arrives, even when the server
has sent no data or only part of a line. The provider may continue processing.

## Opt in to direct HTTPS

These adapters are experimental. Offline tests cover request encoding,
response validation and policy checks. Live vendor accounts and pricing
have not been verified. Set an account-side spending limit first.

| Adapter | Exact origin | Header file uses |
| --- | --- | --- |
| `@responses`, `@chat` | `https://api.openai.com` | Bearer authorization |
| `@vertex` | `https://REGION-aiplatform.googleapis.com` | Google bearer authorization |
| `@bedrock` | `https://bedrock-runtime.REGION.amazonaws.com` | Bedrock bearer authorization |
| `@azure` | `https://RESOURCE.openai.azure.com` | `api-key` or Bearer authorization |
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
   bounds the entire serialized HTTPS request in bytes (1 to 1,048,576).
   The second bounds generated tokens per HTTPS request (16 to 131,072).
   Choose values supported by the model. These limits do not count input
   tokens or govern loopback or installed clients.
3. Set `policy/finance` as described below. Every direct route requires a
   positive per-call reservation.
4. Use a trusted credential manager to supply a regular file containing the
   required HTTP header outside the project and mission workspace. Use a
   canonical absolute path without symlinks, mode 400 or 600. Set
   `GOSHCODER_LEAD_RESPONSES_HEADERS` to that path. For providers other than Azure,
   Vertex and Bedrock use
   `GOSHCODER_ROLE_ADAPTER_HEADERS`, with uppercase role and adapter names
   and no `@`. Inherited roles use the Lead's variable. Only curl needs
   the header contents. Keep that file private and unchanged during a mission.

The controller runs system curl without proxies, user configuration or
redirects. It accepts one complete text reply, with a default 60-second
HTTP deadline and bounded capture. Direct streaming is opt-in for `@chat`.
The controller never executes model tool calls or changes providers
automatically. A stop request may wait for the in-flight call.
Use a model ID that the provider returns unchanged. Aliases that resolve to a
different snapshot and Gemini replies with a different `modelVersion` fail
validation. An HTTP 401 or 403 means the service denied access. A 429 means
the service rate-limited the request.

### Use an Azure OpenAI deployment

Use `@azure` for the public Azure OpenAI v1 Responses endpoint. Configure the
expected **response model ID** separately from the **deployment name** that
Azure accepts in requests. For example, with a local Coder already set up,
replace these sample resource, snapshot and deployment names with your own.

| File | Example content |
| --- | --- |
| `policy/lead` | `@azure model-test https://team-west.openai.azure.com` |
| `policy/models` first line | `lead @azure model-test team-west.openai.azure.com release-42` |
| `policy/models` second line | `coder @openai-local builder` |
| `policy/tokens` | `262144 4096` |

The resource must match in both files. Use one lowercase DNS label of 2 to 63
ASCII letters, digits or internal hyphens. Punycode, other domains, ports,
paths and queries are rejected. This adapter accepts deployment names up to
64 characters using letters, digits, underscores, dots and hyphens. Do not
start with a dot or hyphen, or end with a dot. Two roles cannot assign
different model identities to the same deployment on the same resource.

Set `GOSHCODER_LEAD_AZURE_TEAM_WEST_HEADERS` to the private header file
path described above. Use the uppercase resource name with each hyphen
replaced by an underscore. Set the variable separately for each explicit
role and resource. There is no generic key fallback. The file should contain
one `api-key` header or an `Authorization` header with a valid Microsoft Entra
bearer token. Supply and renew the credential externally.

Set a positive per-call reservation in `policy/finance`. Optional ceilings
for this example are `@azure`, `provider.team-west.openai.azure.com` and
`model.model-test`. An inherited Reviewer uses the Lead's connection.
The controller posts to `/openai/v1/responses` with `model` set to
`release-42`, `store: false` and the output limit. Check Microsoft's
data retention terms before sending source. A valid result must name the
pinned model, finish one assistant text message and report consistent input,
output and total token counts. The output count must stay within the
configured ceiling. Rejected responses can still incur charges.
The controller retains available token counts for HTTP 200 responses and keeps the reservation even when validation fails.

Protocol references include [Microsoft's Responses guide](https://learn.microsoft.com/en-us/azure/foundry/openai/how-to/responses),
the [Azure OpenAI REST specification](https://learn.microsoft.com/en-us/rest/api/microsoft-foundry/azureopenai/responses)
and [Microsoft Entra authentication](https://learn.microsoft.com/en-us/azure/foundry/foundry-models/how-to/configure-entra-id)
from Context7 library `/websites/learn_microsoft_en-us`. Offline tests use
a simulated service in a network-isolated Linux environment.

### Use regional Vertex AI and Amazon Bedrock

These routes connect to public regional inference services. This two-model
example uses **placeholder** model IDs, a Google Cloud project ID and a pair
of regions. Pick models and regions authorized for your own accounts before
running setup. Check model availability and data residency requirements with
each provider. The adapter never selects a region automatically.

| File | Example content |
| --- | --- |
| `policy/lead` | `@vertex model-1 https://us-central1-aiplatform.googleapis.com` |
| `policy/coder` | `@bedrock vendor.model-v1:0 https://bedrock-runtime.us-east-1.amazonaws.com` |
| `policy/models` first line | `lead @vertex model-1 us-central1-aiplatform.googleapis.com team-west` |
| `policy/models` second line | `coder @bedrock vendor.model-v1:0 bedrock-runtime.us-east-1.amazonaws.com` |
| `policy/tokens` | `262144 4096` |

Configure positive Lead and Coder reservations in `policy/finance`. Optional
ceilings can target `@vertex`, `@bedrock`, `provider.HOST` or `model.MODEL`.
Do not send account keys in policy. Supply each of these variables as a
**path** to a separate private file with one `Authorization: Bearer` header.

| Example variable | File contains the header for |
| --- | --- |
| `GOSHCODER_LEAD_VERTEX_US_CENTRAL1_TEAM_WEST_HEADERS` | A Google OAuth access token for the selected project |
| `GOSHCODER_CODER_BEDROCK_US_EAST_1_HEADERS` | An Amazon Bedrock API key for the selected account and region |

Use uppercase role, service, region and (for Vertex) project. Replace each
hyphen with an underscore. The shared Reviewer uses the Lead's variable.
Renew bearer credentials externally. No SDK profile, metadata service,
SigV4 signing or generic credential fallback is used.

**Vertex AI** calls `generateContent` under
`/v1/projects/PROJECT/locations/REGION/publishers/google/models/MODEL`.
Use a Google project ID with 6 to 30 characters. The returned `modelVersion` must
match the request exactly. Aliases that resolve to a different ID fail.
Only a single model text part with a successful `STOP` can become a result.
Candidate and thinking tokens both count towards output usage.

**Amazon Bedrock** calls `/model/MODEL/converse`. Supply a regional base
model ID of the form `vendor.name` or `vendor.name:0`. Each name component
allows lowercase ASCII letters, digits and internal hyphens. ARNs and
cross-region inference profiles are excluded. The authenticated HTTPS
origin and request path select the model. Converse normally omits the
model ID in its response, so there is no independent model confirmation.
A conflicting returned ID fails validation. Only a single assistant text
block with `end_turn` is accepted.

Both adapters require consistent provider token reports. Tool requests,
truncated text, unexpected cache charges on Bedrock and incomplete results
cannot approve work. The controller keeps the reservation and available
token evidence on rejected turns. Region names must match the reviewed
regional endpoint lists in `src/regional.fn`. Global and custom endpoints are
excluded. Offline tests replace curl inside a private Linux network namespace
and run both Lead/Coder combinations. They cannot verify account access,
real model availability, pricing or vendor-side routing.

Protocol checks used Context7 libraries
`/websites/cloud_google_vertex-ai_generative-ai_reference_rest_v1beta1`
and `/websites/aws_amazon_bedrock`, followed by the official
[Vertex v1 API](https://cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1/projects.locations.publishers.models/generateContent),
[usage metadata](https://cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1/GenerateContentResponse),
[Vertex locations](https://cloud.google.com/vertex-ai/generative-ai/docs/learn/locations),
[Converse API](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html),
[Bedrock API keys](https://docs.aws.amazon.com/bedrock/latest/userguide/api-keys-use.html)
and [Bedrock endpoints](https://docs.aws.amazon.com/general/latest/gr/bedrock.html).

## Inspect installed clients

Run `goshcoder clients` or `goshcoder clients --json` outside or inside
a workspace. This reads file metadata without starting any client.
It checks absolute directories on `PATH`, following up to eight launcher symlinks,
and skips empty, relative and overlong entries. On Linux and macOS, when
no executable matches, it also checks `~/.local/bin`, `~/.npm-global/bin`,
`~/.bun/bin`, `~/.cargo/bin` and `~/bin`, then `~/.opencode/bin` for OpenCode
or `~/.codex/packages/standalone/current/bin` for Codex. Grok also checks
`~/.grok/bin`. Vibe checks the standard `mistral-vibe` tool environments
under `~/.local/share/uv/tools`, `~/.local/share/pipx/venvs` and
`~/.local/pipx/venvs`. These matches
have JSON source `HOME`. The inventory accepts
up to 256 entries and 32 KiB of PATH text. In JSON, `installed` means a
regular file matched the command name. `available` means the operating
system also reports it executable. Check the reported canonical path
before trusting a match. A launcher can still lack dependencies.

The inventory looks for Codex (`codex`), Claude Code (`claude`), Muse Code
(`muse`), Gemini CLI (`gemini`), GitHub Copilot CLI (`copilot`), Antigravity
(`agy`), OpenCode (`opencode`), Kimi Code CLI (`kimi`), Mistral Vibe (`vibe`),
Kiro CLI (`kiro-cli`), Devin CLI (`devin`) and Grok Build (`grok`).
Linux supports all twelve dispatch routes. macOS supports Codex and
Claude Code. On Windows, PATH discovery reports local launchers as
`unsupported-host` and leaves them unavailable for dispatch. Authentication remains
unknown for all clients. Neither inventory nor inspection checks sign-in.

Review the client **and the policy in a trusted workspace** before
checking the pinned executable. Use the appropriate command below.
Append `--json` for machine-readable results.

| Command | Executable pin | Inspection arguments |
| --- | --- | --- |
| `goshcoder clients probe` | `policy/codex` | `--version`, `exec --help` |
| `goshcoder clients probe claude` | `policy/claude` | `--version`, `--help` |
| `goshcoder clients probe gemini` | `policy/gemini` | `--version`, `--help` |
| `goshcoder clients probe copilot` | `policy/copilot` | `--version`, `--help` |

For the [additional Linux clients](#additional-linux-clients), use
`goshcoder clients probe COMMAND` with a pin in `policy/COMMAND`.
The probe uses `--version` and help for `muse exec`, `opencode run`,
`kiro-cli chat` or the top-level executable. Each has a 20-second limit.

Only the selected row uses the pin. Other rows show passive inventory matches.
Codex and Claude probes allow three seconds per invocation. Gemini and
Copilot probes allow twenty seconds. All use a 64 KiB capture limit,
a temporary home and a system PATH. The program runs as your user.
Choose a trusted installation that others cannot modify.

- `invalid-pin` means the executable or digest could not be verified.
- `probe-failed` means inspection failed or the version did not match
  the expected format for that client.
  Numbered prereleases such as
  `0.172.0-alpha.2`, `-beta.1` or `-rc.1` are also recognized.
- `unsupported-version` means the advertised options lack a required flag.
- `flags-advertised` means the help lists the base options. Schema support
  is reported separately. Check for `structured: advertised` before
  enabling structured Coder requests.

The probe exits with status 1 if it cannot establish base flag support.
Help text cannot verify runtime behavior or read-only enforcement.
The four adapters in the inspection table have a 120-second invocation deadline. Pausing or cancelling
a mission can wait for the current call. Each call starts fresh.

### Pin and test a client

The [guided wizard](docs/guide.md#guided-setup) records the executable path and
SHA-256 fingerprint for you. Select a detected client, check the path, then
confirm a model. Use Tab for the fingerprint. The wizard only suggests a
profile when its directory exists. Use a dedicated profile that you trust.
Once saved, you can go straight to `goshcoder clients probe codex` in the
private workspace if you chose Codex.

For manual setup, run `goshcoder clients` in a private workspace **before setup** and
review the executable you intend to trust. These commands pin Codex,
inspect the pinned executable, then send a small test to the specified model.

```sh
goshcoder clients pin codex
goshcoder clients probe codex
goshcoder clients test codex gpt-6-luna --live
```

For a standalone check, first create an empty private directory with a
`policy` subdirectory. Run the commands from its parent directory, the
one containing `policy`. Use a model ID offered by your account.

- **Pin** resolves the launcher, computes SHA-256 and prints the new
  `policy/COMMAND` record. It never runs the client or overwrites a pin.
  Supply `clients pin COMMAND /absolute/path` to select a different install.
  For Muse's updater, automatic pinning reads the adjacent `.muse-version`
  and selects the matching `muse-bin-VERSION`. Check the printed path.
- **Probe** runs version and help checks. For an incompatible version,
  `missingFlag` identifies the first required option missing from help.
- **Test** requires the explicit `--live` switch. **It can consume quota or
  incur charges outside the mission budget.** It checks the pin and flags,
  asks for 17 plus 25 and accepts only `42` after the usual response checks.
  Codex tests request low reasoning effort. The test reports tokens when
  available and discards its temporary workspace. It sends no objective,
  files or project instructions. It does not change roles or sign you in.

Configure any required profile or port before the live test. For example,
to use an already signed-in OpenCode 2 installation on Linux, first review
the account and profile. Use a dedicated directory without unrelated data.

```sh
goshcoder clients pin opencode
goshcoder clients probe opencode
printf '%s\n' "$HOME/.local/share/opencode" > policy/opencode-home
goshcoder clients test opencode openrouter/amazon/ergo-1.0 --live
```

For Copilot, use `clients pin copilot`, configure [its profile or local
port](#gemini-cli-and-github-copilot-cli-on-linux), then run
`clients test copilot MODEL --live`. A successful flag check alone cannot
confirm access to a model.

For Muse Code, Grok and Mistral Vibe, the command names are `muse`, `grok`
and `vibe`. For example, to check an existing Muse installation on Linux,
run `goshcoder clients pin muse` and review the selected binary, then run
`goshcoder clients probe muse`. The [connection table](#additional-linux-clients)
lists each required directory or port for live tests and missions.

## Use an installed client

Set each explicit installed role to `@codex MODEL`, `@claude MODEL`,
`@gemini-cli MODEL` or `@copilot MODEL`. The [additional Linux clients](#additional-linux-clients) use `@COMMAND MODEL`.
For example, put `@claude CLAUDE_MODEL_ID` in `policy/lead` and
`@codex CODEX_MODEL_ID` in `policy/coder`, substituting exact model IDs.
Swap the routes to reverse the roles. Leave `policy/advisor` absent
to have the Lead review the Coder, or assign a separate reviewer.
You can also pair one installed client with an HTTP role.

For each selected client, run `goshcoder clients pin COMMAND` or create
the pin file manually. Write its canonical absolute executable path and 64-character SHA-256
digest on one line, separated by a space. Use a path without whitespace.
Review the binary and its dependencies before pinning it. Keep the
installation and workspace private. The controller checks the executable
digest before dispatch and refuses a changed policy. Omit installed
clients from `policy/models`.

For Codex and Claude Code, sign in through the unmodified vendor application.
The controller forwards
`HOME` and, if set, the matching absolute `CODEX_HOME` or `CLAUDE_CONFIG_DIR`.
It passes the role instructions and context through standard input in a
temporary directory. It does not read account files or forward API keys,
OAuth tokens or the general shell environment. The temporary prompt and
response files are removed after the call. The controller reads at most
1 MiB of response data. Redirection itself has no disk quota.

### Codex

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

With two non-removable paths on `@openai-local`, the first failed check can
trigger a one-file repair. If both files received identical multiline text,
the controller compares its first nonblank line of at least eight bytes with
the original files. A unique match identifies the copy to keep.

For distinct proposals, a Python traceback naming just one writable file
can narrow the reply if the Lead also named that file in the active task.
If no writable file appears in the current trace, a unique baseline trace
can identify an original stub. The Coder receives the original file and
the latest diagnostics. A subsequent traceback can point to the other
file once. Ambiguous cases keep the full schema.

The controller rejects unexpected fields and checks the combined tree.
Both files remain subject to review. Each retry uses the ordinary budget.

### Claude Code

Use the official, unmodified executable with `--restricted` support
(version 2.1.248 or later). The client must support the flags shown by
the probe. Review [Anthropic’s terms and authentication guidance](https://code.claude.com/docs/en/legal-and-compliance)
before use. An operator authenticates directly with Anthropic and owns
all resulting charges. Running Claude Code in a product or service has
additional commercial requirements. Do not offer an intermediary sign-in
or route other users’ requests through personal subscription credentials.

The adapter requests one turn with `--print --output-format json`,
`--permission-mode dontAsk`, an empty built-in tool list, denial of
`mcp__*`, strict empty MCP configuration and disabled artifacts, hooks
and slash commands. It requests no session persistence and disables
nonessential traffic. The client can still retain some local state or
apply managed settings. This is a **trusted process**, with no independent
OS sandbox. Verify the client, its settings and the account it uses.

Only a single successful `end_turn` result with no permission denials and
an exact, single `modelUsage` key matching the selected model is accepted.
Aliases or additional models may prevent acceptance. The controller counts
reported input, cache reads, cache writes and output, including valid usage
on rejected turns. Estimates price all three input categories at the
configured input rate. A client cost field is not a verified bill.
Reservations and caps apply to `@claude` and `model.MODEL` as usual.

Project Coders return the normal text JSON proposal. Leave
`policy/structured` absent for a Claude Coder. Claude's schema option
adds a `StructuredOutput` tool, which conflicts with this one-turn
tool-free contract.

The implementation follows Anthropic’s [CLI reference](https://code.claude.com/docs/en/cli-reference),
[noninteractive mode](https://code.claude.com/docs/en/headless),
[result messages](https://code.claude.com/docs/en/agent-sdk/typescript#sdkresultmessage),
[hooks](https://code.claude.com/docs/en/hooks) and
[structured outputs](https://code.claude.com/docs/en/agent-sdk/structured-outputs).
These references were checked through Context7 library `/websites/code_claude`
and the official site. The [environment](https://code.claude.com/docs/en/env-vars)
and [artifacts](https://code.claude.com/docs/en/artifacts) references
describe the additional controls. Offline tests use simulated clients.
A live Claude session and account billing have not been verified.

### Gemini CLI and GitHub Copilot CLI on Linux

These experimental adapters require Linux user namespaces and bubblewrap
with `--disable-userns` and, for profiles, `--tmp-overlay`. Use a merged
`/usr` system. Keep the checkout, workspace and account directories
separate from one another and outside `/etc` and `/usr`.

| Role file | Pin | Additional configuration |
| --- | --- | --- |
| `@gemini-cli MODEL` | `policy/gemini` points at the executable `bundle/gemini.js` | `policy/gemini-home` holds the canonical absolute path to a dedicated `.gemini` directory |
| `@copilot MODEL` | `policy/copilot` points at the native executable | Set either `policy/copilot-home` to a canonical absolute `.copilot` directory or `policy/copilot-local` to a loopback port |

Each selected client has one configuration across roles. Use exact model
IDs. Keep `policy/structured` absent for these Coders. Use the standard
project JSON proposal or the single-file replacement text. Adapter and
model caps, token reservations and financial limits work as for other
installed roles. For example, use `@copilot 3` in `policy/caps` to allow
at most three Copilot invocations across roles.

**Gemini CLI** requires the official bundled npm installation with its
adjacent `package.json`. Install a compatible Node.js as `/usr/bin/node`
or pin the native Node executable in `policy/gemini-node` using the same
path and SHA-256 format. The launcher hash covers the entry file only.
Keep the bundle, package metadata, system tools and runtime under trusted
control. This is a different route from `@gemini`, the HTTPS API.

The controller grants directory trust only inside an empty, temporary
work directory. It requests JSON, denies every tool in an added policy,
disables extensions and limits MCP to an absent name. A successful reply
must report a single request to the exact model, zero API errors, zero
tool calls and zero file changes. Prompt, candidate and thought counts
must reconcile with the total. Thought tokens count as output.

**Copilot CLI** accepts a local OpenAI-compatible Chat Completions server
when `policy/copilot-local` contains only a decimal port from 1024 to
65535. The client receives `COPILOT_PROVIDER_BASE_URL=http://127.0.0.1:PORT/v1`
and the configured model. No account profile is mounted for this mode.
Only use an operator-trusted service. The client retains network access.

The controller disables built-in MCP servers, session sync, automatic
updates, custom instructions, client telemetry, interactive questions and
shell startup files. It supplies an explicit tool allowlist containing
only an absent name. An empty list enabled tools in version 1.0.129.
The JSON event stream must identify the same model, account mode and
successful session through completion. Unexpected events, tool requests,
active MCP servers, edits or multiple turns invalidate the answer. The
client must write single-model usage to its separate temporary directory.
Estimates use the reported input and output counts. Cache and reasoning
details are treated as subsets to avoid double-counting.

**Account and network boundary.** For either client, sign in separately
using the vendor's application if the selected route requires it. Use a
dedicated profile without hooks, plugins, custom tools, remote servers or
unrelated secrets. The controller never parses account files. The client
can read the entire selected profile and can contact the network. Review
its settings, default provider, subscription terms and billing before a
mission. A profile that depends on a system keychain, a persistent token
refresh, a host session socket or other home files may fail.

Each call runs with an empty starting environment, a temporary home,
read-only system tools and a disposable overlay for profile writes. The
working checkout and mission directory stay outside the mount namespace.
The client receives approved context over stdin. Network isolation
applies to version and help probes. During dispatch, bubblewrap limits
filesystem access and shares the host network. Response validation cannot
undo an action already taken by a client or its configuration.

**Verification.** The interfaces follow the Gemini CLI
[headless guide](https://geminicli.com/docs/cli/headless/) and
[policy engine](https://geminicli.com/docs/reference/policy-engine/),
the [GitHub Copilot CLI reference](https://docs.github.com/en/copilot/reference/cli-command-reference)
and the installed clients' help, including `copilot help providers-env`.
Context7 libraries `/google-gemini/gemini-cli` and `/github/copilot-cli`
were consulted. The Linux test suite includes simulated clients with
real filesystem isolation. To exercise trusted vendor binaries without a
vendor account or external network, run this optional contract check from
the source root after building.

```sh
python3 tests/vendor_contract.py /path/to/bundle/gemini.js /path/to/node /path/to/copilot
```

The check runs the clients inside a second private network namespace and
serves synthetic replies over loopback. Gemini CLI 0.74.1 planned and
reviewed, and GitHub Copilot CLI 1.0.129 supplied the replacement.
No tools were offered to the fixture. Live subscription sessions, actual
model reasoning and account charges remain unverified.

### Additional Linux clients

These adapters require Linux user and mount namespaces, a merged `/usr`,
`/usr/bin/bwrap`, GNU `/usr/bin/timeout` and a trusted installation.
The controller supplies an empty working directory. Neither the checkout
nor mission files are mounted. Each client sees the system runtime under
`/usr`. Keep private data, profiles and projects outside system directories.

Set a role to `@COMMAND MODEL` and use an exact model ID. For example, to
configure OpenCode as Coder in an existing, uninitialized workspace with
a different Lead, review the detected path and substitute your model name
and unmetered server port in these commands.

```sh
goshcoder clients pin opencode
printf '%s\n' 18151 >policy/opencode-local
printf '%s\n' '@opencode local/worker' >policy/coder
goshcoder clients probe opencode --json
goshcoder team --json
```

For each command, write **one** connection file. A profile requires
`policy/COMMAND-home` containing the canonical absolute vendor directory
ending in the suffix shown below. Sign in through the vendor on the host.
The overlay discards changes, including refreshed tokens, on exit.
OS keyrings and browser sign-in prompts may be unavailable. No environment
credentials, arbitrary home directory or account content enter the controller.
The vendor process can read its selected profile. Use a dedicated account
directory without plugins, hooks or automatic tools.

For a supported local route, write only a decimal port from 1024 through
65535 in `policy/COMMAND-local`. This supplies a temporary configuration
without the account mount. Use a trusted loopback service. Dispatch shares
the host network, including for local routes. Endpoint configuration does
not restrict network access. Only the help and version probes run without
a network. The optional contract tests below isolate the entire network.

| Command and exercised version | Profile suffix | Local service | Input and accepted response | Usage |
| --- | --- | --- | --- | --- |
| `muse` 1.5.5 | `/.config/muse` | None | Read-only prompt file, exec JSONL with matching deltas and final answer | Required for a model answer |
| `agy` 1.6.7 | `/.gemini/antigravity-cli` | Gemini API | One JSONL user message, matching completed steps and final response | Required |
| `opencode` 1.19.6 and 2.6.7 | `/.local/share/opencode` for OpenRouter on 2.x | Chat Completions | Standard input, JSON events with matching session and message IDs | Required |
| `kimi` 2.12.0 | `/.kimi-code` | Chat Completions | Standard input, version, assistant and resume hint | Unknown |
| `vibe` 3.2.10 and 2.26.1 | `/.vibe` on 3.x | Chat Completions | Standard input, streaming JSON and matching private export | Unknown if counters are all zero |
| `kiro-cli` 3.14.0 | `/.local/share/kiro-cli` | None | V3 non-interactive chat, plain text | Unknown |
| `devin` 3000.18.13 | `/.local/share/devin` | None | Standard input and print mode, plain text | Unknown |
| `grok` 1.0.122 and 2.0.31 | `/.grok` | Chat Completions | Read-only prompt file, one JSON result with model and turn counts | Aggregate unknown |

Use the standalone binaries for Muse and Grok. For Vibe, pin the canonical
`bin/vibe` entry point in a dedicated virtual environment. Use a system
Python or a standard `uv tool install mistral-vibe` layout. GoshCoder
mounts the environment read-only. When its Python comes from the sibling
`uv/python/cpython-*` directory, GoshCoder mounts that one runtime
read-only too. Keep both directories private. The entry point digest
does not cover the interpreter or dependencies. Vibe 2 uses the legacy
harness and requires a local port.

**Capabilities and costs.** The probe distinguishes vendor switches
(`vendorSchemaFlag`, `vendorResumeFlag`) from controller behavior
(`structured`, `continuation`). Fresh sessions prevent inherited tools,
old permissions or earlier reasoning from affecting a different assignment.
Resume a mission with the controller journal. Vendor sessions are never
resumed. A CLI flag alone cannot prove authentication, exact model routing
or tool exclusion. Kiro and Devin return plain text. Kimi and OpenCode can
omit the model in the answer. Antigravity can map a requested alias to
a preview model. Antigravity and Vibe 3 still advertise tools in some
versions. The sandbox prevents direct project writes, and observed tool
events in supported structured streams are rejected.

For project Coders, `policy/structured` requests a proposal schema with
Grok or Muse when the corresponding flag is advertised. Muse requires
the Meta provider. The controller checks the required fields and types.
Grok must also return matching structured and text results. Antigravity's
schema mode can initiate extra turns and is disabled here.

An explicit sign-in denial on a failed command, such as “login required”,
blocks repeated assignments, including paired workers and review. The reservation remains spent. Check the selected
profile using the vendor's own commands before attempting another mission.
An unclassified transport error can still trigger a bounded retry.

OpenCode with `local/MODEL` and `policy/opencode-local` uses a relay that
accepts one bounded Chat Completions POST for that model. A repeated
request fails the call. This route never mounts a profile.

OpenCode 2 with `--standalone` also accepts `@opencode openrouter/VENDOR/MODEL`
and `policy/opencode-home` instead of a port. Use the same connection type
for every OpenCode role. This route enables only OpenRouter, denies tools
and requests one build step. The local relay cannot limit remote calls.
Malformed streams have caused repeated model calls in OpenCode. Set
provider-side limits and allow for retries. When OpenCode 2 omits a token
total, the controller sums input, output, reasoning and cache counts.

Grok generates a separate
session title. Reserve for that extra call. One reservation counts a client
invocation and can include multiple internal service calls. Choose vendor
limits separately and treat missing usage as unknown.

The controller drains stdout and stderr concurrently with a 1 MiB cap on
each, exposes only byte counts during the call in `status --json`, and
validates the answer before use. A stop request aborts an active process
group. Allow time for a probe or digest check already in progress. A stable
supervisor limits a request to 120 seconds even after an abrupt controller
exit. A provider may still process an interrupted request.

**Verification.** The Linux suite exercises all eight with executable
fixtures and real isolation. These optional checks use real vendor binaries
and a scripted local responder or an empty profile. Run from the source
root with trusted binaries. No paid service or signed-in profile is used.

```sh
python3 tests/headless_contract.py kimi=/path/kimi opencode=/path/opencode
python3 tests/headless_contract.py --fault malformed opencode=/path/opencode
python3 tests/headless_contract.py --fault limit opencode=/path/opencode
python3 tests/headless_contract.py --structured agy=/path/agy grok=/path/grok
python3 tests/headless_contract.py grok=/path/grok vibe=/path/venv/bin/vibe
python3 tests/headless_contract.py devin=/path/devin
python3 tests/headless_contract.py kiro-cli=/path/kiro-cli
python3 tests/headless_contract.py muse=/path/muse
```

Hosted model execution and account refresh have not been verified.

## Set limits and reconcile charges

`policy/requests` allows 3 to 1,000 calls including planning, reviews, arbitration,
failures and retries. Verification runs separately. Optional `policy/caps`
rows contain a key and a request count. For example, `model.planner 4`
covers every use of that model and `advisor 2` covers the review role alone.
Other keys include `coder`, `lead`, `arbitrator`, adapter names and
`provider.NAME` from a matching provider pin. For an installed client, use its exact
adapter or requested model, for example `@opencode` or
`model.local/worker`. The latter is separate from `model.worker` for
accounting. The review independence check treats both as the same model.
A provider cap requires a matching `policy/models` row. Parallel missions
enforce their own limits independently. Budget for the sum of their caps.
The mission deadline is checked at action boundaries, and an in-flight
request remains subject to its own timeout.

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

`warn 75` prints a warning when a reservation first reaches 75% of the
mission ceiling. For a scoped warning use `warn.KEY PERCENT` with a matching
ceiling in the same file. For example, add `warn.lead 80` to the policy
above. Other supported targets include `warn.tokens`, `warn.@responses`,
`warn.model.planner` and `warn.provider.api.openai.com`. Use a whole
percentage from 1 through 100. `goshcoder usage` displays remaining
allocations and keeps reached warnings visible. These warnings track
reservations. Reconciled charges can differ.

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

Anthropic Messages adds reported cache writes and reads to ordinary
input. Gemini and Vertex include cached input in the prompt count and
billable thinking in generated output. The controller counts each once
and uses the configured input and output rates. It omits estimates if
additional tool use makes the breakdown incomplete. See
[Anthropic Messages](https://platform.claude.com/docs/en/api/messages/create)
and [Google usage metadata](https://aistudio.google.com/api-reference/batch-api/batch-generate-content),
checked via Context7 `/websites/platform_claude_en_api` and
`/websites/aistudio_google_api-reference`.

### Export a machine-readable usage report

Run `goshcoder usage --json` in a mission workspace. This read-only command
prints one JSON document. Its `events` array contains one row per reserved
attempt, including retries, interrupted requests and review calls. Each row
identifies the logical role and adapter. For model connections, `route`
includes the configured model, endpoint and provider pin when available,
plus any Azure deployment or Vertex project. The shared Reviewer appears
as `role: "advisor"` with `route.connection` set to `"lead"`.

| Field | Meaning |
| --- | --- |
| `knownTokens`, `missingReports` | Sum of available token reports and number of attempts missing counts |
| `reservedTokens`, `remainingTokens` | Combined token reservations and unused allocation |
| `reservedMicrousd`, `remainingMicrousd` | Reserved amounts and uncommitted mission balance |
| `estimatedSubtotalMicrousd`, `estimatedEvents` | Estimate for the subset with valid counts and rates |
| `estimatedMicrousd` | Estimated total only when every attempt can be priced |
| `actualMicrousd` | Operator-confirmed total only after settlement of every attempt |

Unknown values are JSON `null`. A confirmed zero charge remains zero.
Subscription quotas are unknown. A route describes the selected connection,
even when an attempt failed before reaching it. If policy changes,
`policyMatches` is false and the report omits unverified routes and pricing.
The output excludes prompts, model text, shell programs and credential
files. Review model and account identifiers before sharing it.

### Record confirmed charges

Use `goshcoder usage` to inspect events and `goshcoder status --json` for
reserved totals. Once a mission reaches a terminal state, record each
operator-confirmed charge with `goshcoder settle EVENT MICROUSD`.
For example, `goshcoder settle 2 5000` records half a cent for reservation
event 2. A receipt cannot be replaced or used to fund another dispatch.
The actual total stays null until every reservation has a receipt.
