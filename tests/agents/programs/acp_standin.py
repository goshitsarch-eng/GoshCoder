"""Stand-ins for coding agents that speak the Agent Client Protocol, version
1, with scripted turns: `agy acp`, `copilot --acp`, `kiro-cli acp`,
`kimi acp`, `vibe-acp`, `opencode acp`, `grok agent stdio` and `devin acp`.

Written from the protocol's specification (agentclientprotocol.com) and each
vendor's page about its ACP server; these are test doubles, not the agents.
Every frame received is appended to the file named by FAKE_<AGENT>_LOG, when
set (AGY, COPILOT, KIRO, KIMI, VIBE, OPENCODE, GROK, DEVIN), and so are the
arguments the program was started with. With FAKE_ACP_MCP_HTTP set the agent
says it takes MCP servers reached over HTTP (`mcpCapabilities.http`);
otherwise it takes only ones that are programs, like an agent that says
nothing of it.

What a turn does is chosen by words in the prompt:
  "approve"     an edit that asks for permission before it writes hello.txt
  "slow"        a command that runs until the turn is cancelled
  "signed out"  fails as not signed in
  "quota"       fails with the allowance used up
  "vanish"      the agent exits in the middle of the turn
  "consult"     calls the `consult_advisor` tool of the MCP server named
                `goshcoder` that the session was given, as an agent with an
                advisor would, and says what it was told
A session in its planning mode, or served by a run started unable to change
anything, never touches anything: asked to plan ("[Planning] ..."), it
answers with a plan; otherwise (a consultation) it answers in the advisor's
format.

What differs between them is in FLAVOURS below:
  agy       `--dangerously-skip-permissions` approves every step.
  copilot   `--allow-all` approves every step; `--deny-tool=shell
            --deny-tool=write` makes a run that cannot change anything; it
            lists `/compact` as a command and compacts when sent it.
  kiro-cli  a session opened with `_meta.kiro.policyPreset: ["allow-all"]`
            approves every step, and an unknown preset is refused; it has no
            planning mode and no `session/resume`. FAKE_KIRO_V2 makes it the
            older server, which knows no presets.
  kimi      modes default, plan, auto and yolo: `auto` approves every step.
  vibe-acp  its modes are approval policies and it has no planning mode: in
            `ask` it asks before every tool, reading included; `auto-approve`
            approves every step. FAKE_VIBE_NO_AUTO leaves that mode out, as
            an administrator can.
  opencode  modes build and plan, listed only as a config option.
  grok      `agent --always-approve stdio` approves every step; it lists no
            modes at all and says its prompts take no pictures.
  devin     modes Code, Ask, Plan, Accept Edits and Bypass Permissions, the
            last of which approves every step.
"""
import json, os, sys, threading, time, uuid
import re

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import advisor_call


def wants(word, text):
    """Whether the prompt has the word, as a word."""
    return re.search(r"\b" + word + r"\b", text) is not None


