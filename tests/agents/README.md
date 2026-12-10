# Stand-ins for the coding agents GoshCoder drives

`programs/` holds small Python programs named after the eleven agents
GoshCoder can run for you. Three have a program of their own: `muse`, `codex`
and `claude`. The other eight are launchers over one program,
`acp_standin.py`, since all eight speak the Agent Client Protocol: `agy`,
`copilot`, `kiro-cli`, `kimi`, `vibe-acp`, `opencode`, `grok` and `devin`.
Each speaks the interface the real program documents (Muse Code's session
protocol, Codex's app server, Claude Code's `-p` stream-json mode, the Agent
Client Protocol as each of the eight vendors describes its own use of it) and
plays scripted turns chosen by words in the prompt.

They are test doubles, written from the vendors' published documentation.
None of them is the agent it is named after, and none contains any of its
code. They exist so that GoshCoder's side of each interface can be exercised
end to end, in `tests/driven_agents.rs` and by hand, without an account:

```sh
PATH="$PWD/tests/agents/programs:$PATH" goshcoder -m claude-code/default
```

Words a prompt can contain, and what the stand-in then does:

| word | what happens |
| --- | --- |
| `approve` | a file change that asks for permission first (the word itself, not "approved") |
| `ask` | a question with options (`muse`, `codex`, `claude`) |
| `slow` | a command that runs until the turn is stopped |
| `signed out` | fails as not signed in (for `codex` set `FAKE_CODEX_ACCOUNT=none` instead) |
| `quota` | fails with the plan's allowance used up |
| `vanish` | the program exits in the middle of the turn |
| `guest tests` | a piece of work in several turns whose tests run before its last file is written; `muse` also leaves them running first; see below |

`guest tests` makes every stand-in play the sequence GoshCoder 2.1.0 was
fixed for. The ten other than `muse` do it in three turns: they write
`hello.txt`, run `sh guest-tests.sh` to its end, write `greeting.txt` and
say so, which leaves the tests older than the last change; sent back (a
message containing "Run it again"), they run the tests again; asked for
"Iteration 2" of a Ralph loop, they answer that the task is complete, with
`<promise>COMPLETE</promise>`.

`muse` plays the longer form, with the tests left running. Once begun,
every later message of the session belongs to it:

1. It writes `hello.txt`, starts `sh guest-tests.sh` as a call it marks as
   running in the background (`background: true`), says the tests are
   running, and ends its turn. The call reaches its end by itself
   `FAKE_MUSE_BACKGROUND` seconds later, outside any turn, on the call's
   own item, with the output `guest tests: 3 passed`.
