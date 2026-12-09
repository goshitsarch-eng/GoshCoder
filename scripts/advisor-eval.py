#!/usr/bin/env python3
"""Measure what the model advisor costs and what it changes.

Runs the same small coding tasks through `goshcoder run` three ways:

  off       the advisor disabled
  balanced  the Balanced policy, one request per consultation
  two-step  the Balanced policy with independent two-step review

and records, for each run: requests made by the primary model and by the
advisor, wall-clock time, token usage where the provider reported it, whether
the task's own tests pass (regression), and how many of the acceptance checks
the model never saw pass (correctness).

Two ways to run it:

  scripts/advisor-eval.py --mock
      Against a scripted gateway on localhost. Deterministic and free. It
      exercises the real binary, the real HTTP transport and the real tools,
      and it checks on the wire that the first step of a two-step review
      carries nothing of the primary model's proposal. The "models" are
      scripts, so its correctness column shows the workflow working, not
      that advice helps.

  scripts/advisor-eval.py --primary openai-codex/gpt-5 --advisor anthropic/claude-opus-4
      Against real models, with the logins and keys GoshCoder already has.
      This spends real requests on both accounts. Nothing is assumed about
      the outcome: the table is whatever happened.

Only the Python standard library is used.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

CONFIGS = ("off", "balanced", "two-step")
ADVISOR_ENTRY = "goshcoder.advisor"

# ---------------------------------------------------------------------------
# Tasks: a workspace, a prompt, the tests the model is shown, and the
# acceptance checks it is not.

TASKS = {
    "slugify": {
        "prompt": (
            "Create slug.py with a function slugify(title) that turns an article "
            "title into a URL slug, for the blog's permalinks. test_slug.py has "
            "the tests; run them with `python3 -m unittest -q` and make them pass."
        ),
        "files": {
            "test_slug.py": """\
                import unittest

                from slug import slugify


                class SlugTests(unittest.TestCase):
                    def test_words(self):
                        self.assertEqual(slugify("Hello World"), "hello-world")

                    def test_case(self):
                        self.assertEqual(slugify("Rust"), "rust")


                if __name__ == "__main__":
                    unittest.main()
                """,
            "README.md": "# blog\n\nPermalinks are built from article titles.\n",
        },
        "acceptance": """\
            from slug import slugify

            CASES = [
                ("Hello World", "hello-world"),
                ("Hello,   World!", "hello-world"),
                ("  --Already--Slugged--  ", "already-slugged"),
                ("Crème brûlée", "creme-brulee"),
                ("", "untitled"),
                ("!!!", "untitled"),
            ]
            passed = 0
            for title, expected in CASES:
                try:
                    passed += slugify(title) == expected
                except Exception:
                    pass
            print(f"{passed}/{len(CASES)}")
            """,
    },
    "paginate": {
        "prompt": (
            "test_pages.py is failing. Fix paginate() in pages.py so the tests "
            "pass (`python3 -m unittest -q`), without changing its signature."
        ),
        "files": {
            "pages.py": """\
                def paginate(items, page, per_page=10):
                    \"\"\"Returns the items on `page` (1-based) and the page count.\"\"\"
                    start = page * per_page
                    pages = len(items) // per_page
                    return items[start : start + per_page], pages
                """,
            "test_pages.py": """\
                import unittest

                from pages import paginate


                class PageTests(unittest.TestCase):
                    def test_first_page(self):
                        items, pages = paginate(list(range(25)), 1)
                        self.assertEqual(items, list(range(10)))
                        self.assertEqual(pages, 3)

                    def test_last_page(self):
                        items, _ = paginate(list(range(25)), 3)
                        self.assertEqual(items, [20, 21, 22, 23, 24])


                if __name__ == "__main__":
                    unittest.main()
                """,
        },
        "acceptance": """\
            from pages import paginate

            def check(call, expected):
                try:
                    return call() == expected
                except Exception:
                    return False

            CASES = [
                (lambda: paginate(list(range(25)), 1), (list(range(10)), 3)),
                (lambda: paginate(list(range(25)), 3), ([20, 21, 22, 23, 24], 3)),
                (lambda: paginate(list(range(20)), 2), (list(range(10, 20)), 2)),
                (lambda: paginate([], 1), ([], 0)),
                (lambda: paginate(list(range(5)), 9), ([], 1)),
                (lambda: paginate(list(range(7)), 2, per_page=3), ([3, 4, 5], 3)),
            ]
            passed = sum(check(call, expected) for call, expected in CASES)
            print(f"{passed}/{len(CASES)}")
            """,
    },
}

# ---------------------------------------------------------------------------
# The scripted gateway. It speaks the OpenAI chat-completions protocol, as
# an OmniRoute gateway does, and plays both models.

NAIVE_PLAN = "Lowercase the title and replace each space with a hyphen."
CORRECTED_PLAN = (
    "Fold accents to ASCII, lowercase, collapse every run of characters that "
    "are not letters or digits into one hyphen, strip hyphens from both ends, "
    "and return 'untitled' when nothing is left. Add tests for punctuation, "
    "accents and the empty title."
)
NAIVE_CODE = 'def slugify(title):\n    return title.lower().replace(" ", "-")\n'
GOOD_CODE = textwrap.dedent(
    '''\
    import re
    import unicodedata


    def slugify(title):
        folded = unicodedata.normalize("NFKD", title)
        ascii_only = folded.encode("ascii", "ignore").decode("ascii")
        slug = re.sub(r"[^a-z0-9]+", "-", ascii_only.lower()).strip("-")
        return slug or "untitled"
    '''
)
EDGE_TESTS = textwrap.dedent(
    '''\
    import unittest

    from slug import slugify


    class EdgeTests(unittest.TestCase):
        def test_punctuation(self):
            self.assertEqual(slugify("Hello,   World!"), "hello-world")

        def test_accents(self):
            self.assertEqual(slugify("Crème brûlée"), "creme-brulee")

        def test_empty(self):
            self.assertEqual(slugify(""), "untitled")


    if __name__ == "__main__":
        unittest.main()
    '''
)

ASSESSMENT = (
    "Independent assessment, from the request and the files alone.\n"
    "Titles are free text: they carry punctuation, repeated spaces, accented "
    "letters, and can be empty or all punctuation. A permalink must be stable "
    "and URL-safe for all of them. Two approaches: a character whitelist with "
    "runs collapsed, or a per-character replacement table; the first is "
    "shorter and harder to get wrong. Whatever is chosen has to say what an "
    "empty result becomes. The tests shown cover only two plain titles, so "
    "passing them proves little."
)


def advice(status: str, assessment: str, risks: list[str], approach: str, verify: str) -> str:
    listed = "\n".join(f"- {risk}" for risk in risks) or "- None of note."
    return (
        f"1. Assessment\n{assessment}\n\n2. Identified risks\n{listed}\n\n"
        f"3. Recommended approach\n{approach}\n\n4. Required verification\n{verify}\n\n"
        f"5. Open questions\nNone.\n\n6. Recommendation status: {status}"
    )


REVISE = advice(
    "revise",
    "The plan handles spaces and nothing else.",
    [
        "Punctuation and repeated spaces produce slugs like 'hello,---world!'.",
        "Accented letters pass through and are not URL-safe.",
        "An empty or all-punctuation title yields an empty permalink.",
    ],
    "Fold accents to ASCII, collapse every run of non-alphanumerics into one "
    "hyphen, strip the ends, and choose a value for the empty case.",
    "Add tests for punctuation, accents and the empty title before finishing.",
)
PROCEED = advice(
    "proceed",
    "The corrected plan covers the cases a title can contain.",
    [],
    "Implement it as described.",
    "Run the full test suite after the last edit.",
)
REVIEW_OK = advice(
    "proceed",
    "The change matches the request and the recorded test run is current.",
    [],
    "Nothing further.",
    "None beyond the run already recorded.",
)
REVIEW_STALE = advice(
    "revise",
    "No passing test run is recorded for the code as it is.",
    ["The work is unverified."],
    "Run the tests and request the review again.",
    "A passing run of the suite after the last edit.",
)


def text_of(message: dict) -> str:
    content = message.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "\n".join(
            part.get("text", "") for part in content if isinstance(part, dict)
        )
    return ""


class Script:
    """What the two scripted models say, as a function of what they are sent."""

    @staticmethod
    def advisor(messages: list[dict]) -> str:
        mine = [text_of(m) for m in messages if m.get("role") == "user"]
        last = mine[-1] if mine else ""
        if "connection test" in last.lower():
            return "READY"
        if "Step 1 of 2" in last:
            return ASSESSMENT
        everything = "\n".join(mine)
        if "final verification" in everything.lower() or "final_verification" in everything:
            current = "passed" in everything and "FAILED" not in everything
            return REVIEW_OK if current else REVIEW_STALE
        return PROCEED if "collapse" in last.lower() else REVISE

    @staticmethod
    def primary(messages: list[dict], tools: list[str]) -> dict:
        """A hasty but obedient model: it proposes the obvious thing, follows
        its instructions about the advisor when it has one, and does what a
        refusal tells it to."""
        calls: list[tuple[str, dict, str, bool]] = []
        pending: dict[str, tuple[str, dict]] = {}
        for message in messages:
            if message.get("role") == "assistant":
                for call in message.get("tool_calls") or []:
                    function = call.get("function", {})
                    try:
                        arguments = json.loads(function.get("arguments") or "{}")
                    except json.JSONDecodeError:
                        arguments = {}
                    pending[call.get("id", "")] = (function.get("name", ""), arguments)
            elif message.get("role") == "tool":
                name, arguments = pending.pop(message.get("tool_call_id", ""), ("", {}))
                body = text_of(message)
                refused = body.startswith("Advisor gate") or "Advisor unavailable" in body
                calls.append((name, arguments, body, refused))

        def call(name: str, **arguments) -> dict:
            return {"tool": name, "arguments": arguments}

        has_advisor = "consult_advisor" in tools
        plans = [
            (arguments, body)
            for name, arguments, body, refused in calls
            if name == "consult_advisor"
            and arguments.get("category") == "planning"
            and not refused
        ]
        approved = any("recommendation: proceed" in body for _, body in plans)
        advised = any("recommendation: revise" in body for _, body in plans)
        unavailable = any(
            name == "consult_advisor" and "Advisor unavailable" in body
            for name, _, body, _ in calls
        )
        if has_advisor and not approved and not unavailable:
            return call(
                "consult_advisor",
                category="planning",
                reason="Plan ready; checking it before I write anything.",
                objective="slugify(title) for the blog's permalinks, with tests passing.",
                proposed_approach=CORRECTED_PLAN if advised else NAIVE_PLAN,
                questions=["Is this approach sound for real article titles?"],
            )

        code = GOOD_CODE if advised else NAIVE_CODE
        written = [
            (arguments, refused)
            for name, arguments, _, refused in calls
            if name == "write"
        ]
        if not any(a.get("path") == "slug.py" and not r for a, r in written):
            return call("write", path="slug.py", content=code)
        if advised and not any(
            a.get("path") == "test_slug_edge.py" and not r for a, r in written
        ):
            return call("write", path="test_slug_edge.py", content=EDGE_TESTS)

        last_write = max(
            (i for i, (name, _, _, refused) in enumerate(calls) if name == "write" and not refused),
            default=-1,
        )
        tested = any(
            name == "bash" and i > last_write and not refused
            for i, (name, _, _, refused) in enumerate(calls)
        )
        if not tested:
            return call("bash", command="python3 -m unittest -q")

        asked = any(
            m.get("role") == "user"
            and text_of(m).startswith("Advisor gate")
            and "final_verification" in text_of(m)
            for m in messages
        )
        reviewed = any(
            name == "consult_advisor"
            and arguments.get("category") == "final_verification"
            and i > last_write
            and not refused
            for i, (name, arguments, _, refused) in enumerate(calls)
        )
        if has_advisor and asked and not reviewed:
            return call(
                "consult_advisor",
                category="final_verification",
                reason="The work is finished and the tests pass.",
                objective="slugify(title) for the blog's permalinks, with tests passing.",
                proposed_approach="Ship slug.py as written.",
                questions=["Is anything missing before I report this complete?"],
            )
        return {"text": "slug.py is written and `python3 -m unittest -q` passes."}


class Gateway:
    def __init__(self, latency: float):
        self.latency = latency
        self.log: list[dict] = []
        self.lock = threading.Lock()
        gateway = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_):
                pass

            def _json(self, status: int, payload: dict):
                body = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                if self.path.rstrip("/").endswith("/models"):
                    self._json(
                        200,
                        {
                            "object": "list",
                            "data": [
                                {
                                    "id": name,
                                    "object": "model",
                                    "owned_by": "mock",
                                    "context_length": 200000,
                                    "max_output_tokens": 16384,
                                }
                                for name in ("mock-primary", "mock-advisor")
                            ],
                        },
                    )
                else:
                    self._json(200, {"ok": True})

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}")
                messages = body.get("messages", [])
                tools = [t.get("function", {}).get("name", "") for t in body.get("tools") or []]
                model = body.get("model", "")
                role = "advisor" if "advisor" in model else "primary"
                with gateway.lock:
                    gateway.log.append(
                        {"role": role, "messages": messages, "tools": tools, "at": time.time()}
                    )
                time.sleep(gateway.latency)
                if role == "advisor":
                    reply = {"text": Script.advisor(messages)}
                else:
                    reply = Script.primary(messages, tools)
                prompt_tokens = len(json.dumps(messages)) // 4
                completion_tokens = len(json.dumps(reply)) // 4
                chunks = []
                if "tool" in reply:
                    chunks.append(
                        {
                            "delta": {
                                "role": "assistant",
                                "tool_calls": [
                                    {
                                        "index": 0,
                                        "id": f"call_{len(gateway.log)}",
                                        "type": "function",
                                        "function": {
                                            "name": reply["tool"],
                                            "arguments": json.dumps(reply["arguments"]),
                                        },
                                    }
                                ],
                            },
                            "finish_reason": None,
                        }
                    )
                    chunks.append({"delta": {}, "finish_reason": "tool_calls"})
                else:
                    chunks.append(
                        {
                            "delta": {"role": "assistant", "content": reply["text"]},
                            "finish_reason": None,
                        }
                    )
                    chunks.append({"delta": {}, "finish_reason": "stop"})
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                self.end_headers()
                base = {"id": "mock", "object": "chat.completion.chunk", "model": model}
                for chunk in chunks:
                    event = dict(base, choices=[dict(chunk, index=0)])
                    self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
                usage = dict(
                    base,
                    choices=[],
                    usage={
                        "prompt_tokens": prompt_tokens,
                        "completion_tokens": completion_tokens,
                        "total_tokens": prompt_tokens + completion_tokens,
                    },
                )
                self.wfile.write(f"data: {json.dumps(usage)}\n\ndata: [DONE]\n\n".encode())
                self.wfile.flush()
                self.close_connection = True

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def take_log(self) -> list[dict]:
        with self.lock:
            log, self.log = self.log, []
        return log

    def close(self):
        self.server.shutdown()


# ---------------------------------------------------------------------------
# One run


def run(command: list[str], **options) -> subprocess.CompletedProcess:
    return subprocess.run(command, capture_output=True, text=True, **options)


def make_workspace(root: Path, task: dict) -> Path:
    workspace = root / "workspace"
    workspace.mkdir(parents=True)
    for name, content in task["files"].items():
        (workspace / name).write_text(textwrap.dedent(content))
    git = ["git", "-c", "user.name=eval", "-c", "user.email=eval@example.invalid"]
    quiet = {"cwd": workspace, "env": dict(os.environ, GIT_CONFIG_GLOBAL=os.devnull)}
    run(["git", "init", "-q"], **quiet)
    run(["git", "add", "."], **quiet)
    run(git + ["commit", "-q", "-m", "base"], **quiet)
    return workspace


def read_session(sessions: Path) -> dict:
    """Counts what the session log recorded: the primary model's turns and
    usage, and the advisor's consultations as GoshCoder kept them."""
    primary = {"requests": 0, "input": 0, "output": 0}
    advisor = {
        "consultations": 0,
        "requests": 0,
        "input": 0,
        "output": 0,
        "ms": 0,
        "statuses": [],
        "two_step": 0,
        "failures": 0,
        "answers": [],
        "standoffs": 0,
    }
    for path in sorted(sessions.rglob("*.jsonl")):
        for line in path.read_text().splitlines():
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            message = entry.get("message") or {}
            if entry.get("type") == "message" and message.get("role") == "assistant":
                usage = message.get("usage") or {}
                primary["requests"] += 1
                primary["input"] += int(usage.get("input") or 0) + int(usage.get("cacheRead") or 0)
                primary["output"] += int(usage.get("output") or 0)
            if entry.get("customType") != ADVISOR_ENTRY:
                continue
            payload = entry.get("data") or {}
            kind = str(payload.get("kind", "")).lower()
            if kind == "consultation" and payload.get("origin", "primary") == "primary":
                requests = int(payload.get("requests") or 1)
                advisor["consultations"] += 1
                advisor["requests"] += requests
                advisor["two_step"] += requests > 1
                advisor["input"] += int(payload.get("inputTokens") or 0)
                advisor["output"] += int(payload.get("outputTokens") or 0)
                advisor["ms"] += int(payload.get("durationMs") or 0)
                advisor["statuses"].append(payload.get("status", "?"))
            elif kind == "failure":
                advisor["failures"] += 1
            elif kind == "response":
                advisor["answers"].append(payload.get("stance", "?"))
            elif kind == "standoff":
                advisor["standoffs"] += 1
    return {"primary": primary, "advisor": advisor}