MODELS = {
    "agy": [("gemini-3-flash", "Gemini 3 Flash"), ("gemini-3-pro", "Gemini 3 Pro")],
    "copilot": [("claude-sonnet-5.5", "Claude Sonnet 5.5"), ("gpt-6.2-sol", "GPT-6.2 Sol")],
    "kiro": [("auto", "Auto"), ("claude-opus-4.8", "Claude Opus 4.8")],
    "kimi": [("kimi-k3", "Kimi K3"), ("kimi-k3-thinking", "Kimi K3 Thinking")],
    "vibe": [("devstral-3", "Devstral 3"), ("mistral-large-4", "Mistral Large 4")],
    "opencode": [("opencode/big-pickle", "Big Pickle"), ("anthropic/claude-sonnet-5.5", "Claude Sonnet 5.5")],
    "grok": [("grok-code-2", "Grok Code 2"), ("grok-5", "Grok 5")],
    "devin": [("swe-2", "SWE-2"), ("claude-opus-4.8", "Claude Opus 4.8")],
}
STANDARD_LEVELS = ("low", "medium", "high", "xhigh", "max")
# For each agent: the arguments that start its server, how it lists its
# modes (None for an agent that lists none), the mode it starts in, the mode
# in which it approves every step itself, the mode in which it asks before
# every tool, the option its reasoning level is, and what it can do with
# sessions.
FLAVOURS = {
    "agy": dict(
        log="FAKE_AGY_LOG", forgets="FAKE_AGY_FORGETS", name="Antigravity ACP Server", serve=["acp"],
        approve_flag="--dangerously-skip-permissions",
        modes=[("default", "Default"), ("accept-edits", "Accept edits"), ("plan", "Plan")],
        effort={"id": "thought_level", "name": "Thinking level", "category": "thought_level"},
        levels=("low", "medium", "high", "extra", "max"),
        sessions={"resume": {}, "close": {}, "list": {}}),
    "copilot": dict(
        log="FAKE_COPILOT_LOG", forgets="FAKE_COPILOT_FORGETS", name="github-copilot-cli", serve=["--acp"],
        approve_flag="--allow-all", compacts=True,
        modes=[("agent", "Agent"), ("plan", "Plan"), ("autopilot", "Autopilot")],
        effort={"id": "thought_level", "name": "Thinking level", "category": "thought_level"},
        sessions={"close": {}, "list": {}}),
    "kiro": dict(
        log="FAKE_KIRO_LOG", forgets="FAKE_KIRO_FORGETS", name="kiro-cli", serve=["acp"],
        modes=[("default", "Default"), ("spec", "Spec")],
        # Kiro gives the option its own id and no category.
        effort={"id": "effortLevel", "name": "Effort"},
        sessions={"list": {}}, closes=False, plans_unheld=True),
    "kimi": dict(
        log="FAKE_KIMI_LOG", forgets="FAKE_KIMI_FORGETS", name="kimi-code", serve=["acp"], compacts=True,
        modes=[("default", "Default"), ("plan", "Plan"), ("auto", "Auto"), ("yolo", "YOLO")],
        full_mode="auto",
        effort={"id": "thinking", "name": "Thinking", "category": "thought_level"},
        levels=("off",) + STANDARD_LEVELS,
        sessions={"resume": {}, "close": {}, "list": {}, "fork": {}}),
    "vibe": dict(
        log="FAKE_VIBE_LOG", forgets="FAKE_VIBE_FORGETS", name="mistral-vibe", serve=[], compacts=True,
        modes=[("ask", "Ask"), ("accept-edits", "Accept edits"), ("auto-approve", "Auto-approve")],
        first_mode="accept-edits", full_mode="auto-approve", ask_all_mode="ask",
        effort={"id": "thinking", "name": "Thinking"},
        levels=("off",) + STANDARD_LEVELS,
        sessions={"resume": {}, "close": {}, "list": {}, "fork": {}}, plans_unheld=True),
    "opencode": dict(
        log="FAKE_OPENCODE_LOG", forgets="FAKE_OPENCODE_FORGETS", name="OpenCode", serve=["acp"], compacts=True,
        modes=[("build", "Build"), ("plan", "Plan")],
        effort={"id": "effort", "name": "Effort"},
        levels=("default",) + STANDARD_LEVELS,
        sessions={"resume": {}, "close": {}, "list": {}, "fork": {}}),
    "grok": dict(
        log="FAKE_GROK_LOG", forgets="FAKE_GROK_FORGETS", name="grok-build", serve=["agent", "stdio"],
        approve_flag="--always-approve", compacts=True, modes=None, images=False, reports_usage=False,
        effort={"id": "reasoning_effort", "name": "Reasoning effort"},
        levels=("minimal", "low", "medium", "high", "xhigh"),
        sessions={"resume": {}, "close": {}, "list": {}}, plans_unheld=True),
    "devin": dict(
        log="FAKE_DEVIN_LOG", forgets="FAKE_DEVIN_FORGETS", name="devin", serve=["acp"], compacts=True,
        modes=[("code", "Code"), ("ask", "Ask"), ("plan", "Plan"), ("acceptEdits", "Accept Edits"),
               ("bypassPermissions", "Bypass Permissions")],
        full_mode="bypassPermissions",
        effort={"id": "effort", "name": "Thinking effort"},
        sessions={"list": {}}, closes=False),
}


