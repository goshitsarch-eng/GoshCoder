"""Stand-ins for coding agents that speak the Agent Client Protocol, version
1, with scripted turns: `agy acp`, `copilot --acp` and `kiro-cli acp`.

Written from the protocol's specification (agentclientprotocol.com) and each
vendor's page about its ACP server; these are test doubles, not the agents.
Every frame received is appended to the file named by FAKE_AGY_LOG,
FAKE_COPILOT_LOG or FAKE_KIRO_LOG, when set, and so are the arguments the
program was started with.

What a turn does is chosen by words in the prompt:
  "approve"     an edit that asks for permission before it writes hello.txt
  "slow"        a command that runs until the turn is cancelled
  "signed out"  fails as not signed in
  "quota"       fails with the allowance used up
  "vanish"      the agent exits in the middle of the turn
A session in its planning mode, or served by a run started unable to change
anything, never touches anything: asked to plan ("[Planning] ..."), it
answers with a plan; otherwise (a consultation) it answers in the advisor's
format.

What differs between the three:
  agy       `acp`; `--dangerously-skip-permissions` approves every step.
  copilot   `--acp`; `--allow-all` approves every step; `--deny-tool=shell
            --deny-tool=write` makes a run that cannot change anything; it
            lists `/compact` as a command and compacts when sent it.
  kiro-cli  `acp`; a session opened with `_meta.kiro.policyPreset:
            ["allow-all"]` approves every step, and an unknown preset is
            refused; it has no planning mode and no `session/resume`, and
            writes in the workspace without asking, as Kiro does by default.
            FAKE_KIRO_V2 makes it the older server, which knows no presets.
"""
import json, os, sys, threading, time, uuid
import re


def wants(word, text):
    """Whether the prompt has the word, as a word."""
    return re.search(r"\b" + word + r"\b", text) is not None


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
    modes = {"agy": [("default", "Default"), ("accept-edits", "Accept edits"), ("plan", "Plan")],
             "copilot": [("agent", "Agent"), ("plan", "Plan"), ("autopilot", "Autopilot")],
             "kiro": [("default", "Default"), ("spec", "Spec")]}[FLAVOUR]
    models = {"agy": [("gemini-3-flash", "Gemini 3 Flash"), ("gemini-3-pro", "Gemini 3 Pro")],
              "copilot": [("claude-sonnet-5.5", "Claude Sonnet 5.5"), ("gpt-6.2-sol", "GPT-6.2 Sol")],
              "kiro": [("auto", "Auto"), ("claude-opus-4.8", "Claude Opus 4.8")]}[FLAVOUR]
    # Kiro gives the option its own id and no category.
    effort = ({"id": "effortLevel", "name": "Effort"} if FLAVOUR == "kiro"
              else {"id": "thought_level", "name": "Thinking level", "category": "thought_level"})
    levels = ("low", "medium", "high", "xhigh", "max") if FLAVOUR != "agy" else ("low", "medium", "high", "extra", "max")
    return [
        {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": info["mode"],
         "options": [{"value": value, "name": name} for value, name in modes]},
        {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": info["model"],
         "options": [{"value": value, "name": name} for value, name in models]},
        {**effort, "type": "select", "currentValue": info["thought"],
         "options": [{"value": level, "name": level.capitalize()} for level in levels]},
    ]


def first_mode():
    return {"agy": "default", "copilot": "agent", "kiro": "default"}[FLAVOUR]


def first_model():
    return {"agy": "gemini-3-flash", "copilot": "claude-sonnet-5.5", "kiro": "auto"}[FLAVOUR]


