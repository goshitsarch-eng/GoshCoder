# Verify documentation claims

Start with the claim, not the desired conclusion. Identify the exact behavior, platform, version and configuration involved. Inspect the implementation and tests, then choose evidence that can actually support the claim.

For a command, record the command, exit code, relevant output and environment. For a user workflow, record the steps, expected result, actual result and screenshot when useful. For a benchmark, record hardware, operating system, software version, configuration, corpus, methodology, measured results, limitations, date, commit or release identifier and reproduction instructions.

Use `docs/evidence` or the configured evidence directory. Start from the GoshDocs evidence template. Link the evidence record from the claim it supports. Keep artifacts inside the project so another reviewer can inspect them.

The validator checks record structure and references. It does not establish that a claim is true. A missing test, an unexamined platform or a failed reproduction remains a limitation even when the evidence file exists.

When updating a claim from Planned or Implemented but unverified to Verified, record the transition and link the new support. Do not promote a state only because code was added, a build passed or another AI model agreed with the description.