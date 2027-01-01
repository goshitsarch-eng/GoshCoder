# Choose what the team can read

Run `goshcoder discover` in the private workspace created by [the mission command](../CONFIGURATION.md). It reads the committed snapshot locally. It never invokes a provider, runs a skill, starts a build or changes your source checkout.

Inspect the selected references **before setup**. The first planning step sends them to the Lead before you approve the plan. Writable files, the objective, the check command and verification output also reach models. The verifier can read the whole snapshot.

## Find the relevant files

In the [area calculation example](../CONFIGURATION.md), inspect the test that demonstrates the bug.

```sh
goshcoder discover
goshcoder discover search area check.py
goshcoder discover show check.py
```

Search prints paths and counts of matching lines. It uses case-sensitive literal text, up to 256 bytes on one line. Omit the final path to search the whole snapshot or supply a directory to narrow the results. A search with no matching paths exits with code 1. Use `show` to read an eligible file with terminal controls filtered out.

The inventory lists applicable `AGENTS.md` files from the root and directories containing writable paths, including their ancestors. It also lists common build files such as `Makefile`, `pyproject.toml` and `package.json`. These are clues for choosing checks. The controller still runs only the operator’s verification command.

Use `goshcoder discover --json` for a record containing the commit ID in `base`, the current read-only paths in `selected` and an array of `discovered` entries with `kind` and `path`. Discovery excludes symlinks and executable files from the inventory. Git command output has a 1 MiB capture limit. For a large tree, try a scoped search.

## Select read-only references

Mission creation preselects an eligible root `AGENTS.md`. Nested guides, skills and dependencies need explicit selection. Inspect the contents of each file before attaching it.

```sh
goshcoder discover attach check.py
goshcoder discover --json
```

The command appends to `policy/context`. Pass several paths in one call to add them together. A rejected selection leaves the existing list unchanged. To replace the list, run `goshcoder discover clear` and attach the desired paths. Clearing removes all read-only references, including the root guide. Writable scope stays the same.

A project skill is a text reference. For example, in a project with a pricing skill, inspect it with `goshcoder discover show .agents/skills/prices/SKILL.md` and select it with `goshcoder discover attach .agents/skills/prices/SKILL.md`. The team receives the document alone. Its scripts and other files stay unselected.

- Select up to 16 distinct non-executable UTF-8 text files, at most 256 KiB combined after serialization. Writable paths cannot also be references.
- Use [literal repository paths](reference.md#limits). The only hidden-path exception permits a read-only `skills/NAME/SKILL.md` under a root `.agents`, `.claude`, `.codex` or `.opencode` directory.
- Keep credentials and private material out of model inputs. A reference can influence model suggestions. It cannot grant permissions, change the budget or authorize a command.

After setup the selection is locked. Discovery continues to read the mission’s original commit, even after integration. To use a different revision or reference set, create a new private workspace.