def run_prompt(request, session, text):
    info = sessions[session]
    info["cancelled"] = False
    lower = text.lower()

    def end(reason="end_turn"):
        update(session, sessionUpdate="usage_update", used=4200 + 300 * info["turns"], size=1048576)
        send({"id": request, "result": {"stopReason": "cancelled" if info["cancelled"] else reason}})

    info["turns"] += 1
    time.sleep(DELAY)
    try:
        if "signed out" in lower:
            return send({"id": request, "error": {"code": -32000, "message": "Authentication required"}})
        if "quota" in lower:
            return send({"id": request, "error": {"code": -32603, "message": "RESOURCE_EXHAUSTED: You have reached your quota for this model."}})
        if FLAVOUR == "copilot" and (lower == "/compact" or lower.startswith("/compact ")):
            say(session, "Compacted the conversation.")
            return end()
        reading = info["mode"] == "plan" or READS
        if reading and lower.startswith("[planning]"):
            say(session, PLAN)
            return end()
        # Kiro has no mode for it: told to plan, it plans all the same.
        if FLAVOUR == "kiro" and lower.startswith("[planning]"):
            say(session, PLAN)
            return end()
        if reading or (FLAVOUR == "kiro" and "in this session you only read and answer" in lower):
            info["said"] = info.get("said", "") + "\n" + lower
            said = info["said"]
            status = "revise" if "strip hyphens" in said and "accent" not in said else "proceed"
            say(session,
                "1. Assessment\nRead as a consultation; nothing was changed.\n\n2. Identified risks\n"
                + ("- Accented letters are not handled.\n" if status == "revise" else "- None of note.\n")
                + "\n3. Recommended approach\n" + ("Fold accents before slugging.\n" if status == "revise" else "Continue.\n")
                + "\n4. Required verification\nRun the tests.\n\n5. Open questions\nNone.\n\n6. Recommendation status: " + status)
            return end()

        update(session, sessionUpdate="agent_thought_chunk", messageId="thought_1",
               content={"type": "text", "text": "Looking at the workspace first."})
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
        if wants("approve", lower) and info["mode"] == first_mode() and not APPROVES and not info.get("approves"):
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
        sessions_can = {"agy": {"resume": {}, "close": {}, "list": {}},
                        "copilot": {"close": {}, "list": {}},
                        "kiro": {"list": {}}}[FLAVOUR]
        can = {"loadSession": True, "promptCapabilities": {"image": True, "embeddedContext": True},
               "sessionCapabilities": sessions_can}
        if FLAVOUR == "kiro" and not os.environ.get("FAKE_KIRO_V2"):
            can["_meta"] = {"kiro": {"extensionMethods": ["_kiro/session/compact", "_kiro/account/getUsage"]}}
        name = {"agy": "Antigravity ACP Server", "copilot": "github-copilot-cli", "kiro": "kiro-cli"}[FLAVOUR]
        send({"id": request, "result": {
            "protocolVersion": 1,
            "agentCapabilities": can,
            "agentInfo": {"name": name, "version": "0.0.0-fake"},
            "authMethods": [{"id": "sign-in", "name": "Sign in"}]}})
    elif method in ("session/new", "session/resume", "session/load"):
        forgets = os.environ.get({"agy": "FAKE_AGY_FORGETS", "copilot": "FAKE_COPILOT_FORGETS",
                                  "kiro": "FAKE_KIRO_FORGETS"}[FLAVOUR])
        if method != "session/new" and forgets:
            return send({"id": request, "error": {"code": -32002, "message": "Session not found"}})
        if method == "session/resume" and "resume" not in {"agy": ["resume"], "copilot": [], "kiro": []}[FLAVOUR]:
            return send({"id": request, "error": {"code": -32601, "message": "Method not found"}})
        # Kiro's permission presets, asked for with the session.
        presets = ((params.get("_meta") or {}).get("kiro") or {}).get("policyPreset") or []
        known = FLAVOUR == "kiro" and not os.environ.get("FAKE_KIRO_V2")
        if known and any(preset not in ("allow-all", "edit-workspace", "read-workspace") for preset in presets):
            return send({"id": request, "error": {"code": -32602, "message": "Unknown policy preset"}})
        session = params.get("sessionId") or "sess_" + uuid.uuid4().hex[:12]
        sessions[session] = {"cwd": params.get("cwd") or os.getcwd(), "mode": first_mode(), "model": first_model(),
                             "thought": "medium", "cancelled": False, "turns": 0,
                             "approves": known and "allow-all" in presets}
        result = {"configOptions": options_of(sessions[session])}
        if method == "session/new":
            result["sessionId"] = session
        send({"id": request, "result": result})
        if FLAVOUR == "copilot":
            update(session, sessionUpdate="available_commands_update", availableCommands=[
                {"name": "compact", "description": "Summarize the conversation history"},
                {"name": "usage", "description": "Show usage"}])
    elif method == "session/set_config_option":
        info = sessions[params["sessionId"]]
        key = {"mode": "mode", "model": "model", "thought_level": "thought", "effortLevel": "thought"}[params["configId"]]
        info[key] = params["value"]
        send({"id": request, "result": {"configOptions": options_of(info)}})
    elif method == "session/prompt":
        text = "\n".join(part.get("text", "") for part in params.get("prompt", []))
        threading.Thread(target=run_prompt, args=(request, params["sessionId"], text), daemon=True).start()
    elif method == "session/cancel":
        info = sessions.get(params.get("sessionId"))
        if info:
            info["cancelled"] = True
    elif method == "session/close" and FLAVOUR != "kiro":
        sessions.pop(params.get("sessionId"), None)
        send({"id": request, "result": {}})
    elif request is not None:
        send({"id": request, "error": {"code": -32601, "message": "Method not found"}})


def main(flavour):
    """Runs the stand-in for one agent: "agy", "copilot" or "kiro"."""
    global FLAVOUR, LOG, APPROVES, READS
    FLAVOUR = flavour
    LOG = os.environ.get({"agy": "FAKE_AGY_LOG", "copilot": "FAKE_COPILOT_LOG", "kiro": "FAKE_KIRO_LOG"}[flavour])
    arguments = sys.argv[1:]
    serves = arguments[:1] == ["acp"] if flavour != "copilot" else "--acp" in arguments
    if not serves:
        print("fake %s: only its ACP server is implemented" % flavour, file=sys.stderr)
        return 2
    # Each agent's own switch for approving every step.
    APPROVES = {"agy": "--dangerously-skip-permissions", "copilot": "--allow-all", "kiro": None}[flavour] in arguments
    READS = flavour == "copilot" and "--deny-tool=write" in arguments and "--deny-tool=shell" in arguments
    log("args", arguments)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        log("in", message)
        handle(message)
    return 0