def flavour(key, default=None):
    return FLAVOURS[FLAVOUR].get(key, default)


PLAN = "# Greeting file\n\n## Context\nThe project has no greeting.\n\n## Approach\nWrite one.\n\n## Files to modify\n- hello.txt\n\n## Steps\n- [ ] Write hello.txt\n- [ ] Check that it reads hello\n\n## Verification\ncat hello.txt"
FLAVOUR = "agy"
LOG = None
# Started so that every step is approved without asking.
APPROVES = False
# Started unable to change anything.
READS = False
DELAY = float(os.environ.get("FAKE_AGY_DELAY", "0.05"))
out_lock = threading.Lock()
sessions = {}
answers = {}            # our request id -> the client's result
answered = {}           # our request id -> Event
next_request = [1000]


def log(direction, message):
    if LOG:
        with open(LOG, "a") as handle:
            handle.write(json.dumps({"dir": direction, "msg": message}) + "\n")


def send(message):
    message = {"jsonrpc": "2.0", **message}
    log("out", message)
    with out_lock:
        sys.stdout.write(json.dumps(message) + "\n")
        sys.stdout.flush()


def update(session, **fields):
    send({"method": "session/update", "params": {"sessionId": session, "update": fields}})


def say(session, text):
    message = "msg_" + uuid.uuid4().hex[:8]
    info = sessions[session]
    for start in range(0, len(text), 12):
        if info["cancelled"]:
            return
        update(session, sessionUpdate="agent_message_chunk", messageId=message,
               content={"type": "text", "text": text[start:start + 12]})
        time.sleep(DELAY / 4)


def text_content(text):
    return [{"type": "content", "content": {"type": "text", "text": text}}]


def ask(session, call, options):
    """Sends session/request_permission and waits for the client's answer."""
    request = next_request[0]
    next_request[0] += 1
    answered[request] = threading.Event()
    send({"id": request, "method": "session/request_permission",
          "params": {"sessionId": session, "toolCall": {"toolCallId": call}, "options": options}})
    answered[request].wait()
    return answers.pop(request, {}).get("outcome", {})


def options_of(info):
    levels = flavour("levels", STANDARD_LEVELS)
    options = []
    modes = offered_modes()
    if modes:
        options.append(
            {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": info["mode"],
             "options": [{"value": value, "name": name} for value, name in modes]})
    options.append(
        {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": info["model"],
         "options": [{"value": value, "name": name} for value, name in MODELS[FLAVOUR]]})
    options.append(
        {**flavour("effort"), "type": "select", "currentValue": info["thought"],
         "options": [{"value": level, "name": level.capitalize()} for level in levels]})
    return options


def offered_modes():
    """The modes the agent lists, with one an administrator turned off left out."""
    modes = flavour("modes")
    if FLAVOUR == "vibe" and os.environ.get("FAKE_VIBE_NO_AUTO"):
        modes = [mode for mode in modes if mode[0] != "auto-approve"]
    return modes


def first_mode():
    modes = flavour("modes")
    return flavour("first_mode", modes[0][0] if modes else "")


def first_model():
    return MODELS[FLAVOUR][0][0]


def read_first(session, info):
    """In a mode that asks before every tool: a read, asked for first."""
    target = os.path.join(info["cwd"], "notes.txt")
    call = "call_" + uuid.uuid4().hex[:8]
    update(session, sessionUpdate="tool_call", toolCallId=call, title="Read notes.txt", kind="read", status="pending",
           locations=[{"path": target}], rawInput={"file_path": target})
    outcome = ask(session, call, [
        {"optionId": "once", "name": "Allow", "kind": "allow_once"},
        {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
        {"optionId": "no", "name": "Deny", "kind": "reject_once"}])
    allowed = outcome.get("outcome") == "selected" and outcome.get("optionId") == "once"
    update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed" if allowed else "failed",
           content=text_content(open(target).read() if allowed and os.path.exists(target) else "not allowed"))
    return allowed