2. Told how the tests ended (a message containing "left running in the
   background", which is what GoshCoder sends after waiting), it writes one
   more file, `greeting.txt`, and says so. The tests are now from before
   the last change.
3. Sent back (a message containing "Run it again"), it runs the tests in
   the foreground and reports that they pass.
4. Asked for "Iteration 2" of a Ralph loop, it answers that the task is
   complete, with `<promise>COMPLETE</promise>`.

The command is reported, not run: there is no `guest-tests.sh`.

A session opened for a consultation (read-only) answers in the advisor's
format and changes nothing. In a read-only session a message that begins
`[Planning]` is answered with a plan, and a message that asks for `[DONE:n]`
marks gets them. Each stand-in compacts when asked the way its agent
documents (`copilot`, `kimi`, `vibe-acp`, `opencode`, `grok` and `devin` list
a `/compact` command and compact when sent it; `agy` and `kiro-cli` have no
such request) and reports a context size, except `grok`, which puts its
usage in the answer to the prompt, where GoshCoder does not read it.

A session started in the agent's own allow-everything mode runs the
`approve` step without asking:

| stand-in | what makes it approve every step |
| --- | --- |
| `claude` | `--permission-mode bypassPermissions` |
| `muse` | its `:unrestricted` profile |
| `codex` | approval policy `never` |
| `agy` | started as `acp --dangerously-skip-permissions` |
| `copilot` | started as `--acp --allow-all` |
| `kiro-cli` | the `allow-all` policy preset given with the session |
| `kimi` | its `auto` mode (it also lists `default`, `plan` and `yolo`) |
| `vibe-acp` | its `auto-approve` mode |
| `opencode` | nothing: it has no such mode, so it asks, and GoshCoder answers yes when you chose full permissions |
| `grok` | started as `agent --always-approve stdio` |
| `devin` | its Bypass Permissions mode (it also lists Code, Ask, Plan and Accept Edits) |

What else differs between the eight protocol stand-ins is one table,
`FLAVOURS`, in `acp_standin.py`: the arguments that start the server, the
modes it lists and how, the option its thinking level is, and what it can do
with sessions. The ones worth knowing when reading a test:

- `copilot` started with `--deny-tool=shell --deny-tool=write` is a run that
  cannot change anything.
- `kiro-cli` has no planning mode, no `session/resume` (a session is
  continued with `session/load`) and no `session/close`.
- `vibe-acp` has no planning mode. Its modes are approval policies, and in
  `ask` it asks before every tool, reading included: a consultation with it
  begins with a request to read, which GoshCoder allows once.
- `opencode` lists its modes (`build`, `plan`) only as a config option.
- `grok` lists no modes at all and says its prompts take no pictures.
- `devin` has no `session/resume` and no `session/close` either, and its
  mode ids are not its mode names (`bypassPermissions` for Bypass
  Permissions), so GoshCoder has to find the mode by name.

Set `FAKE_MUSE_LOG`, `FAKE_CODEX_LOG`, `FAKE_CLAUDE_LOG`, or for a protocol
stand-in `FAKE_AGY_LOG`, `FAKE_COPILOT_LOG`, `FAKE_KIRO_LOG`,
`FAKE_KIMI_LOG`, `FAKE_VIBE_LOG`, `FAKE_OPENCODE_LOG`, `FAKE_GROK_LOG` or
`FAKE_DEVIN_LOG`, to a file to record what GoshCoder sent: the model and
thinking level it asked for are in there, a picture that went with a prompt
is in there in the agent's own form, and for `claude` and the eight protocol
stand-ins the arguments each was started with.

Variables that change how a stand-in behaves:

| variable | effect |
| --- | --- |
| `FAKE_MUSE_NO_PROFILES=1` | `muse` refuses permission profiles, as a host that will not give one |
| `FAKE_MUSE_BACKGROUND=<seconds>` | how long after `muse` starts them the `guest tests` end (0.6 when unset) |
| `FAKE_CLAUDE_ROOT=1` | `claude` refuses its bypass mode, as Claude Code does when it runs as root |
| `FAKE_KIRO_V2=1` | `kiro-cli` is the older server that knows no presets |
| `FAKE_VIBE_NO_AUTO=1` | `vibe-acp` leaves `auto-approve` out of its modes, as an administrator can |
| `FAKE_<AGENT>_FORGETS=1` | the stand-in refuses to continue a session it is asked to resume |
| `FAKE_ACP_MCP_HTTP=1` | a protocol stand-in says it takes MCP servers reached over HTTP (`mcpCapabilities.http`); otherwise only ones that are programs |

MCP servers and the advisor. Each stand-in records the MCP servers a session
was given: the protocol ones in the `session/new` frame they log, `muse` in
`session/start` (`config.mcpServers`), `codex` in `thread/start`
(`config.mcp_servers`), and `claude` as a line of kind `mcp` holding what
its `--mcp-config` file named. A prompt with the word `consult` makes any
stand-in start the server called `goshcoder` among them, call its
`consult_advisor` tool as an agent with an advisor would, and say what it
was told; with no such server it says so (`advisor_call.py` is the shared
code). `FAKE_MUSE_NO_CAPABILITIES=1` makes `muse` an older host that knows
no capabilities to ask for.
The stand-in MCP server itself is `tests/mcp/server.py` (its switches are in
its docstring), used by `tests/mcp_servers.rs` and the unit tests.

A loop left to run. `tests/driven_agents.rs` runs the `guest tests`
sequence through the real binary with nobody at the keyboard, twice.
`every_agent_is_sent_back_for_fresh_evidence_reviewed_and_its_loop_moved_on`
does it for each of the eleven agents in turn, with another agent as
advisor: the review refused on stale evidence, the agent sent back, the
tests run again, the review made, the loop moved on and closed. What the
end of a turn does is decided above the bridges, so this is the same for
every agent; the test is what shows it.
`a_loop_under_strict_goes_from_background_tests_to_its_next_iteration_unattended`
looks at Muse Code's longer form closely.
`muse` does the work in a Ralph loop (`/ralph start`, typed on standard
input), `claude` advises, and the policy is Strict. It checks, from what
`muse` was sent turn by turn and from the output, that the loop's prompt
does not tell the agent to call `ralph_done`, that GoshCoder waited for the
tests and told the agent how they ended, that the review was refused on
stale evidence and the agent sent back to run the tests again, that the
review was then made (`proceed`), that the second iteration was started
for the agent, and that the loop closed at iteration 2 with nothing left
for the user to do. It covers Muse Code's way
of reporting a background command's end on the call's own item; the other
way (a `backgroundTerminalCompletion` item) is covered by the driver's unit
test in `src/agents_muse.rs`, not by this stand-in.

Adding a stand-in for another protocol agent is an entry in `FLAVOURS` and a
launcher file named after its program (copy `kimi`); then add its row to
`AGENTS` and `LOGGED` in `tests/driven_agents.rs`, which runs every test for
it.

What passes against these says GoshCoder does what the documentation asks of
a client. It does not say the real agents behave as documented: none of the
eleven has been run.
