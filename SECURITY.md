# GoshCoder security policy

## Supported versions

Security fixes are applied to the current 2.4.x release line. Older release lines are not maintained with separate security updates. Upgrade to the latest 2.4.x release before reporting a defect that may already be fixed.

The published binaries cover the platform matrix in the [README](README.md#supported-platforms). A source build from an unsupported toolchain or platform may behave differently. External coding agents, model providers, gateways, and MCP servers have their own supported versions and security policies.

## Reporting a vulnerability

Report suspected vulnerabilities privately. Use GitHub's private vulnerability reporting from the repository's Security tab when it is available. If that option is not available, open a minimal public issue asking the maintainers for a private contact method; do not include exploit details, credentials, private source code, or other sensitive material in the public issue.

Include the affected GoshCoder version and commit, operating system, installation method, relevant configuration with secrets removed, reproduction steps, and the security impact. If the issue involves an external coding agent or provider, identify its version and whether the behavior also occurs when that component is used directly. Do not test against other users' accounts, repositories, or provider quotas.

## Response and disclosure

Maintainers will review reports for reproducibility and scope before agreeing on remediation and disclosure. No fixed response or remediation time is promised. Keep the report private until a fix or mitigation is available and coordinated disclosure has been agreed.

If a report is not a GoshCoder vulnerability, maintainers may redirect it to the relevant provider, agent, or upstream project. Credit is given when requested and appropriate, unless the reporter asks to remain anonymous.

## Security boundaries

### Workspace and process boundaries

GoshCoder's built-in file, shell, and web tools operate in the selected workspace. External coding agents are separate processes with their own permissions, credentials, and sandbox behavior. GoshCoder cannot make an external agent more restrictive than that agent permits.

The default external-agent permission mode is `ask`. `full` permissions explicitly disable the agent's approval prompts or select its allow-everything mode. Only the user can enable this mode; a repository or environment variable cannot do so. It should be used only in a disposable checkout, container, or similarly isolated environment. Planning and read-only Advisor consultations are intended to remain read-only, but their enforcement depends on the selected agent's capabilities.

### Repository trust

A repository's `.goshcoder/`, `.pi/`, `.agents/skills`, prompts, system instructions, and `.mcp.json` are untrusted until the user grants project trust. Trust is recorded per repository root in the agent directory. Granting trust permits the repository to influence prompts, load MCP servers, and provide project configuration. Review those files before trusting a clone, and use `goshcoder trust off` to revoke trust.

### Credentials and local data

Credentials are stored in `auth.json` in the GoshCoder agent directory. The file uses pi-compatible encoding. On Unix it is written with mode `0600`. On Windows it is stored under the user's profile and inherits the profile's access controls; GoshCoder does not apply a separate access control list. The file is not encrypted on either platform. Malicious software running as the same user may be able to read it, just as it may read other user files.

Configuration exports omit credentials and session secrets. Session transcripts and exported HTML or Markdown can still include source code, prompts, tool output, and secrets, so they must be reviewed before sharing. The installer verifies release archives against the published `checksums.txt` before installing, but it does not establish the safety of a source build or of a third-party tool that GoshCoder launches.

### Network and provider access

Direct provider calls send prompts and relevant context to the configured provider. External coding agents communicate with their vendors under their own protocols and terms. Auto Mode sends structured decision requests to TypeSafe or OpenRouter and can send summarization requests to the configured summarizer. `decision.allowShadowExternal` must be enabled before shadow evaluation sends historical session content to an external provider.

MCP servers are user-configured programs or remote services with their own trust and data-access boundaries. GoshCoder does not sandbox them. Provider failover does not bypass provider limits, scrape undocumented quota endpoints, or extract subscription credentials.

### Automation and publication

Auto Mode separates discretionary recommendations from deterministic enforcement. Rust policy validates lifecycle transitions, profile and phase compatibility, permissions, billing pins, budgets, audit results, and approval bindings. A malformed or contradictory review fails closed rather than becoming approval.

Git automation records agent-owned file provenance and leaves pre-existing dirty human files alone. Publication requires explicit repository, remote, and branch authorization, verification, applicable Advisor approval, clean secret scanning, and a safe fast-forward relationship. It does not force-push. These are implementation controls, not a guarantee that every possible secret, unsafe change, or compromised dependency will be detected.

## Verification

CI runs formatting, Clippy with warnings denied, ordinary and hermetic tests, installer validation, release-archive builds, an installer round trip, and `cargo audit`. The hermetic test run sets deliberately invalid AWS credentials to expose accidental use of the host's cloud identity. See the [testing guide](docs/testing/index.md) for commands and scope.

The repository also contains regression tests for permission boundaries, secret blocking, workspace trust, Git publication safety, billing isolation, and lifecycle invariants. These tests use fixtures and stand-ins. They do not replace an independent security assessment or prove behavior against a malicious provider, compromised dependency, hostile repository, or malicious local user.

Known verification gaps are recorded in [docs/limitations/index.md](docs/limitations/index.md#verification-gaps), with machine-readable evidence under [docs/evidence/](docs/evidence/index.md). Report discrepancies between documented and observed security behavior through the private reporting process above.