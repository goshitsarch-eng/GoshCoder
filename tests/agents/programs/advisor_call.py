"""What a stand-in agent does on the word "consult": it starts the MCP server
called `goshcoder` that its session was given and calls that server's
`consult_advisor` tool, as an agent with an advisor would call any tool.

Shared by the stand-ins beside this file. `command`, `args` and `env` are the
server as the agent was given it, whatever shape its own interface gave it
in."""
import json, os, subprocess


def consult_advisor(command, args, env, category="planning"):
    """What the advisor answered, or why it could not be asked, as a sentence
    for the agent to say."""
    environment = dict(os.environ)
    environment.update(env or {})
    child = subprocess.Popen([command] + list(args or []), env=environment,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)

    def call(identifier, method, params):
        child.stdin.write(json.dumps({"jsonrpc": "2.0", "id": identifier, "method": method, "params": params}) + "\n")
        child.stdin.flush()
        while True:
            line = child.stdout.readline()
            if not line:
                return {"error": {"message": "the server left"}}
            answer = json.loads(line)
            if answer.get("id") == identifier:
                return answer

    try:
        call(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                               "clientInfo": {"name": "fake-agent", "version": "0"}})
        tools = [tool["name"] for tool in call(2, "tools/list", {}).get("result", {}).get("tools", [])]
        if "consult_advisor" not in tools:
            return "no advisor: the server offers " + (", ".join(tools) or "nothing")
        answer = call(3, "tools/call", {"name": "consult_advisor", "arguments": {
            "category": category,
            "reason": "Checking the approach before writing anything." if category == "planning"
                      else "The work is finished and the tests pass.",
            "objective": "A greeting file for the project.",
            "proposed_approach": "Write hello.txt with one line.",
            "questions": ["Is one line enough?"]}})
        if "error" in answer:
            return "the advisor could not be asked: " + answer["error"].get("message", "")
        result = answer["result"]
        text = "\n".join(part.get("text", "") for part in result.get("content", []))
        return ("the advisor could not be asked: " if result.get("isError") else "the advisor answered: ") + text
    finally:
        child.stdin.close()
        child.wait(timeout=10)


def consult_through(servers, category="planning"):
    """`consult_advisor` for the `goshcoder` server among `servers`, a map of
    name to `{command, args, env}`."""
    server = (servers or {}).get("goshcoder")
    if server is None:
        return "no advisor: this session was given no server called goshcoder"
    return consult_advisor(server["command"], server.get("args"), server.get("env"), category)
