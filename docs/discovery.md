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

## Select applicable AGENTS.md files

Inspect each guide with `goshcoder discover show PATH` first. To share the applicable guides with the team, run these commands in your private workspace before setup.

```sh
goshcoder discover instructions
goshcoder discover --json
```

The first command adds the committed root guide and the guides in each directory leading to a writable file. It includes new files and files approved for removal. For example, when editing `src/lib/value.txt`, the controller looks for `AGENTS.md`, `src/AGENTS.md` and `src/lib/AGENTS.md`. It skips missing files and unrelated directories.

Existing selections stay in place, including any line ranges. Selecting `src/AGENTS.md:1-3` first keeps the rest of that guide out of the read-only references. New guides follow writable path order, starting with the outermost directory for each path. Shared ancestors appear once. Running the command again with the same scope leaves the selection unchanged.

GoshCoder validates the complete selection before saving. A case-only spelling conflict, a directory or link in place of a guide, executable or binary content, a permission conflict or an exceeded limit stops the command without adding any guides. Check the named files and use `discover attach` to select individual references if needed. The recursive tree listing includes directories and must fit within 1 MiB. The reference limits below also apply.

## Select read-only references

Mission creation preselects an eligible root `AGENTS.md`. You can also select individual guides, skills and dependencies by exact path. Inspect the contents of each file before attaching it.

Press **F** on the client list or review screen to open [full setup](guide.md#full-setup). In step 4, press **Ctrl+E**. The editor starts with the current selection. Enter space-separated paths such as `AGENTS.md check.py:1-2`, or a single `-` to clear all references. Press Enter to validate against the committed snapshot. An invalid edit stays in the editor. Escape keeps the previous selection. Review the new list in step 9 and save it with the rest of the policy.

Use the CLI for selections longer than 512 bytes or workspaces with advanced settings. The CLI appends to the existing selection.

```sh
goshcoder discover attach check.py
goshcoder discover --json
```

To attach only selected lines, append an inclusive, one-based range. For example, `goshcoder discover attach check.py:1-2` includes just the first two lines. Both endpoints must be present in the file.

The command appends to `policy/context`. Pass several paths in one call to add them together. A rejected selection leaves the existing list unchanged. To replace the list, run `goshcoder discover clear` and attach the desired paths. Clearing removes all read-only references, including the root guide. Writable scope stays the same.

A project skill is a text reference. For example, in a project with a pricing skill, inspect it with `goshcoder discover show .agents/skills/prices/SKILL.md` and select it with `goshcoder discover attach .agents/skills/prices/SKILL.md`. The team receives the document alone. Its scripts and other files stay unselected.

- Select up to 16 distinct non-executable UTF-8 text files, at most 256 KiB combined after serialization. Writable paths cannot also be references.
- Use [literal repository paths](reference.md#limits). The only hidden-path exception permits a read-only `skills/NAME/SKILL.md` under a root `.agents`, `.claude`, `.codex` or `.opencode` directory.
- Keep credentials and private material out of model inputs. A reference can influence model suggestions. It cannot grant permissions, change the budget or authorize a command.

After setup the selection is locked. Discovery continues to read the mission’s original commit, even after integration. To use a different revision or reference set, create a new private workspace.

## Let the Coder request a small excerpt

To make an additional file available on demand, inspect it locally and list its exact path in `policy/library` before setup. For example, use the area test as an on-demand reference **instead of attaching it** in the earlier example. Start in a fresh mission workspace.

```sh
goshcoder discover show check.py
printf '%s\n' check.py > policy/library
```

The authorization plan lists the permitted paths. Only the Coder can request excerpts. Each lookup uses a normal model request and counts against the mission budget. The controller records it as a revision, returns the results to the Coder and resumes implementation. Review the exchange with `goshcoder transcript EVENT`.

A lookup replaces one proposal. The Coder can send either of the following single-line replies.

| Reply | Result |
| --- | --- |
| `READ check.py 1 10` | Lines 1 through 10, starting at the first line |
| `SEARCH check.py area` | Up to 16 lines containing the case-sensitive literal text `area` |

Read counts range from 1 to 40. Search text is limited to 256 bytes. Each excerpt is bounded to 8 KiB. A line that would exceed the bound is omitted. Results come from the original commit and include line numbers.

The Coder gets three lookups per assignment. Refused paths and malformed lookup arguments use an attempt. A fourth lookup blocks the mission. The Coder still has to submit a valid proposal and pass verification and review.

Use up to 32 distinct regular text files, at most 256 KiB each, one path per line. The same path restrictions as attached references apply. No globs, directories, ranges, writable paths or already attached files are allowed. Omit `policy/structured` when using this feature because its JSON-only response format cannot express a lookup. Remove `policy/library` before setup to disable on-demand access.

## Attach a document from outside the repository

From a private Linux project workspace, provide a text document before `setup`. Review the content first. **The first planning request already sends the document to the configured Lead.** Later requests can share it with the rest of the team. Leave out credentials, confidential records and any text you lack permission to share.

```sh
goshcoder attach requirements.md /home/me/reviewed/requirements.md
printf '%s\n' 'Round each line item to two decimals.' | goshcoder attach rounding.txt
```

Each command prints the document name and SHA-256 digest in base64url. The plan lists these identifiers. GoshCoder copies the text once into the private `policy/attachments` file. It does not save the source path or reopen it during the mission. To discard all external documents before setup, remove `policy/attachments`. The separate `discover clear` command only clears repository references. Setup binds the attachments to the mission policy. Changes afterward block execution.

- Choose unique names of up to 64 ASCII letters, digits, dots, underscores or hyphens. Names cannot begin with a dot or hyphen or end with a dot. Case differences alone do not distinguish names.
- Use UTF-8 text up to 32 KiB per document, with up to eight documents and 64 KiB total including names, digests and JSON escaping. Only tab, carriage return and newline are accepted among ASCII control characters.
- A file argument must be a canonical absolute path outside the workspace to a regular file you own, with a single link and mode 400, 440, 444, 600, 640 or 644. Keep source directories under your control. For standard input you choose the byte stream yourself, so the source path and its permissions cannot be checked.

Documents appear in prompts as quoted, untrusted reference text. They grant no permission to write paths or run commands. They stay outside the Git tree and verification checkout. Treat the workspace, including transcripts, as private.

## Query a local Context7 server

This optional Linux command calls one documentation tool before setup. Use a trusted, running [Context7 MCP server](https://github.com/upstash/context7/tree/master/packages/mcp) with stateless HTTP on loopback. Configure any account with the server. Provide a library ID you have already resolved. For example, if the server listens on port 3000, run this in the private workspace.

```sh
goshcoder context7 protocol.md 3000 /upstash/context7 'What arguments does query-docs accept?'
```

The local server receives the library ID and question and may forward them to a remote service. Leave out secrets and private source. The command line can appear in process lists and shell history. The server may consume quota outside the mission budget. No project files, roles or account headers are sent by the controller.

Review `policy/attachments` before setup. The question and returned text become a single untrusted document under the limits above. A model cannot run this lookup or change the selected library during a mission.

The client posts to `http://127.0.0.1:PORT/mcp` using MCP 2025-06-18, with a 20-second timeout per exchange. It initializes, acknowledges and calls only `query-docs`. It accepts JSON or a single complete SSE message with one data line. Stateful sessions, redirects, binary blocks and tool errors are refused. Use `attach` with a reviewed excerpt if your service needs another transport.