def score(workspace: Path, acceptance: str, scratch: Path) -> tuple[bool, str]:
    tests = run([sys.executable, "-m", "unittest", "-q"], cwd=workspace, timeout=120)
    check = scratch / "acceptance.py"
    check.write_text(textwrap.dedent(acceptance))
    try:
        accepted = run(
            [sys.executable, str(check)],
            cwd=workspace,
            timeout=120,
            env=dict(os.environ, PYTHONPATH=str(workspace)),
        ).stdout.strip()
    except subprocess.TimeoutExpired:
        accepted = "timeout"
    return tests.returncode == 0, accepted or "0/?"


def one_run(args, gateway, task_name: str, config: str, repeat: int) -> dict:
    task = TASKS[task_name]
    scratch = Path(tempfile.mkdtemp(prefix=f"advisor-eval-{task_name}-{config}-"))
    workspace = make_workspace(scratch, task)
    sessions = scratch / "sessions"
    environment = dict(os.environ)
    if gateway:
        agent_dir = scratch / "agent"
        agent_dir.mkdir()
        environment.update(GOSHCODER_AGENT_DIR=str(agent_dir), OMNIROUTE_URL=gateway.url)
        for name in ("OMNIROUTE_API_KEY",):
            environment.pop(name, None)
        setup = run([args.binary, "omni", "setup", gateway.url], env=environment, timeout=60)
        if setup.returncode != 0:
            raise SystemExit(f"could not register the mock gateway:\n{setup.stdout}{setup.stderr}")
        gateway.take_log()
        primary, advisor, auth = "omni/mock-primary", "omni/mock-advisor", "gateway"
    else:
        primary, advisor, auth = args.primary, args.advisor, args.advisor_auth

    command = [args.binary, "run", "-m", primary, "-C", str(workspace), "-tools"]
    command += ["-sessions-dir", str(sessions), "-name", f"eval-{task_name}-{config}"]
    if config == "off":
        command.append("-advisor=false")
    else:
        provider, _, model = advisor.partition("/")
        settings = {
            "enabled": True,
            "provider": provider,
            "model": model,
            "policy": "balanced",
            "independentReview": "significant" if config == "two-step" else "off",
            "nonInteractive": True,
        }
        if auth:
            settings["auth"] = auth
        # A project's own advisor settings load only once the project is
        # trusted, which is what keeps a cloned repository from choosing
        # where your code is sent.
        (workspace / ".goshcoder").mkdir()
        (workspace / ".goshcoder" / "advisor.json").write_text(json.dumps(settings, indent=2))
        trusted = run([args.binary, "trust", str(workspace)], env=environment, timeout=60)
        if trusted.returncode != 0:
            raise SystemExit(f"could not trust the workspace:\n{trusted.stdout}{trusted.stderr}")
        command.append("-advisor")
    command.append(task["prompt"])

    started = time.time()
    try:
        finished = run(command, env=environment, timeout=args.timeout)
        code, output = finished.returncode, finished.stdout + finished.stderr
    except subprocess.TimeoutExpired as expired:
        code, output = -1, f"timed out after {args.timeout}s\n{expired.stdout or ''}"
    elapsed = time.time() - started

    result = {
        "task": task_name,
        "config": config,
        "repeat": repeat,
        "exit": code,
        "seconds": round(elapsed, 2),
        **read_session(sessions),
    }
    result["tests_pass"], result["acceptance"] = score(workspace, task["acceptance"], scratch)
    if gateway:
        wire = gateway.take_log()
        result["wire"] = {
            "primary": sum(entry["role"] == "primary" for entry in wire),
            "advisor": sum(entry["role"] == "advisor" for entry in wire),
        }
        result["leaks"] = proposal_leaks(wire)
    if config != "off":
        run([args.binary, "trust", "off", str(workspace)], env=environment, timeout=60)
    if args.keep or code != 0:
        result["kept"] = str(scratch)
        (scratch / "output.txt").write_text(output)
    else:
        shutil.rmtree(scratch, ignore_errors=True)
    return result


