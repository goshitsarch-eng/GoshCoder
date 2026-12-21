# Auto Mode guide (retired)

GoshCoder 2.3.x and 2.4.x ran unattended work through Auto Mode: a decision engine, a summarizer, engineering profiles, specialist and auditor roles, and a probabilistic lifecycle. GoshCoder 3.0 replaced all of it with a deterministic mission engine around three AI roles. This page remains only so that links in earlier release notes keep resolving.

- How missions work, how to configure the team, and how to operate a mission: the [mission guide](mission-guide.md).
- The exact configuration schema, record format, commands, and the mapping from `auto.json` and `advisor.json` to `team.json`: the [reference](reference.md#missions).
- Migrating an existing 2.x workspace: `goshcoder mission migrate` previews the result, `--apply` performs it, and the 2.x files are left in place as the rollback.
- Why the engine was rebuilt, including the production failures that motivated it: the [architecture document](architecture/goshcoder-3-design.md).