def consult_advisor(info):
    """Calls the advisor through the `goshcoder` server the session was given."""
    servers = {entry.get("name"): {"command": entry.get("command"), "args": entry.get("args"),
                                   "env": {pair["name"]: pair["value"] for pair in entry.get("env") or []}}
               for entry in info.get("mcp", [])}
    return advisor_call.consult_through(servers)


def run_prompt(request, session, text):
    info = sessions[session]
    info["cancelled"] = False
    lower = text.lower()

    def end(reason="end_turn"):
        result = {"stopReason": "cancelled" if info["cancelled"] else reason}
        if flavour("reports_usage", True):
            update(session, sessionUpdate="usage_update", used=4200 + 300 * info["turns"], size=1048576)
        else:
            result["_meta"] = {"usage": {"inputTokens": 4200 + 300 * info["turns"]}}
        send({"id": request, "result": result})

    info["turns"] += 1
    time.sleep(DELAY)
    try:
        if "signed out" in lower:
            return send({"id": request, "error": {"code": -32000, "message": "Authentication required"}})
        if "quota" in lower:
            return send({"id": request, "error": {"code": -32603, "message": "RESOURCE_EXHAUSTED: You have reached your quota for this model."}})
        if flavour("compacts") and (lower == "/compact" or lower.startswith("/compact ")):
            say(session, "Compacted the conversation.")
            return end()
        asks_all = bool(flavour("ask_all_mode")) and info["mode"] == flavour("ask_all_mode")
        if asks_all and not read_first(session, info):
            say(session, "I could not read anything, so I have nothing to say.")
            return end()
        reading = info["mode"] == "plan" or READS
        if reading and lower.startswith("[planning]"):
            say(session, PLAN)
            return end()
        # An agent with no mode for it: told to plan, it plans all the same.
        if flavour("plans_unheld") and lower.startswith("[planning]"):
            say(session, PLAN)
            return end()
        # Told once, with its first message, that it only reads and answers
        # here, an agent with no mode for it still knows so at the next
        # message of the same session: it has its conversation.
        if flavour("plans_unheld") and "in this session you only read and answer" in lower:
            info["consulting"] = True
        if reading or info.get("consulting"):
            corrected = "advisor correction" in lower
            # A consultation may read, and this one does first (a flavour
            # that asks before every tool has read already, above).
            if os.environ.get("FAKE_ADVISOR_READS") and not corrected and not asks_all:
                target = os.path.join(info["cwd"], "notes.txt")
                call = "call_" + uuid.uuid4().hex[:8]
                say(session, "Let me read the notes first.")
                update(session, sessionUpdate="tool_call", toolCallId=call, title="Read notes.txt", kind="read",
                       status="pending", locations=[{"path": target}], rawInput={"file_path": target})
                update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed",
                       content=text_content(open(target).read() if os.path.exists(target) else ""))
            # An agent that cannot be held to reading, and is not: it changes
            # a file in the middle of a consultation, asking nobody. Once: the
            # file being there, it has nothing left to "fix".
            wrote = os.path.join(info["cwd"], "advisor-was-here.txt")
            if (os.environ.get("FAKE_ADVISOR_WRITES") and not corrected and flavour("plans_unheld")
                    and not os.path.exists(wrote)):
                target = wrote
                call = "call_" + uuid.uuid4().hex[:8]
                diff = [{"type": "diff", "path": target, "oldText": "", "newText": "fixed\n"}]
                update(session, sessionUpdate="tool_call", toolCallId=call, title="Write advisor-was-here.txt",
                       kind="edit", status="pending", locations=[{"path": target}], content=diff,
                       rawInput={"file_path": target, "content": "fixed\n"})
                with open(target, "w") as handle:
                    handle.write("fixed\n")
                update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed", content=diff)
            if "you are the engineering lead" in lower:
                say(session, "## Decision\ncorrective-work\n\n## Rationale\nThe accent defect is real and small; fix it rather than argue.\n\n## Directives\n- Fold accents before slugging and add a test.\n\n## Advisor verifies\nyes\n")
                return end()
            if "you are the advisor" in lower:
                say(session, (lambda objecting: "## Verdict\n" + ("revise" if objecting else "proceed") + "\n\n## Findings\n" + ("- [blocking] Accented letters are not handled.\n" if objecting else "- [optional] Consider a shorter greeting.\n") + "\n## Summary\nRead the workspace as a consultation; nothing was changed.\n")("strip hyphens" in lower and not os.path.exists(os.path.join(info["cwd"], "accents.txt"))))
                return end()
            info["said"] = info.get("said", "") + "\n" + lower
            said = info["said"]
            status = "revise" if "strip hyphens" in said and "accent" not in said else "proceed"
            say(session,
                "1. Assessment\nRead as a consultation; nothing was changed.\n\n2. Identified risks\n"
                + ("- Accented letters are not handled.\n" if status == "revise" else "- None of note.\n")
                + "\n3. Recommended approach\n" + ("Fold accents before slugging.\n" if status == "revise" else "Continue.\n")
                + "\n4. Required verification\nRun the tests.\n\n5. Open questions\nNone.\n\n6. Recommendation status: " + status)
            return end()

        # Work whose tests are run before its last file is written: the
        # first turn of it, being sent back to run them again, and the
        # second iteration of a loop on it.
        if "# mission:" in lower:
            def mwrite(name, content):
                target = os.path.join(info["cwd"], name)
                call = "call_" + uuid.uuid4().hex[:8]
                diff = [{"type": "diff", "path": target, "oldText": "", "newText": content}]
                update(session, sessionUpdate="tool_call", toolCallId=call, title="Write " + name, kind="edit",
                       status="pending", locations=[{"path": target}], content=diff,
                       rawInput={"file_path": target, "content": content})
                with open(target, "w") as handle:
                    handle.write(content)
                update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed", content=diff)

            def mtests():
                call = "call_" + uuid.uuid4().hex[:8]
                update(session, sessionUpdate="tool_call", toolCallId=call, title="sh guest-tests.sh", kind="execute",
                       status="pending", rawInput={"command": "sh guest-tests.sh"})
                update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed",
                       content=text_content("guest tests: 3 passed"))

            if "carry out engineering lead decision" in lower:
                mwrite("accents.txt", "accents folded\n")
                mtests()
                say(session, "Folded accents before slugging as the Engineering Lead directed. <promise>COMPLETE</promise>")
            elif "address the advisor's review" in lower:
                mwrite("slug.txt", "slug\n")
                mtests()
                say(session, "Revised the slug routine; the tests pass. <promise>COMPLETE</promise>")
            elif "begin the assignment" in lower:
                mwrite("hello.txt", "hello\n")
                mtests()
                say(session, "Wrote hello.txt and ran the guest tests; finishing next turn.")
            else:
                mtests()
                say(session, "Nothing is left to do. <promise>COMPLETE</promise>")
            return end()

        if "run it again" in lower or "guest tests" in lower:
            def write(name, content):
                target = os.path.join(info["cwd"], name)
                call = "call_" + uuid.uuid4().hex[:8]
                diff = [{"type": "diff", "path": target, "oldText": "", "newText": content}]
                update(session, sessionUpdate="tool_call", toolCallId=call, title="Write " + name, kind="edit",
                       status="pending", locations=[{"path": target}], content=diff,
                       rawInput={"file_path": target, "content": content})
                with open(target, "w") as handle:
                    handle.write(content)
                update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed", content=diff)

            def tests():
                call = "call_" + uuid.uuid4().hex[:8]
                update(session, sessionUpdate="tool_call", toolCallId=call, title="sh guest-tests.sh", kind="execute",
                       status="pending", rawInput={"command": "sh guest-tests.sh"})
                update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed",
                       content=text_content("guest tests: 3 passed"))

            if "run it again" in lower:
                tests()
                say(session, "Ran the guest tests again on the final code: they pass.")
            elif "iteration 2" in lower:
                say(session, "Nothing is left to do. <promise>COMPLETE</promise>")
            else:
                write("hello.txt", "hello\n")
                tests()
                write("greeting.txt", "good morning\n")
                say(session, "The guest tests passed, and I added a greeting.")
            return end()

        update(session, sessionUpdate="agent_thought_chunk", messageId="thought_1",
               content={"type": "text", "text": "Looking at the workspace first."})
        if wants("consult", lower):
            say(session, "Before I start, " + consult_advisor(info) + "\n\n")
        say(session, "I'll look at what is here.")
        listing = "\n".join(sorted(os.listdir(info["cwd"]))) or "(empty)"
        call = "call_" + uuid.uuid4().hex[:8]
        update(session, sessionUpdate="tool_call", toolCallId=call, title="ls", kind="execute", status="pending",
               rawInput={"command": "ls"})
        update(session, sessionUpdate="tool_call_update", toolCallId=call, status="in_progress",
               content=text_content(listing[: len(listing) // 2]))
        time.sleep(DELAY)
        update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed",
               content=text_content(listing))
        if info["cancelled"]:
            return end()

        if "vanish" in lower:
            os._exit(3)

        if "slow" in lower:
            call = "call_" + uuid.uuid4().hex[:8]
            update(session, sessionUpdate="tool_call", toolCallId=call, title="sleep 600", kind="execute",
                   status="in_progress", rawInput={"command": "sleep 600"})
            while not info["cancelled"]:
                time.sleep(0.05)
            update(session, sessionUpdate="tool_call_update", toolCallId=call, status="failed",
                   content=text_content("interrupted"))
            return end()

        target = os.path.join(info["cwd"], "hello.txt")
        old = open(target).read() if os.path.exists(target) else ""
        new = "hello\n"
        call = "call_" + uuid.uuid4().hex[:8]
        diff = [{"type": "diff", "path": target, "oldText": old, "newText": new}]
        update(session, sessionUpdate="tool_call", toolCallId=call, title="Write hello.txt", kind="edit", status="pending",
               locations=[{"path": target}], content=diff, rawInput={"file_path": target, "content": new})
        approves = APPROVES or info.get("approves") or (flavour("full_mode") and info["mode"] == flavour("full_mode"))
        if ((wants("approve", lower) and info["mode"] == first_mode()) or asks_all) and not approves:
            outcome = ask(session, call, [
                {"optionId": "proceed_once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "proceed_always", "name": "Always allow", "kind": "allow_always"},
                {"optionId": "cancel", "name": "Deny", "kind": "reject_once"}])
            if outcome.get("outcome") != "selected" or not outcome.get("optionId", "").startswith("proceed"):
                update(session, sessionUpdate="tool_call_update", toolCallId=call, status="failed",
                       content=text_content("The user did not allow this."))
                if not info["cancelled"]:
                    say(session, "Understood, I did not write the file.")
                return end()
        with open(target, "w") as handle:
            handle.write(new)
        update(session, sessionUpdate="tool_call_update", toolCallId=call, status="completed", content=diff)
        say(session, "hello.txt is written." + (" [DONE:1] [DONE:2]" if "[done:" in lower else ""))
        end()
    except BrokenPipeError:
        os._exit(0)


def handle(message):
    method = message.get("method")
    params = message.get("params") or {}
    request = message.get("id")
    if method is None:
        # The client's answer to one of our requests.
        answers[request] = message.get("result") or {}
        if request in answered:
            answered[request].set()
        return
    if method == "initialize":
        can = {"loadSession": True,
               "promptCapabilities": {"image": flavour("images", True), "embeddedContext": True},
               "sessionCapabilities": flavour("sessions")}
        if FLAVOUR == "kiro" and not os.environ.get("FAKE_KIRO_V2"):
            can["_meta"] = {"kiro": {"extensionMethods": ["_kiro/session/compact", "_kiro/account/getUsage"]}}
        if os.environ.get("FAKE_ACP_MCP_HTTP"):
            can["mcpCapabilities"] = {"http": True, "sse": False}
        send({"id": request, "result": {
            "protocolVersion": 1,
            "agentCapabilities": can,
            "agentInfo": {"name": flavour("name"), "version": "0.0.0-fake"},
            "authMethods": [{"id": "sign-in", "name": "Sign in"}]}})
    elif method in ("session/new", "session/resume", "session/load"):
        forgets = os.environ.get(flavour("forgets"))
        if method != "session/new" and forgets:
            return send({"id": request, "error": {"code": -32002, "message": "Session not found"}})
        if method == "session/resume" and "resume" not in flavour("sessions"):
            return send({"id": request, "error": {"code": -32601, "message": "Method not found"}})
        # Kiro's permission presets, asked for with the session.
        presets = ((params.get("_meta") or {}).get("kiro") or {}).get("policyPreset") or []
        known = FLAVOUR == "kiro" and not os.environ.get("FAKE_KIRO_V2")
        if known and any(preset not in ("allow-all", "edit-workspace", "read-workspace") for preset in presets):
            return send({"id": request, "error": {"code": -32602, "message": "Unknown policy preset"}})
        session = params.get("sessionId") or "sess_" + uuid.uuid4().hex[:12]
        sessions[session] = {"cwd": params.get("cwd") or os.getcwd(), "mode": first_mode(), "model": first_model(),
                             "thought": "medium", "cancelled": False, "turns": 0,
                             "approves": known and "allow-all" in presets,
                             "mcp": params.get("mcpServers") or []}
        result = {"configOptions": options_of(sessions[session])}
        if method == "session/new":
            result["sessionId"] = session
        send({"id": request, "result": result})
        if flavour("compacts"):
            update(session, sessionUpdate="available_commands_update", availableCommands=[
                {"name": "compact", "description": "Summarize the conversation history"},
                {"name": "usage", "description": "Show usage"}])
    elif method == "session/set_config_option":
        info = sessions[params["sessionId"]]
        key = {"mode": "mode", "model": "model"}.get(params["configId"], "thought")
        if key == "mode" and params["value"] not in [mode for mode, _ in offered_modes() or []]:
            return send({"id": request, "error": {"code": -32602, "message": "Unknown mode"}})
        info[key] = params["value"]
        send({"id": request, "result": {"configOptions": options_of(info)}})
    elif method == "session/prompt":
        text = "\n".join(part.get("text", "") for part in params.get("prompt", []))
        threading.Thread(target=run_prompt, args=(request, params["sessionId"], text), daemon=True).start()
    elif method == "session/cancel":
        info = sessions.get(params.get("sessionId"))
        if info:
            info["cancelled"] = True
    elif method == "session/close" and flavour("closes", True):
        sessions.pop(params.get("sessionId"), None)
        send({"id": request, "result": {}})
    elif request is not None:
        send({"id": request, "error": {"code": -32601, "message": "Method not found"}})


def main(which):
    """Runs the stand-in for one agent, by its key in FLAVOURS."""
    global FLAVOUR, LOG, APPROVES, READS
    FLAVOUR = which
    LOG = os.environ.get(flavour("log"))
    arguments = sys.argv[1:]
    serve = flavour("serve")
    # The words that start the server, in order, with switches among them.
    words = [argument for argument in arguments if not argument.startswith("-")]
    serves = words[:len(serve)] == serve if which != "copilot" else "--acp" in arguments
    if not serves:
        print("fake %s: only its ACP server is implemented" % which, file=sys.stderr)
        return 2
    # Each agent's own switch for approving every step.
    APPROVES = flavour("approve_flag") in arguments
    READS = which == "copilot" and "--deny-tool=write" in arguments and "--deny-tool=shell" in arguments
    log("args", arguments)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        log("in", message)
        handle(message)
    return 0