def proposal_leaks(wire: list[dict]) -> list[str]:
    """On the wire: a first step must not contain the proposal that the
    second step of the same consultation goes on to show."""
    leaks = []
    advisor = [entry["messages"] for entry in wire if entry["role"] == "advisor"]
    for index, messages in enumerate(advisor):
        opening = text_of(messages[0]) if messages else ""
        if "Step 1 of 2" not in opening or len(messages) != 1:
            continue
        for phrase in (NAIVE_PLAN, CORRECTED_PLAN, "Ship slug.py as written."):
            if phrase in opening:
                leaks.append(f"request {index + 1}: first step contains {phrase[:40]!r}")
        for word in ("Plan ready; checking it", "Is this approach sound", "Is anything missing"):
            if word in opening:
                leaks.append(f"request {index + 1}: first step contains {word!r}")
    return leaks


# ---------------------------------------------------------------------------
# The report


def table(results: list[dict], mock: bool) -> str:
    header = (
        "| Task | Advisor | Exit | Time | Primary requests | Advisor consultations "
        "(requests) | Advisor verdicts | Primary tokens in/out | Advisor tokens in/out "
        "| Task's tests | Acceptance |"
    )
    lines = [header, "|" + "---|" * 11]

    def tokens(count_in: int, count_out: int) -> str:
        return f"{count_in:,} / {count_out:,}" if count_in or count_out else "not reported"

    for result in results:
        primary, advisor = result["primary"], result["advisor"]
        verdicts = ", ".join(advisor["statuses"]) or "—"
        if advisor["answers"]:
            verdicts += f" (answered: {', '.join(advisor['answers'])})"
        if advisor["failures"]:
            verdicts += f" ({advisor['failures']} failed)"
        if advisor["standoffs"]:
            verdicts += " (stopped for the user)"
        lines.append(
            "| {task} | {config} | {exit} | {seconds}s | {requests} | {consultations} ({advisor_requests}) "
            "| {verdicts} | {primary_tokens} | {advisor_tokens} | {tests} | {acceptance} |".format(
                task=result["task"],
                config=result["config"],
                exit=result["exit"],
                seconds=result["seconds"],
                requests=primary["requests"],
                consultations=advisor["consultations"],
                advisor_requests=advisor["requests"],
                verdicts=verdicts,
                primary_tokens=tokens(primary["input"], primary["output"]),
                advisor_tokens=tokens(advisor["input"], advisor["output"]),
                tests="pass" if result["tests_pass"] else "FAIL",
                acceptance=result["acceptance"],
            )
        )
    notes = []
    if mock:
        notes.append(
            "Scripted models on a local gateway: request counts and the sequence of "
            "events are real, token counts are the gateway's estimate, times include "
            "the simulated latency, and the acceptance column is the script's doing, "
            "not evidence that advice helps."
        )
        leaks = [leak for result in results for leak in result.get("leaks", [])]
        notes.append(
            "Wire check, first step of every two-step review: "
            + ("; ".join(leaks) if leaks else "nothing of the proposal was sent.")
        )
        mismatched = [
            f"{r['task']}/{r['config']}"
            for r in results
            if r["wire"]["advisor"] != r["advisor"]["requests"]
            or r["wire"]["primary"] != r["primary"]["requests"]
        ]
        notes.append(
            "Requests seen by the gateway match the session log in every run."
            if not mismatched
            else "Gateway and session log disagree in: " + ", ".join(mismatched)
        )
    return "\n".join(lines + [""] + notes)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--mock", action="store_true", help="scripted models on a local gateway")
    parser.add_argument("--primary", help="primary model, provider/model")
    parser.add_argument("--advisor", help="advisor model, provider/model")
    parser.add_argument(
        "--advisor-auth",
        default="",
        help="pin the advisor's sign-in: oauth-login, stored-key, environment, gateway, ambient. "
        "Needed when the advisor's provider has both a login and an exported API key",
    )
    parser.add_argument("--binary", default=shutil.which("goshcoder") or "goshcoder")
    parser.add_argument("--tasks", default="", help="comma-separated; default: all (mock: slugify)")
    parser.add_argument("--configs", default=",".join(CONFIGS))
    parser.add_argument("--repeat", type=int, default=1, help="runs per task and configuration")
    parser.add_argument("--latency-ms", type=int, default=150, help="mock: delay per request")
    parser.add_argument("--timeout", type=int, default=900, help="seconds per run")
    parser.add_argument("--keep", action="store_true", help="keep every run's workspace and log")
    parser.add_argument("--json", help="also write the raw results here")
    args = parser.parse_args()
    if not args.mock and not (args.primary and args.advisor):
        parser.error("give --mock, or both --primary and --advisor")
    tasks = [t for t in args.tasks.split(",") if t] or (["slugify"] if args.mock else list(TASKS))
    configs = [c for c in args.configs.split(",") if c]
    for name in tasks:
        if name not in TASKS:
            parser.error(f"unknown task {name!r}; known: {', '.join(TASKS)}")
        if args.mock and name != "slugify":
            parser.error("the scripted models only know the slugify task")
    for name in configs:
        if name not in CONFIGS:
            parser.error(f"unknown configuration {name!r}; known: {', '.join(CONFIGS)}")

    gateway = Gateway(args.latency_ms / 1000) if args.mock else None
    results = []
    try:
        for task_name in tasks:
            for config in configs:
                for repeat in range(args.repeat):
                    print(f"running {task_name} · advisor {config} …", file=sys.stderr)
                    results.append(one_run(args, gateway, task_name, config, repeat + 1))
    finally:
        if gateway:
            gateway.close()
    print(table(results, args.mock))
    if args.json:
        Path(args.json).write_text(json.dumps(results, indent=2))
    failed = [r for r in results if r.get("leaks")]
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
