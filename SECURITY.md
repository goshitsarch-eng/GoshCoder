# Report a security issue

## Supported versions

Include the exact output of `goshcoder version` in a report. The current release is 4.1.0. Identify older releases and Foundation previews explicitly because their routing and workspace formats differ.

## Reporting a vulnerability

Use a private channel to the maintainers. Include the platform, build identity, steps using a disposable project, expected result and observed behavior. Exclude secrets, real source code and account information.

## Response and disclosure

Keep details private while the maintainers assess the report. Coordinate any disclosure with them. If a credential was exposed, revoke it through the provider before sharing a sanitized reproduction. Never publish a sensitive transcript or private workspace in an issue.

## Security boundaries

Read the [security boundaries](SECURITY-REVIEW.md) before connecting a provider or running a project check. Treat the configured client, its dependencies and the receiving model service as recipients of the data you send.
