# Stand-ins for the coding agents GoshCoder drives

`programs/` holds small Python programs named after the six agents GoshCoder
can run for you: `muse`, `codex`, `claude`, and `agy`, `copilot` and
`kiro-cli`, which are three launchers over one program, `acp_standin.py`,
since all three speak the Agent Client Protocol. Each speaks the interface
the real program documents (Muse Code's session protocol, Codex's app server,
Claude Code's `-p` stream-json mode, the Agent Client Protocol as each of the
three vendors describes its own use of it) and plays scripted turns chosen by
words in the prompt.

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

A session opened for a consultation (read-only) answers in the advisor's
format and changes nothing. In a read-only session a message that begins
`[Planning]` is answered with a plan, and a message that asks for `[DONE:n]`
marks gets them. A session started in the agent's own allow-everything mode
runs the `approve` step without asking: `claude` with `--permission-mode
bypassPermissions`, `muse` with its `:unrestricted` profile, `codex` with
approval policy `never`, `agy` started as `acp
--dangerously-skip-permissions`, `copilot` started as `--acp --allow-all`,
and `kiro-cli` given the `allow-all` policy preset with the session. Each
stand-in compacts when asked the way its agent documents (`copilot` lists a
`/compact` command; `agy` and `kiro-cli` have no such request) and reports a
context size.

Set `FAKE_MUSE_LOG`, `FAKE_AGY_LOG`, `FAKE_CODEX_LOG`, `FAKE_CLAUDE_LOG`,
`FAKE_COPILOT_LOG` or `FAKE_KIRO_LOG` to a file to record what GoshCoder
sent: the model and thinking level it asked for are in there, a picture
that went with a prompt is in there in the agent's own form, and for
`claude` and the three protocol stand-ins the arguments each was started
with. `FAKE_MUSE_NO_PROFILES=1` makes `muse` refuse permission profiles, as a
host that will not give one; `FAKE_CLAUDE_ROOT=1` makes `claude` refuse its
bypass mode, as Claude Code does when it runs as root; `FAKE_KIRO_V2=1` makes
`kiro-cli` the older server that knows no presets; and `FAKE_<AGENT>_FORGETS=1`
makes a stand-in refuse to continue a session it is asked to resume.

What passes against these says GoshCoder does what the documentation asks of
a client. It does not say the real agents behave as documented.
