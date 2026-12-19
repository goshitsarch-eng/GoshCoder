from hb_lib import *


def arrow_defs(px):
    return f"""<defs>
<marker id="{px}ah" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path class="head" d="M0,0 L10,5 L0,10 z"/></marker>
<marker id="{px}aha" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path class="head acc" d="M0,0 L10,5 L0,10 z"/></marker>
</defs>"""


def box(x, y, w, h, title, lines, cls="box"):
    t = [f'<rect class="{cls}" x="{x}" y="{y}" width="{w}" height="{h}" rx="8"/>',
         f'<text class="title" x="{x+10}" y="{y+20}">{esc(title)}</text>']
    for i, ln in enumerate(lines):
        t.append(f'<text class="small mono" x="{x+10}" y="{y+38+i*15}">{esc(ln)}</text>')
    return "\n".join(t)


PX = ["d1"]


def line(x1, y1, x2, y2, acc=False):
    return f'<line class="arrow{" acc" if acc else ""}" x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" marker-end="url(#{PX[0]}{"aha" if acc else "ah"})"/>'


def component_diagram():
    p = ['<svg class="diagram" viewBox="0 0 960 560" role="img" aria-labelledby="dg1t dg1d">',
         '<title id="dg1t">GoshCoder component diagram</title>',
         '<desc id="dg1d">Three frontends (fullscreen interface, line mode, run) use the runtime, which assembles the agent, tools, session recorder and extensions. The agent calls the responder, which resolves credentials through the catalog and talks to provider APIs over HTTPS. The session recorder writes JSONL files; the catalog reads auth.json and the bundled model data.</desc>',
         arrow_defs('d1')]
    PX[0] = 'd1'
    p.append('<rect class="lane" x="10" y="10" width="940" height="92" rx="10"/>')
    p.append('<text class="small" x="22" y="28">Frontends</text>')
    p.append(box(30, 36, 280, 58, "Fullscreen interface", ["main.rs event_loop · state.rs · ui.rs", "tui_login.rs · markdown.rs"], "box accent"))
    p.append(box(340, 36, 270, 58, "Line mode", ["run_line_interactive · line_editor.rs"]))
    p.append(box(640, 36, 290, 58, "CLI subcommands", ["run providers models auth sessions", "prompts ralph omni aperture trust"]))
    p.append(box(260, 140, 440, 66, "Session runtime (runtime.rs PreparedSession)", ["parse flags · choose model · build system prompt", "register tools and extensions · background refreshes"], "box accent"))
    for x in (170, 475, 785):
        p.append(line(x, 94, 480 if x == 475 else (330 if x == 170 else 630), 140))
    p.append(box(30, 250, 270, 96, "Agent loop", ["agent.rs  run_loop · tool exec", "turns.rs  retries · overflow", "compaction.rs  summaries", "llm.rs / stream.rs  types"], "box warm"))
    p.append(box(330, 250, 300, 96, "Tools", ["tools.rs  read write edit ls grep", "          find bash (workspace-confined)", "webaccess.rs  web_search", "computeruse.rs  mcp"]))
    p.append(box(660, 250, 270, 96, "Extensions", ["plannotator / planner_runtime", "ralph* · btw* · omniroute", "aperture* · advisor*", "agents* (eleven coding agents)"]))
    p.append(line(420, 206, 170, 250)); p.append(line(480, 206, 480, 250)); p.append(line(560, 206, 790, 250))
    p.append(line(300, 298, 330, 298, True))
    p.append(box(30, 392, 300, 82, "Responder (providers.rs)", ["8 protocols over blocking HTTPS + SSE", "bedrock.rs SigV4 · mistral.rs", "google_auth.rs · omni_prompt_tools.rs"], "box warm"))
    p.append(box(360, 392, 270, 82, "Catalog & credentials", ["catalog.rs  53 providers, auth order", "oauth.rs  OpenRouter sign-in", "data/catalog*.json (embedded)"]))
    p.append(box(660, 392, 270, 82, "Session recorder", ["session.rs  lifecycle · tree", "sessionlog.rs  v3 JSONL · locks", "sessions.rs · export_html.rs"]))
    p.append(line(165, 346, 165, 392, True)); p.append(line(330, 432, 360, 432))
    p.append(line(250, 346, 700, 392))
    p.append('<rect class="lane" x="10" y="500" width="940" height="50" rx="10"/>')
    p.append('<text x="40" y="530">Provider APIs (HTTPS)</text>')
    p.append('<text x="370" y="530">~/.goshcoder/agent/auth.json</text>')
    p.append('<text x="670" y="530">~/.goshcoder/agent/sessions/*.jsonl</text>')
    p.append(line(165, 474, 165, 505, True)); p.append(line(495, 474, 495, 505)); p.append(line(795, 474, 795, 505))
    p.append("</svg>")
    return "\n".join(p)


def sequence_diagram():
    cols = [("You / UI thread", 70), ("Turn thread", 240), ("Agent", 400), ("Responder", 560), ("Provider", 710), ("Recorder", 870)]
    p = ['<svg class="diagram" viewBox="0 0 960 520" role="img" aria-labelledby="dg2t dg2d">',
         '<title id="dg2t">Data flow of one prompt</title>',
         '<desc id="dg2d">Pressing Enter starts a turn thread, which may compact context, then asks the agent to prompt. The agent sends the context to the responder, which resolves credentials and streams the reply from the provider. Events flow back to the interface through a channel; tool calls are executed and their results sent in another request; every finished message is appended to the session file; failed turns are retried.</desc>',
         arrow_defs('d2')]
    PX[0] = 'd2'
    for name, x in cols:
        p.append(f'<rect class="box" x="{x-62}" y="12" width="124" height="30" rx="6"/><text x="{x}" y="32" text-anchor="middle" class="title">{esc(name)}</text>')
        p.append(f'<line x1="{x}" y1="42" x2="{x}" y2="505" class="arrow" stroke-dasharray="3 4"/>')
    steps = [
        (70, 240, 70, "Enter → submit_interactive_input → begin_interactive_turn"),
        (240, 400, 100, "turns::run_prompt: maybe_auto_compact, then Agent::prompt"),
        (400, 560, 130, "request_assistant(context, tools)"),
        (560, 560, 158, "catalog: resolve model + credential"),
        (560, 710, 186, "POST …/chat/completions · /responses · /v1/messages"),
        (710, 560, 214, "SSE events (text, thinking, tool calls)"),
        (560, 400, 242, "MessageEmitter → MessageUpdate events"),
        (400, 70, 270, "listener → mpsc channel → redraw"),
        (400, 870, 298, "MessageEnd → append JSONL entry"),
        (400, 400, 326, "tool calls → execute_tool_calls (threads)"),
        (400, 560, 354, "next request with tool results …"),
        (400, 240, 382, "AgentEnd (fsync session)"),
        (240, 240, 410, "finish_run: retry 2/4/8 s if retryable; compact"),
        (240, 70, 438, "TurnCompletion → status Ready"),
    ]
    for x1, x2, y, label in steps:
        if x1 == x2:
            p.append(f'<path class="arrow" d="M{x1},{y-8} h28 v14 h-26" marker-end="url(#d2ah)"/>')
            p.append(f'<text class="small halo" x="{x1+34}" y="{y+3}">{esc(label)}</text>')
        else:
            acc = x2 > x1
            p.append(line(x1, y, x2, y, acc))
            tx = min(x1, x2) + 6
            p.append(f'<text class="small halo" x="{tx}" y="{y-5}">{esc(label)}</text>')
    p.append("</svg>")
    return "\n".join(p)


def architecture():
    u = []
    u.append(unit("arch-overview", "Components", f"""
<p>GoshCoder is one binary crate (<code>goshcoder</code>, edition 2024) of about 104,000 lines in 49 modules under <code>src/</code>. It has no async runtime: work runs on OS threads with blocking <code>reqwest</code> HTTP, and the interface talks to them through channels. Model data is compiled in from <code>data/*.json</code>.</p>
{component_diagram()}
<p>Entry point: {src('src/main.rs',401,'main')} → {src('src/main.rs',416,'run')}, which dispatches subcommands; anything starting with <code>-</code>, or nothing, starts chat through <code>run_interactive</code>.</p>
""", audience="developer", topic="architecture", status="source"))

    mods = [
        ("main.rs", "CLI dispatch, fullscreen event loop, slash commands, line-mode chat, signal handling"),
        ("state.rs, ui.rs, markdown.rs", "Editor/palette state machine; Ratatui rendering; Markdown and terminal sanitising"),
        ("tui_login.rs, line_editor.rs", "<code>/login</code> inside the interface; raw-mode line editor"),
        ("runtime.rs, config.rs", "Flag parsing, model selection, session assembly; agent-directory paths"),
        ("agent.rs, turns.rs, compaction.rs", "Agent state machine and tool execution; retries and overflow; summaries"),
        ("llm.rs, stream.rs", "pi-compatible message types; streaming, SSE parsing, retry classification, thinking levels"),
        ("providers.rs, bedrock.rs, mistral.rs, google_auth.rs, omni_prompt_tools.rs", "Wire protocols and request builders"),
        ("catalog.rs, oauth.rs, provider_cli.rs", "Providers, models, credential store and resolution (with the logins no longer performed and the providers removed); the one sign-in, OpenRouter's; <code>providers/models/auth</code> commands"),
        ("tools.rs, webaccess.rs, computeruse.rs", "Workspace tools; web search; desktop-control MCP client"),
        ("session.rs, sessionlog.rs, sessions.rs, session_picker.rs, export_html.rs", "Session lifecycle, v3 JSONL store and locks, CLI, picker, HTML export"),
        ("resources.rs, prompts.rs", "Context files, SYSTEM.md, templates, skills; prompt archives"),
        ("plannotator.rs, planner_runtime.rs", "Planner state machine, browser review server, tool gating"),
        ("ralph.rs, ralph_runtime.rs, ralph_cli.rs", "Ralph loop store, prompts, tools, CLI"),
        ("btw.rs, btw_runtime.rs", "Side threads"),
        ("omniroute.rs, omni_cli.rs", "OmniRoute config, sync, commands"),
        ("aperture.rs, aperture_cli.rs, aperture_mcp.rs, aperture_tools.rs", "Aperture config and routing, wizard, MCP client, connector tools"),
        ("agents.rs, agents_rpc.rs, agents_relay.rs", "Coding agents GoshCoder runs: the bridge between an agent's turn and the agent loop, the JSON-RPC transport, the helper that brings Claude Code's permission prompts back"),
        ("agents_muse.rs, agents_acp.rs, agents_codex.rs, agents_claude.rs", "The drivers: Muse Code, the Agent Client Protocol (eight agents, one <code>Profile</code> each), Codex, Claude Code"),
    ]
    u.append(unit("modules", "Module map", f"""
{table(["Files (src/)", "Responsibility"], [[", ".join(src('src/'+f.strip(), label=f.strip()) for f in a.split(',')), b] for a, b in mods], "wrapcode")}
<p>The table is the 0.7.0 map with the agent modules added; the advisor's modules are described in <code>CONTINUE.md</code>. <code>grok_cli.rs</code>, <code>grok_accounts.rs</code> and <code>grok_imagine.rs</code> were deleted in 1.3.0 with the Grok CLI provider, and <code>copilot.rs</code> in 2.0.0 with the <code>github-copilot</code> provider. Ported files begin with a comment naming the pi source they were written against. The integration test {src('tests/aperture_core.rs')} recompiles <code>llm.rs</code> and <code>aperture.rs</code> as a separate crate.</p>
""", audience="developer", topic="architecture", status="source"))

    u.append(unit("dataflow", "What happens when you press Enter", f"""
{sequence_diagram()}
<ol class="steps">
<li>The key handler returns <code>Action::Submit</code>; {src('src/main.rs',2067,'submit_interactive_input')} decides between a new prompt, steering (a reply is running) and a follow-up (<kbd>Alt</kbd>+<kbd>Enter</kbd>). Templates and skills are expanded first.</li>
<li>{src('src/main.rs',2222,'begin_interactive_turn')} spawns a thread that calls {src('src/turns.rs',58,'turns::run_prompt')}: automatic compaction if near the limit, then {src('src/agent.rs',968,'Agent::prompt')}.</li>
<li>{src('src/agent.rs',1082,'run_loop')} records the message, polls steering, and calls the responder with the system prompt, messages and tools (cache retention short).</li>
<li>{src('src/providers.rs',1043,'catalog_assistant_responder')} resolves the model and credentials on every turn (a key, a gateway, cloud credentials or a stored login, which since 2.0.0 is never refreshed), applies gateway rewrites, builds the protocol request and streams it. A connect timeout of 30 s and an idle-read timeout of 300 s apply; there is no whole-request deadline.</li>
<li>Stream events become <code>MessageUpdate</code> events. The interface's listener pushes them into a channel; the event loop redraws when something changed or every 100 ms while busy, and a streaming reply at most about 30 times a second (20 on Windows).</li>
<li>Tool calls are validated and run in parallel threads (sequential for Ralph, Planner, desktop and connector tools and, since 2.1.0, for the calls a coding agent made, which are recorded in the agent's order). Results go back in the next request until a reply has no tool calls. Tool calls in a reply cut off by the length limit are never run.</li>
<li>The session recorder appends each finished message to the JSONL file and syncs it at the end of the run.</li>
<li>{src('src/turns.rs',80,'finish_run')} retries retryable errors (2, 4, 8 s), compacts and retries once on context overflow, and runs queued follow-ups.</li>
</ol>
""", audience="developer", topic="architecture agent", status="runtime"))

    u.append(unit("state-concurrency", "State, concurrency and cancellation", f"""
<ul>
<li><strong>Agent state</strong> is one mutex-protected struct; listeners are never called with it held, so they can call back in. <code>Agent::state()</code> clones the whole transcript. Until 1.3.0 the interface called it on every redraw; it now keeps an <code>agent::Snapshot</code>, which <code>Agent::refresh</code> brings up to date by copying only the messages added since, and the transcript, context figure, title and activity summary built from it are kept between frames (<code>TranscriptMemo</code> in <code>main.rs</code>). Measured on a 3.5 MB session: a key press went from 8.9 ms of CPU to 0.7 ms.</li>
<li><strong>Threads:</strong> one per prompt, one per tool call in a batch (unbounded), two pipe readers per process, one-shot background refreshes at session start (OmniRoute health, Aperture sync), a session-lock heartbeat, a termination watchdog, off-loop Auto Mode worker threads (since 2.3.3 so Jev, advisor, arbitration, and summarization waits never block the TUI), and (once a minute, while an agent session is open) a short-lived thread that puts coding-agent sessions unused for ten minutes to rest. There is also one watcher thread per monitored background verification job, for up to 4 hours by default (configurable via <code>backgroundMaxWaitSeconds</code>; previously 30 minutes).</li>
<li><strong>Cancellation</strong> is a shared flag per run. <code>bash</code> polls it every 10 ms and kills its process group; HTTP reads poll every 25 ms; the retry wait wakes on abort. Compaction and in-flight web searches cannot be cancelled.</li>
<li><strong>Locks on disk:</strong> <code>auth.json.lock</code> (OS advisory lock, 60 s wait); session <code>.lock</code> files (2 s heartbeat, 20 s stale).</li>
<li><strong>Signals:</strong> SIGTERM/SIGHUP abort the turn, close the session and exit with 128+n; a watchdog forces exit after 5 s (TERM) or 0.5 s (HUP). Verified: SIGTERM during a streaming reply exited 143 and saved the interrupted turn.</li>
</ul>
""", audience="developer", topic="architecture agent", status="runtime"))

    u.append(unit("data-formats", "Data formats", f"""
<h4>Session file (pi v3 JSONL)</h4>
{code('''{"type":"session","version":3,"id":"<uuidv7>","timestamp":"2026-10-08T17:58:02.342Z","cwd":"/path/to/project"}
{"type":"model_change","id":"c05aae73","parentId":null,"timestamp":"…","provider":"omni","modelId":"mock-coder"}
{"type":"message","id":"…","parentId":"c05aae73","timestamp":"…","message":{"role":"user","content":[…]}}''', "json")}
<p>Entry types: <code>message</code>, <code>model_change</code>, <code>thinking_level_change</code>, <code>compaction</code>, <code>branch_summary</code>, <code>label</code>, <code>session_info</code>, <code>transcript_reset</code> (GoshCoder's <code>/clear</code> marker), <code>custom</code> (<code>goshcoder.btw</code>, <code>goshcoder.planner</code>, <code>goshcoder.advisor</code>; the <code>grok-cli-…</code> entries that versions up to 1.2.0 wrote stay in a file and are no longer read) and <code>custom_message</code> (read only). Entries form a tree through <code>parentId</code>. pi's v1 and v2 files are migrated in memory and forked into a new v3 file when continued; the original is never rewritten. Limits: 16 MiB per entry, 256 MiB per file.</p>
<h4>auth.json</h4>
{code('''{
  "openai":    { "type": "api_key", "key": "…" },
  "openrouter": { "type": "oauth", "access": "…", "refresh": "", "expires": 9007199254740991 }
}''', "json")}
<p>pi-compatible. The second entry is what OpenRouter's sign-in stores: the API key it minted, in pi's shape for a login, with pi's never-expiring date. Unknown entry types are preserved, and so are entries GoshCoder does not use: a login for a provider it no longer has (<code>grok-cli</code>, <code>meta-muse</code>, and since 2.0.0 <code>openai-codex</code> and <code>github-copilot</code>) or no longer signs in to (<code>anthropic</code>, <code>meta</code>, and since 2.0.0 <code>xai</code> and <code>kimi-coding</code>) stays in the file until <code>auth logout</code> removes it. GoshCoder renews no login and writes no refreshed token. Written atomically (temporary file, fsync, rename) with mode 0600.</p>
<h4>Model catalog</h4>
<p><code>data/catalog.json</code> is generated from pi's model list and replaced wholesale; <code>data/catalog_extra.json</code> adds models pi lacks and <code>data/catalog_overrides.json</code> corrects fields. Tests fail when the generated data catches up with an extra or an override.</p>
""", audience="developer", topic="architecture sessions config", status="runtime"))

    u.append(unit("security-model", "Security and privacy boundaries", f"""
<ul>
<li><strong>Trust boundary:</strong> the workspace is untrusted input. Its <code>AGENTS.md</code> is quoted as context; its own <code>SYSTEM.md</code>, prompts and skills load only after <code>/trust</code>, and then the <code>SYSTEM.md</code> replaces the system prompt while its prompt templates become commands that can never shadow a built-in (<a href="#F-01">F-01</a>, <a href="#F-06">F-06</a>).</li>
<li><strong>File tools</strong> refuse paths and symlinks leading outside the workspace, best-effort (<a href="#F-28">F-28</a>). <code>bash</code> runs with your privileges and environment.</li>
<li><strong>Network:</strong> requests go to the configured provider, plus: OpenRouter's sign-in endpoints during <code>auth login openrouter</code>, the only login there is; Exa/OpenAI/Kagi for web search; <code>models.dev</code> for Aperture; GitHub through <code>gh</code> for <code>/share</code>. Nothing is sent elsewhere; there is no telemetry.</li>
<li><strong>Local servers</strong> (the callback of OpenRouter's sign-in, Planner review) bind to 127.0.0.1, check the Host header, use no-store and CSP headers, and validate a CSRF token (OpenRouter's callback, which carries no state, uses a random path instead). Any local user can reach them (<a href="#F-54">F-54</a>).</li>
<li><strong>Secrets</strong> are stored 0600 and never echoed; credential types have no debug output. Session transcripts are not redacted.</li>
<li><strong>Exports</strong> are script-free HTML with <code>default-src 'none'</code>; verified: 0 <code>&lt;script&gt;</code> tags and that CSP in an exported file.</li>
</ul>
""", audience="developer maintainer", topic="architecture security", status="runtime"))

    return chapter("architecture", "Architecture", '<p class="lead">How the program is put together, for people reading or changing the code.</p>', "\n".join(u))


def development():
    u = []
    u.append(unit("dev-setup", "Working on GoshCoder", f"""
{code('''make check          # rustfmt check, cargo check, Clippy -D warnings, tests, hermetic tests, cargo audit
make test           # cargo test --workspace --all-targets --locked
make lint           # Clippy with -D warnings
make tools          # cargo-audit, cargo-llvm-cov, cargo-zigbuild
make cover          # coverage when cargo-llvm-cov is installed''')}
<p>At the 0.7.0 update, <code>make check</code> was clean with cargo-audit installed: rustfmt, Clippy under <code>-D warnings</code> and the whole suite passed, and <code>.cargo/audit.toml</code> ignored nothing. The 0.7.0 audit toolchain was {META['toolchain']}; the current toolchain is {META['current_toolchain']}.</p>
<p>Ports are written against local clones of pi and of each adapted extension under <code>reference/</code> (gitignored); <code>CONTINUE.md</code> lists the upstream version each adaptation follows.</p>
{code("git clone https://github.com/earendil-works/pi reference/earendil-works_pi")}
<p>Conventions (from <code>CONTINUE.md</code>): name the pi source file at the top of a ported file; comments explain why; tests assert observable behaviour with injected environments, temporary agent directories and loopback fake servers; no new crate without a reason that survives <code>cargo audit</code> and the licence collection.</p>
""", audience="developer", topic="development", status="runtime"))

    u.append(unit("dev-manual-testing", "Testing the interface without a provider account", f"""
<p>The screenshots in this handbook were made this way. Run a small OpenAI-compatible server on localhost that answers <code>GET /v1/models</code> and streams <code>POST /v1/chat/completions</code>, then point an isolated agent directory at it:</p>
{code('''export GOSHCODER_AGENT_DIR=$(mktemp -d)
goshcoder omni setup            # URL: http://127.0.0.1:18080, blank key
goshcoder -m omni/<model-id>''')}
<p>Driving the interface in <code>tmux</code> (<code>send-keys</code>, <code>capture-pane -e</code>) gives reproducible captures, including tool calls, retries (answer HTTP 500) and errors (HTTP 400).</p>
""", audience="developer", topic="development", status="runtime"))

    u.append(unit("dev-catalog", "Updating model data", f"""
<p><code>data/catalog.json</code> is produced by pi's <code>scripts/generate-models.ts</code> run against <code>reference/pi</code>; hand edits are lost on the next regeneration. Put models pi does not have in <code>catalog_extra.json</code> and corrections in <code>catalog_overrides.json</code> (a partial model object whose top-level keys replace the generated ones; <code>id</code> and <code>provider</code> are refused). <code>xhigh</code> and <code>max</code> reasoning levels are offered only when a model's <code>thinkingLevelMap</code> lists them.</p>
""", audience="developer", topic="development providers", status="source"))
    u.append(unit("dev-handbook", "Updating this handbook", f"""
<p>This page is generated. Its content lives in Python modules under <code>docs/handbook/src/</code> (<code>hb_part1.py</code> overview and getting started, <code>hb_part2.py</code> user manual, <code>hb_part3.py</code> architecture through coverage, <code>hb_findings.py</code> audit findings, <code>hb_lib.py</code> styles, scripts and helpers). Regenerate with the standard library only:</p>
{code("python3 docs/handbook/src/build.py")}
<p>The build reports missing anchors, missing screenshots and duplicate ids. Screenshots are PNG files in <code>docs/handbook/screenshots/</code>; replace them when the interface changes, and update the version, revision and audit date in <code>META</code> in <code>hb_lib.py</code>.</p>
""", audience="developer maintainer", topic="development docs", status="runtime"))
    return chapter("development", "Development", '<p class="lead">Building, testing and changing the code.</p>', "\n".join(u))


def build_release():
    u = []
    targets = [
        ("build", "Release binary in <code>bin/</code>, stamped with <code>git describe</code> through <code>GOSHCODER_VERSION</code>"),
        ("install / uninstall", "Copy to / remove from <code>$CARGO_INSTALL_ROOT/bin</code> or <code>~/.cargo/bin</code>"),
        ("run", "Build and start chat"),
        ("check", "<code>fmt-check vet lint test test-hermetic vuln</code>"),
        ("fmt, fmt-check, vet, test, test-race, test-hermetic, lint, vuln, cover, tools", "Individual steps (<code>test-race</code> is an alias of <code>test</code>; <code>vuln</code> and <code>cover</code> skip when the tool is missing)"),
        ("dist", "Release archives for this host: Linux builds linux/amd64, linux/arm64 (musl) and windows/amd64 with cargo-zigbuild; macOS builds both Apple targets"),
        ("dist-name, checksums, clean-dist, clean, help", "Archive name helper, <code>dist/checksums.txt</code>, cleanup, target list"),
    ]
    u.append(unit("makefile", "Makefile targets", f"""
{table(["Target", "What it does"], [[f"<code>{a}</code>", b] for a, b in targets], "wrapcode")}
<p><code>make dist</code> also needs <code>zig</code>, <code>zip</code>, <code>python3</code> and the Rust targets installed with <code>rustup target add</code>. Each archive contains the binary, <code>README.md</code>, <code>NOTICE</code>, <code>LICENSE</code> and a <code>licenses/</code> directory gathered by <code>scripts/collect-licenses.sh</code>, which fails the build if a dependency has no licence text.</p>
""", audience="developer maintainer", topic="build", status="runtime"))

    u.append(unit("ci", "Continuous integration", f"""
<p><code>.github/workflows/ci.yml</code> runs on every push to <code>main</code> and every pull request: build and test (with the hermeticity probe) on Linux, macOS and Windows; rustfmt, Clippy and <code>cargo audit</code> on Linux; shellcheck on <code>install.sh</code> and a parse check of <code>install.ps1</code>; and <code>make dist</code> on Linux and macOS, keeping every release archive as a downloadable artifact. The Linux job then runs <code>scripts/release-roundtrip.sh</code>, which serves a fresh archive and runs the real <code>install.sh</code> against it, including a tampered copy it must refuse.</p>
""", audience="developer maintainer", topic="build", status="source"))

    u.append(unit("release", "Cutting a release", f"""
<ol class="steps">
<li>Bump the version in <code>Cargo.toml</code> (and <code>Cargo.lock</code>), the Makefile and both installers, and merge to <code>main</code>.</li>
<li>Push a <code>vX.Y.Z</code> tag, or run <code>.github/workflows/release.yml</code> by hand naming the tag.</li>
<li>The workflow runs <code>make check</code>, builds every archive with <code>make dist</code> on Linux and macOS, writes one <code>checksums.txt</code> and publishes the release; a tag with a <code>-</code> suffix becomes a pre-release, because both installers follow <code>releases/latest</code>.</li>
</ol>
<p>Only the publishing job can write to the repository, checkouts keep no token, and actions are pinned by commit SHA (<a href="#F-45">F-45</a>).</p>
""", audience="maintainer", topic="build", status="source"))
    return chapter("build-release", "Build and release", '<p class="lead">Packaging, CI and the release workflow.</p>', "\n".join(u))


def troubleshooting():
    items = [
        ("ts-no-model", "“no authenticated model is available”", "<code>run</code> or a prompt with no provider configured.", "Run <code>goshcoder providers</code>, then <code>goshcoder auth set &lt;provider&gt;</code>, or set the provider's API-key variable. Or use a coding agent you have installed and signed in to: <code>-m codex-cli/default</code> and the like. In chat, <code>/login</code>.", "runtime"),
        ("ts-unknown-model", "error: unknown model \"…\"", "A <code>-m</code> value or <code>GOSHCODER_MODEL</code> that is not in the catalog, or whose provider is not configured.", "Check <code>goshcoder models</code>. Unset or fix <code>GOSHCODER_MODEL</code>; an invalid value stops chat from starting.", "runtime"),
        ("ts-removed-provider", "error: unknown model \"openai-codex/…\". The openai-codex provider was removed in 2.0.0: GoshCoder no longer signs in to a ChatGPT plan. …", "The model is on a provider GoshCoder no longer has: <code>openai-codex</code> or <code>github-copilot</code> (removed in 2.0.0), <code>grok-cli</code> (1.3.0) or <code>meta-muse</code> (1.2.0). The same sentence follows <code>unknown provider</code>, and appears in a startup notice when the saved default model or a resumed session was on one.", "To use the plan, install the vendor's agent, sign in to it there, and pass the model the message names: <code>-m codex-cli/default</code>, <code>-m copilot-cli/default</code>, <code>-m grok-build/default</code> or <code>-m muse-code/default</code>. <code>goshcoder auth logout &lt;provider&gt;</code> removes the login it left in <code>auth.json</code>. See <a href=\"#removed-logins\">Sign-ins removed in 1.3.0 and 2.0.0</a>.", "source"),
        ("ts-tool-not-found", "✗ ls: Tool ls not found (in <code>run</code>)", "<code>run</code> has no tools by default.", "Add <code>-tools</code>.", "runtime"),
        ("ts-unknown-command", "unknown command /x; /help lists the available commands", "A typo, or a documented command that does not exist (<code>/use-default-tui</code>, <code>/logout</code>).", "Use <code>/help</code>. To remove a credential use <code>goshcoder auth logout &lt;provider&gt;</code>.", "runtime"),
        ("ts-ralph-sync", "error: synchronize Ralph loop: refusing Ralph path … because it is a symlink or escapes the workspace directory", "The workspace's <code>.ralph</code> is a symlink or a file.", "Start with <code>-ralph=false</code>, or remove/replace <code>.ralph</code> with a real directory.", "runtime"),
        ("ts-retrying", "provider request failed with status 500 … Retrying in 2s (retry 1 of 3)", "A transient provider error.", "Wait, or press <kbd>Esc</kbd> to stop retrying. Persistent errors: check the provider's status page.", "runtime"),
        ("ts-400", "provider request failed with status 400: …", "The provider rejected the request (bad parameter, model unavailable for your account, context too long).", "Read the provider's message; try another model; <code>/compact</code> if the context is large.", "runtime"),
        ("ts-retired-login", "provider \"anthropic\" has no credentials GoshCoder can use. The Claude subscription login stored in auth.json is not used: …", "A credential of a sign-in that 1.3.0 or 2.0.0 removed (the Claude Pro/Max login, a Claude subscription token in <code>ANTHROPIC_OAUTH_TOKEN</code> or given as a key, the Meta login, and since 2.0.0 the Grok subscription login of <code>xai</code> and the Kimi Code login of <code>kimi-coding</code>) is what the provider resolves to. It is not used, and an API key behind it is not used in its place.", "To use the plan, run the vendor's agent: <code>-m claude-code/default</code>, <code>-m muse-code/default</code>, <code>-m grok-build/default</code> or <code>-m kimi-cli/default</code>. To use the API instead, <code>goshcoder auth logout &lt;provider&gt;</code> (or unset the variable the message names), then set the API key. See <a href=\"#removed-logins\">Sign-ins removed in 1.3.0 and 2.0.0</a>.", "source"),
        ("ts-oauth-expired", "the login stored for \"…\" has expired or holds no token, and GoshCoder cannot renew it; …", "A login in <code>auth.json</code> has run out. Since 2.0.0 nothing renews a stored login. OpenRouter's stored key does not expire, so this is a login another tool stored (pi's, for <code>radius</code>) or an entry with no token in it.", "Sign in again with the tool that stored it, or run <code>goshcoder auth logout &lt;provider&gt;</code> and use an API key. For <code>openrouter</code>, run <code>goshcoder auth login openrouter</code>. A key in the environment is not used in its place. (Until 1.3.1 the message was “OAuth credential for … is no longer authorized”, and a transient refresh failure was retried after 30 s.)", "source"),
        ("ts-auth-lock", "timed out after 60s waiting for another process to release auth.json", "Another GoshCoder process holds the credential lock, or pi left a lock directory (F-20).", "Close other sessions; if pi is involved, remove a stale <code>auth.json.lock</code> directory.", "source"),
        ("ts-compact", "there is not enough conversation history to compact", "<code>/compact</code> with fewer than three messages in context.", "Nothing to do.", "runtime"),
        ("ts-planner-browser", "Planner: could not open a browser (…). Open this URL to continue the review", "No browser launcher (headless machine).", "Open the printed <code>http://127.0.0.1:…/</code> URL in a browser on the same machine (e.g. through an SSH port forward).", "runtime"),
        ("ts-planner-nochanges", "there are no changes to review", "<code>/planner-review</code> with a clean working tree and index.", "Make changes, stage them, or pass a pull-request URL.", "runtime"),
        ("ts-omni-tty", "OmniRoute setup requires an interactive terminal", "<code>goshcoder omni setup</code> with redirected input.", "Run it in a terminal (or <code>/omni setup</code> in chat), or set <code>OMNIROUTE_URL</code>.", "runtime"),
        ("ts-export-missing", "…: No such file or directory (os error 2) after /export", "The target directory does not exist.", "Create the directory first.", "runtime"),
        ("ts-busy", "Session opened read-only / “another process took over this session”", "The session is open in another window, or its lock was taken over.", "Close the other window; use <code>/clone</code> to continue separately.", "source"),
        ("ts-too-small", "Terminal is too small", "Window below 20×8 cells.", "Enlarge the terminal.", "runtime"),
        ("ts-garbled", "Terminal left in a strange state after a crash", "The process was killed with SIGKILL, or a worker panicked (F-22).", "Run <code>reset</code> (or <code>stty sane</code>). Sessions are intact up to the last completed message.", "inferred"),
        ("ts-select-text", "Cannot select text with the mouse", "The interface captures the mouse.", "Hold <kbd>Shift</kbd> (or your terminal's bypass modifier) while dragging. Login URLs are also copied to the clipboard automatically.", "source"),
        ("ts-broken-pipe", "error: Broken pipe (os error 32)", "Piping <code>sessions show</code> into <code>head</code> or similar.", "Harmless; the output you saw is complete up to that point.", "runtime"),
        # 2.1.0: the notices of the end-of-turn review, loops on a coding agent
        # and commands left running. Read in the source and covered by tests
        # against scripted stand-ins; not reproduced by hand.
        ("ts-review-not-made", "The review was not made yet: … The primary model has been asked to put that right; the review is asked for again when it has.", "The advisor's policy required a final review when a coding agent's turn ended, and the review could not rest on the evidence GoshCoder recorded: the agent's last check ran before its latest change to the code, or a check it started is still running. Nothing was sent to the advisor. Until 2.1.0 the run ended here.", "Nothing to do. The agent has been sent back to run its checks again, and the review is asked for when it finishes, at most three times. Since 2.1.1 being told to wait for a check that is still running is not counted among those three; it has a count of its own, also three. <kbd>Esc</kbd> stops it. See <a href=\"#advisor\">Advisor</a>, <em>At the end of a turn</em>.", "source"),
        ("ts-review-owed", "A final review is still required for this task, and it was not made: … The primary model was sent back once to bring the evidence up to date. Your next message goes on with this task; …", "The primary was sent back for current evidence and its checks are still older than the latest change to the code: it came back without rerunning them, or changed files again after them each of three times. Since 2.1.1 the notice counts the times GoshCoder sent the primary back, not the times a review was refused; one that was never sent back gets <a href=\"#ts-review-told\">the wording below</a>.", "Send a message: the same task goes on, and its end asks for the review again once a check has been run after the last change. Or run <code>/advisor consult</code> to ask for the review yourself. <code>/advisor status</code> says which evidence is stale.", "source"),
        ("ts-review-agent", "The policy requires a final review of this work, and it has not been made. Your next message goes on with this task, or run /advisor consult to ask for the review yourself.", "The primary is a coding agent, the policy requires a final review of its work, and the run ended before one was made. (For a model that was to ask for its own review, the notice is still “the primary model finished without one”.)", "Send your next message to go on with the same task; its end asks for the review again. Or run <code>/advisor consult</code>.", "source"),
        ("ts-advisor-paused", "The advisor is paused: … Nothing more is asked of it until you decide: /advisor retry asks again, /advisor override allows what is waiting once, and the limits are set in /advisor.", "A consultation the policy requires could not be made at the end of a coding agent's turn. The reason is in the message, for example <code>A final review is required, but the limit of 8 advisor consultations for one task has been reached.</code> GoshCoder says this itself because an agent is not told to tell you; until 2.1.0 nobody was told.", "For a limit, raise <em>Consultations per task</em> (or <em>per session</em>) in <code>/advisor</code>. <code>/advisor retry</code> lifts the pause so that the consultation is asked for again; <code>/advisor override</code> lets what is waiting through once, without advice. Your next message goes on with the same task.", "source"),
        ("ts-loop-held", "loop \"x\" is held at iteration N: something the session requires is owed before it goes on.", "A <a href=\"#ralph\">Ralph loop</a> on a coding agent did not start its next iteration, because the advisor's policy requires something that only you can settle now. The advisor's notice with it says what: a pause (a consultation limit reached, for one), a disagreement at the revision limit, an <code>escalate</code>, or a review still owed after the agent was sent back. A loop left to run is one task, so under Strict a long loop reaches the limit of 8 consultations a task.", "Settle what the advisor's notice names (the entries above). The loop stays active at that iteration meanwhile.", "source"),
        ("ts-loop-not-closed", "loop \"x\" is not closed yet: the work was said to be complete, and something the session requires is still owed. It stays at iteration N; once that is settled, the loop is closed.", "The reply carried the completion marker while the advisor's policy still required something only you can settle. Since 2.1.0 the marker does not close a loop in that state, whichever model or agent runs it.", "Settle what the advisor's notice names; the claim is kept, and the loop is then closed. <code>/ralph complete</code> ends the loop yourself.", "source"),
        ("ts-loop-paused", "paused x at iteration N: the agent says it cannot go on without you. /ralph resume x continues it.", "A coding agent in a Ralph loop ended its reply with <code>&lt;promise&gt;BLOCKED&lt;/promise&gt;</code>, as the loop's prompt tells it to when it needs you. The same notice reading <code>the agent ended 2 turns in a row without doing anything</code> means it ran nothing two turns running.", "Read the agent's reply, give it what it needs, and run <code>/ralph resume &lt;name&gt;</code>.", "source"),
        ("ts-background-wait", "Muse Code ended its turn with `…` still running in the background. Waiting for its result before going on; what it said above is a report on the way, not the end of the work.", "Muse Code moved a command to the background and ended its turn. GoshCoder tracks it in an authoritative background-job record and waits for the command's end so running tests are never counted as passed, and neither mandatory reviews nor phase completions bypass unfinished verification.", "Wait: when the command finishes, its exit status is recorded and GoshCoder resumes automatically. <kbd>Esc</kbd> stops the wait; a message you send ends it and goes to the agent. Since 2.3.3 the default ceiling is 4 hours (<code>14,400 s</code>, configurable via <code>backgroundMaxWaitSeconds</code>; previously 30 minutes), after which an expired job is recorded as unconfirmed rather than passed. See <a href=\"#agents\">Coding agents</a>, <em>Commands left running in the background</em>.", "runtime"),
        # 2.1.1: the notices of an agent that advises and uses a tool of its
        # own, and of evidence freshness. The first and the fourth are the
        # symptoms of 2.1.0, seen in real use; the rest are read in the
        # source and covered by its tests.
        ("ts-advisor-tool-call", "Advisor: unavailable (invalid-response): The advisor tried to call a tool instead of giving advice; its reply was discarded.", "In 2.1.0 and before, a coding agent consulted as the advisor had read the project with its own reading tools, which a consultation allows (Claude Code is started with exactly <code>Read</code>, <code>Glob</code> and <code>Grep</code>). GoshCoder took the reply for an attempt to call a tool and threw the advice away. Where the consultation was required the session paused (<code>Gated work is paused until you decide</code>) and a <a href=\"#ralph\">Ralph loop</a> was held.", "Upgrade to 2.1.1: an agent that advises may read the project, and its advice is taken. In 2.1.1 a consultation fails this way only when the advisor did something other than read, twice (an agent used a tool of its own for more than reading, or a model wrote a tool call): its first reply was discarded, it was asked once more to answer without tools, and the second reply came with the same kind of thing. The failure is still <code>invalid-response</code> and its message ends <code>…Both replies were discarded and no advice was taken.</code> A required consultation then pauses the task until you retry (<code>/advisor retry</code>), override once (<code>/advisor override</code>) or turn the advisor off. See <a href=\"#advisor-agent-reads\">Advisor</a>, <em>A coding agent as the advisor</em>.", "source"),
        ("ts-advisor-reply-discarded", "The advisor's first reply was discarded: it used a tool of its own for more than reading the project (`edit` of x). It was asked again and answered without tools.", "A coding agent consulted as the advisor did more than read the project: a write, an edit, a command that changes, builds, tests or runs something, a credential file, a file outside the project, or a tool GoshCoder does not recognise. Its turn was stopped and the reply discarded. It was asked once more, in a message that begins <code>Advisor correction:</code>, and answered.", "Nothing to do. The advice you were shown is the second answer, and nothing was approved by the reply that was discarded. The note is kept with the consultation's record. See <a href=\"#advisor-agent-reads\">Advisor</a>, <em>A coding agent as the advisor</em>.", "source"),
        ("ts-advisor-call-carried-out", "… That call was carried out before it could be refused (`edit` of x): a consultation is not to change or run anything, so look at what it did.", "Added to the note above. The advisor is an agent that cannot be held to reading from outside (Antigravity, Kiro, OpenCode; Mistral Vibe and Grok Build are held to it only as far as they ask as documented), and it carried out a call that was not reading before anything could refuse it.", "Look at what the call did: the note names it, here an <code>edit</code> of <code>x</code>. The reply that came with it was discarded all the same. See <a href=\"#agents\">Coding agents</a>, <em>Planning</em>, for what holds each agent to reading.", "source"),
        ("ts-hash-as-check", "A final review needs current evidence, and the last check, `copy-item &amp;&amp; get-filehash &amp;&amp; select-object`, ran before the latest 4 changes to the files, so its result (pass) says nothing about the code as it is.", "A defect of 2.1.0, seen on Windows with a test still running and writing build output and logs. A listing of file hashes was recorded as a check, and its exit status of zero as a pass. A test run with its output redirected to a log was recorded as a change to the files, so each rerun made the evidence one change staler. Every request for the final review was refused; after a few rounds the notice said <code>The primary model was sent back 3 times to bring the evidence up to date</code>, the session went back to Ready and a <a href=\"#ralph\">Ralph loop</a> was held.", "Fixed in 2.1.1: upgrade. There a hash, a copy, a look-up and a <code>git</code> command are never checks, what a command writes to build output that is not the project's is not a change to the code, and a refusal is not counted as being sent back. A notice of this form that names your tests or your build is the rule working: run the check again after the last change. See <a href=\"#advisor-evidence-freshness\">Advisor</a>, <em>Evidence freshness: what 2.1.1 corrected</em>.", "source"),
        ("ts-review-told", "A final review is still required for this task, and it was not made: … The primary model was told so when the review was asked for, and ended its turn with the evidence as it was. …", "A final review is owed and could not rest on the evidence. This wording means the primary was never sent back for it: it was told that the evidence was not current when the review was asked for, and its turn ended with the evidence as it was. When the primary was sent back the notice says <code>…was sent back once…</code> or <code>…was sent back N times…</code> (<a href=\"#ts-review-owed\">the entry above</a>). Until 2.1.1 every refusal was counted as a time the primary was sent back, whoever had asked.", "Send a message: the same task goes on, and its end asks for the review again once a check has been run after the last change. Or run <code>/advisor consult</code> to ask for the review yourself. <code>/advisor status</code> says which evidence is stale.", "source"),
        ("ts-no-failure-seen", "no failure seen in its output (its own exit status was not reported: it was piped on, or other commands ran after it)", "How a check is reported to the advisor when other commands on its line ran whatever it did (<code>;</code>, a new line, <code>||</code>, a pipe). A line's exit status is its last command's, so the check did not report its own. GoshCoder read its output, found nothing that says it failed, and says so in these words and not as passed. Until 2.1.1 the last command's status stood for the check.", "Nothing is wrong, and the advisor judges. To have the check's own status count, make it the last command on its line or let the line hand the status on: <code>&amp;&amp;</code> to the end, <code>set -e</code>, <code>; exit $?</code>, <code>|| exit 1</code>, or in PowerShell <code>if ($LASTEXITCODE -ne 0) { exit … }</code>. A status the line prints for itself (<code>exit=1</code>, <code>rc=2</code>, <code>exit code: 1</code>) is read as well.", "source"),
        # 2.2.0: Independent Arbitrator and official-interface allowance reporting.
        ("ts-arbitrator-unsafe", "cannot be used as an independent arbitrator because it cannot enforce read-only execution", "You tried to configure <code>antigravity</code>, <code>kiro-cli</code>, or <code>opencode-cli</code> (or an agent session that does not enforce read-only mode) as the Independent Arbitrator. Those three agents cannot be held strictly read-only from outside.", "Choose a native API model, a gateway model, or a read-only-enforced coding agent (<code>codex-cli</code>, <code>claude-code</code>, <code>muse-code</code>, <code>copilot-cli</code>, <code>kimi-cli</code>, <code>mistral-vibe</code>, <code>grok-build</code>, or <code>devin-cli</code>). See <a href=\"#arbitrator\">Independent Arbitrator</a>.", "runtime"),
        ("ts-arbitrator-paused", "Arbitration #N … pausing for your decision / Independent arbitrator unavailable", "The arbitrator returned <code>escalate_to_user</code>, returned a malformed or contradictory verdict, tried to resolve a high-risk approval or advisor <code>escalate</code>, hit its task/session budget, or could not be reached. Arbitration always fails closed.", "Review <code>/advisor arbitrator history N</code> and reply with your decision, run <code>/advisor retry</code> or <code>/advisor override</code>, or raise <code>arbitrator.maxPerTask</code> / <code>arbitrator.maxPerSession</code> in <code>/advisor</code>.", "runtime"),
        ("ts-allowance-unavailable", "allowance: unavailable", "The active coding agent or provider does not expose subscription allowance through its official interface (standard ACP has no universal subscription quota RPC unless an agent advertises <code>agentCapabilities.quota</code>; Claude Code only emits <code>rate_limit_event</code> passively during turns).", "Nothing is wrong: GoshCoder reports unavailable rather than scraping private endpoints or fabricating percentages. Check the vendor's CLI or account page directly for plan quota details. See <a href=\"#agents-usage\">Usage, allowance and rate-limit reporting</a>.", "runtime"),
        # 2.3.0: Intelligent Auto Mode (TypeSafe Jev).
        ("ts-auto-jev-auth", "decision engine authentication: HTTP 401 / 403", "Auto Mode's Jev decision engine could not authenticate with TypeSafe (<code>TYPESAFE_API_KEY</code>) or OpenRouter (<code>OPENROUTER_API_KEY</code>).", "Save a valid key with <code>/login</code> or export the environment variable, then verify with <code>goshcoder auto test</code>. See <a href=\"#auto-mode\">Intelligent Auto Mode</a>.", "runtime"),
        ("ts-auto-shadow-external", "Shadow evaluation of historical sessions against an external provider requires explicit opt-in", "You ran <code>/auto shadow</code> while the Jev endpoint points to a non-loopback remote server without enabling <code>decision.allowShadowExternal</code>.", "Enable <code>decision.allowShadowExternal: true</code> in <code>/auto settings</code> if you intentionally authorize sending historical session prompts to your external Jev provider, or evaluate against a local test endpoint.", "runtime"),
        ("ts-auto-billing-fallback", "skipped fallback profile ... would change billing arrangement without allowBillingChangeOnFallback", "A primary subscription or coding-agent profile failed validation or hit a limit and its fallback uses a different billing arrangement (for example metered API billing).", "Either keep billing isolated (configure a same-billing fallback) or explicitly set <code>allowBillingChangeOnFallback: true</code> on that profile in <code>/auto profiles</code>.", "runtime"),
        # 2.3.2: Audit result contract, 2.3.1 session recovery, substitute advisor independence.
        ("ts-auto-audit-result-missing", "refusing to declare audit clean (result-unavailable / result-malformed)", "During Independent Audit Stage 2, the executor produced narrative text or malformed JSON without submitting a valid structured audit result via <code>submit_audit_result</code> (or a fenced <code>goshcoder-audit-result-v1</code> JSON block) after 2 bounded clarification turns.", "Inspect <code>goshcoder auto audit status</code> (the original audit narrative is preserved), submit a validated JSON file with <code>goshcoder auto audit submit &lt;file.json&gt;</code>, or run <code>/auto resume</code> so the auditor submits the structured result.", "runtime"),
        ("ts-auto-231-recovery", "Audit recovery warning: legacy 2.3.1 unvalidated audit-complete transition", "GoshCoder loaded an existing 2.3.1 workspace state that transitioned <code>independent-audit-stage-2 -&gt; implementation</code> without a validated structured audit result.", "Run <code>goshcoder auto audit recover</code> to return safely to Independent Audit Stage 2 without losing budgets or inventing findings, then submit the validated result via <code>goshcoder auto audit submit &lt;file.json&gt;</code> or resume interactively.", "runtime"),
        ("ts-advisor-sub-conflict", "arbitration refused: substitute advisor cannot arbitrate its own disputed verdict", "An explicitly authorized substitute advisor (such as the configured arbitrator acting temporarily while the primary advisor was unavailable) issued the disputed <code>revise</code> verdicts currently in standoff.", "Resolve the objection directly with the primary advisor or user intervention; self-arbitration is strictly prohibited to preserve independent technical review.", "runtime"),
        # 2.3.3: 2.3.2 paused-low-confidence recovery, stagnant hardening pause, UnmonitoredExternal background jobs.
        ("ts-auto-232-paused-low-conf", "paused-low-confidence (paused -&gt; hardening) after all blocking findings were resolved and advisor returned proceed", "A 2.3.2 session completed all mandatory hardening criteria (0 open blocking findings, structured <code>resolve_audit_findings</code> submitted, advisor <code>proceed</code>), but 2.3.2 let a low-confidence Jev checkpoint (for example 52% against 85%) veto the transition back to the sustained return profile.", "Upgrade to 2.3.3 and run <code>/auto resume</code> (or <code>goshcoder auto resume</code>). GoshCoder deterministically verifies all mandatory hardening gates and activates the configured return profile automatically while preserving all 9 findings, consultation history, budgets, and the exact suspended Ralph iteration count: without repeating hardening or the completed audit.", "runtime"),
        ("ts-auto-hardening-stagnant", "Hardening paused: 3 consecutive continuation turns with no verifiable progress (or continuation limit reached)", "During autonomous hardening continuation, the executor completed 3 consecutive turns with no newly closed findings, no fresh passing verification checks, and no newly observed background progress (or hit <code>maxHardeningContinuationTurns</code>, default 32).", "Inspect the transcript and <code>/auto status</code> to see which blocking findings or verification checks remain unsatisfied, unblock the issue, and run <code>/auto resume</code>.", "runtime"),
        ("ts-bg-unmonitored-external", "Background job recorded as UnmonitoredExternal (provider does not expose PID/exit notification)", "An external coding agent such as Claude Code started a background command (for example via <code>run_in_background</code>) without exposing a monitored PID or structured exit notification to GoshCoder.", "GoshCoder explicitly marks the job <code>UnmonitoredExternal</code> and never assumes it passed or allows deterministic hardening completion while it remains unconfirmed. Wait for the agent to report verified completion (or run a synchronous verification command / monitored process) before submitting <code>resolve_audit_findings</code>.", "runtime"),
        # 2.3.4: Profile drift during active missions, model identity discovery, bounded rate-limit recovery.
        ("ts-auto-profile-drift", "Profile drift detected during active audit: configured: codex-cli/default, persisted session: omni/google/gemini-neon", "You updated your global engineering profiles in <code>auto.json</code> while an Auto Mode mission or independent audit was paused on an earlier provider. GoshCoder refuses to silently mix auditors or fall back to the previous metered provider.", "Run <code>goshcoder auto profile reapply --resume</code> (or <code>/auto profile reapply --resume</code> inside chat). GoshCoder validates the updated provider, model, reasoning, auth, and CLI binary first, archives incomplete audit evidence, opens a fresh isolated Stage 1 session without double-counting unique audits, and preserves all accumulated budgets, findings, consultations, Git state, and Ralph iterations.", "runtime"),
        ("ts-rate-limit-recovery", "Rate limited (HTTP 429): retry N/M in Xs (Retry-After) on same provider", "A provider returned a temporary HTTP 429 rate limit or overload error. GoshCoder applies the configurable <code>rateLimitRecovery</code> backoff policy (honoring <code>Retry-After</code> headers with live countdowns) and never silently switches to metered APIs or treats a temporary 429 as an exhausted subscription allowance.", "Wait for the automatic same-provider retry, press <kbd>Esc</kbd> to cancel immediately, or adjust <code>rateLimitRecovery.*</code> via <code>/auto set</code>. If the cumulative wait cap is exhausted, GoshCoder pauses cleanly with your session intact.", "runtime"),
        # 2.3.5: Deterministic Stage 1 -> Stage 2 recovery & audit-specific advisor association.
        ("ts-auto-234-stage1-recovery", "Completed Stage 1 audit result persisted (`audit-1-5`) awaiting advisor review / Stage 2 reconciliation", "In 2.3.4, a completed Stage 1 structured result submitted via external MCP relay could stay idle in Stage 1 when Jev retained Stage 1 or advisor review lacked audit-specific binding, and <code>/auto resume</code> re-dispatched Stage 1.", "Upgrade to 2.3.5+ (<code>install.ps1 -FromSource</code> on Windows or <code>install.sh --from-source</code> on Linux/macOS) and run <code>goshcoder -continue</code> (or <code>goshcoder auto resume</code> / <code>/auto resume</code>). Do NOT delete state or reset the mission: all Stage 1 findings, budgets, and archived attempts are preserved, missing audit-specific advisor approval is obtained automatically without fabricating it, and Stage 2 reconciliation advances deterministically once.", "runtime"),
        # 2.3.6: Non-atomic Hardening/audit mismatch recovery, Codex MCP selective approval, advisor timeouts & Ralph sidebar.
        ("ts-auto-235-hardening-mismatch", "Lifecycle Hardening running under incompatible `audit` profile (or pending `/auto override hardening` not applied)", "In 2.3.5, a Stage 2 → Hardening transition could commit the Hardening lifecycle phase while retaining the <code>audit</code> profile bindings, leaving Astra executing Hardening with stale permissions and an unapplied <code>userOverrideProfile: \"hardening\"</code>.", "Upgrade to 2.3.6 (<code>install.ps1 -FromSource</code>) and run <code>goshcoder auto status</code> then <code>goshcoder auto resume</code> and <code>goshcoder -continue</code>. Do NOT delete sessions, <code>.ralph/</code>, or state JSON: 2.3.6 atomically applies the configured <code>hardening</code> team (Opus High executor + Astra XHigh advisor + workspace-write permissions), clears any poisoned pre-implementation review marker, preserves Stage 1/2 evidence, approvals, commits, <code>$9.53+</code> spend, and Ralph iteration 10/50, and completes only the remaining mandatory hardening review before returning cleanly to <code>sustained</code>. Once reconciled, run <code>/auto override clear</code> so normal policy governs the return to sustained development.", "runtime"),
        ("ts-codex-mcp-approval", "MCP tool call requires approval, but approval policy is never (native Windows Codex CLI)", "Native Windows Codex CLI (<code>0.177.4</code>) enforces approval prompts on unannotated/unapproved MCP server tools when running with <code>sandboxPolicy: readOnly</code> and <code>approvalPolicy: never</code>.", "GoshCoder 2.3.6 sets MCP read-only annotations and selective per-tool <code>mcp_servers.goshcoder.tools.&lt;name&gt;.approval_mode = \"approve\"</code> on the trusted GoshCoder orchestration relay while keeping Codex's repository sandbox strictly <code>readOnly</code>. If a Codex version or policy still rejects MCP calls, the structured fenced JSON fallback (<code>goshcoder-audit-result-v1</code>) + host-managed mandatory advisor review remains active automatically.", "runtime"),
        ("ts-advisor-mandatory-timeout", "Advisor unavailable (timeout) during mandatory audit or hardening approval", "The configured Advisor did not respond within the active profile's <code>advisorTimeoutSeconds</code>.", "Mandatory audit and hardening gates never interpret a timeout as <code>proceed</code> and never lift a feature freeze. GoshCoder enforces bounded retries (when <code>advisorRetryOnTimeout</code> is opted in), suppresses redundant identical requests during a 60-second unavailable cooldown, and uses an explicitly authorized substitute advisor (<code>allowArbitratorAsSubstituteAdvisor: true</code>) only while preserving review independence (never self-reviewing or self-arbitrating). Check <code>goshcoder auto profiles list</code> for per-profile timeout/substitution settings.", "runtime"),
    ]
    units = []
    for uid, msg, cause, fix, st in items:
        units.append(unit(uid, f"<code>{msg}</code>" if not msg.startswith("“") and "<code>" not in msg else msg, f"<dl class=\"kv\"><dt>Cause</dt><dd>{cause}</dd><dt>Fix</dt><dd>{fix}</dd></dl>", audience="user", topic="troubleshooting", status=st, level=3))
    return chapter("troubleshooting", "Troubleshooting", '<p class="lead">Messages you may see, with their cause and fix. Messages marked “Verified at runtime” were reproduced while writing this handbook.</p>', "\n".join(units))


# ---------------- coverage ----------------

T, I, B, N = "runtime", "source", "blocked", "na"

COVERAGE = [
 # (area, item, status, notes)
 ("CLI", "goshcoder version, --version, help, &lt;cmd&gt; --help", T, "All subcommand help texts printed"),
 ("CLI", "unknown command suggestion", T, "<code>provider</code> → did you mean <code>providers</code>"),
 ("CLI", "run (prompt, -tools, -tools=false, errors, retries, exit status)", T, "Exit 1 on HTTP 400; retries 2/4/8 s then success"),
 ("CLI", "providers, models, models &lt;provider&gt;", T, "No-credential and configured states"),
 ("CLI", "auth list, logout, set (via TUI), login (started + cancelled)", T, "No real login completed"),
 ("CLI", "auth set from the shell, auth login completion", B, "Needs real accounts"),
 ("CLI", "omni status, setup, sync, models, test, dashboard, config, help", T, "Against a local test gateway"),
 ("CLI", "aperture status, help", T, "Unconfigured state only"),
 ("CLI", "aperture onboarding, settings, sync, providers, connectors, pin/unpin", B, "Needs a Tailscale Aperture gateway"),
 ("CLI", "grok-cli usage, accounts (logged out)", T, "Removed in 1.3.0"),
 ("CLI", "grok-cli accounts add/login/logout/rename/remove/use", B, "Needs Grok accounts. Removed in 1.3.0"),
 ("CLI", "ralph start, list, status, delete", T, "status rejects a name (F-32)"),
 ("CLI", "ralph resume, archive", I, ""),
 ("CLI", "sessions list (--all), show (--full), export (html/md/jsonl/stdout), import, rm, gc (dry run)", T, ""),
 ("CLI", "sessions share --yes, gc --yes", I, "Not run: would publish / delete across workspaces"),
 ("CLI", "prompts list, backup, restore, restore --dry-run", T, ""),
 ("Flags", "-m, -tools, -tools=false, -no-session, -name, -continue, -resume, -fullscreen=false", T, ""),
 ("Flags", "-C, -session, -read-only, -sessions-dir, -quiet, -system, -thinking, -planner", I, ""),
 ("Flags", "-claude-tui", T, "Accepted; no effect (F-14)"),
 ("Screens", "First launch with no credentials (pre-filled /login)", T, "Screenshot"),
 ("Screens", "Main screen, sidebar, status bar, composer", T, "Screenshots"),
 ("Screens", "Narrow layout (&lt;96 cols) and too-small screen", T, "Screenshots"),
 ("Screens", "Command palette, model picker, thinking picker, login picker", T, "Screenshots"),
 ("Screens", "API-key prompt (masked), login method choice, OAuth wait", T, "Screenshots; URL redacted. The two login screens were Anthropic's, a login removed in 1.3.0"),
 ("Screens", "Device-code login display", B, "Needs a device-code provider account. No device-code login is left since 2.0.0"),
 ("Screens", "Streaming, abort, retry countdown, error card", T, "Screenshots"),
 ("Screens", "Tool cards collapsed/expanded, failed tool card", T, "Screenshots"),
 ("Screens", "Planner review page (annotate, feedback)", T, "Driven with Playwright"),
 ("Screens", "Planner approval → executing with checklist", B, "Needs a model that writes and submits a plan"),
 ("Screens", "HTML export page", T, "Screenshot"),
 ("Screens", "-resume picker, line mode", T, "Screenshots"),
 ("Slash", "/help, /hotkeys, /status, /tools, /messages, /queue, /resources, /reload, /sessions, /tree", T, ""),
 ("Slash", "/model, /thinking, /login, /resume (picker and id)", T, ""),
 ("Slash", "/clear, /new, /name, /fork, /label, /clone, /export, /import", T, ""),
 ("Slash", "/share (confirmation text)", T, "Upload not performed"),
 ("Slash", "/share confirm", I, "Would publish a gist"),
 ("Slash", "/steer, /followup, /compact, /system (show and set)", T, ""),
 ("Slash", "/btw, /btw list, /btw settings", T, ""),
 ("Slash", "/btw resume, /btw bring", I, ""),
 ("Slash", "/prompt list, save, edit (no editor), backup/restore via CLI", T, ""),
 ("Slash", "/ralph start, status, stop", T, ""),
 ("Slash", "/planner, /planner-annotate, /planner-review (no changes), /planner-last", T, ""),
 ("Slash", "/omni, /aperture (unconfigured)", T, ""),
 ("Slash", "/grok-cli-usage, /grok-cli-accounts, /grok-cli-conv, /grok-cli-imagine:tool status", T, "Logged-out states. Removed in 1.3.0"),
 ("Slash", "/grok-cli-imagine (generation)", B, "Needs a Grok CLI login. Removed in 1.3.0"),
 ("Slash", "/use-default-tui, /use-claude-code-tui, /logout", T, "Do not exist"),
 ("Keys", "Enter, Ctrl+J, Esc, Ctrl+C, Ctrl+D, Ctrl+L, Ctrl+P, Shift+Tab, Ctrl+O, Ctrl+T, PgUp, Ctrl+End, Ctrl+U", T, ""),
 ("Keys", "Alt+Enter, word movement, Ctrl+K/W, mouse wheel, Ctrl+Shift+P", I, ""),
 ("Workflows", "Tool calls: ls, read, write, bash", T, ""),
 ("Workflows", "Tool calls: edit, grep, find", I, ""),
 ("Workflows", "web_search", B, "No live search service used"),
 ("Workflows", "Desktop control (mcp tool)", B, "No computer-use-linux / desktop"),
 ("Workflows", "Steering, queue, abort restoring queued text", T, ""),
 ("Workflows", "Automatic compaction near the limit", I, "Manual /compact verified"),
 ("Workflows", "Planner write gate during planning", T, ""),
 ("Workflows", "Prompt-template hijack (F-01), SYSTEM.md replacement (F-06), -tools=false with executing planner (F-02)", T, ""),
 ("Workflows", ".ralph symlink (F-16), toolCalling override loss (F-17), invalid GOSHCODER_MODEL (F-47)", T, ""),
 ("Workflows", "SIGTERM during a reply (exit 143, session saved)", T, ""),
 ("Workflows", "Piped stdin chat (line mode fallback)", T, ""),
 ("Workflows", "Two windows on one session (read-only fallback)", I, ""),
 ("Providers", "openai-completions protocol (via OmniRoute)", T, "Streaming text and tool calls"),
 ("Providers", "Other 8 protocols, OAuth refresh, Bedrock SigV4, Vertex ADC", I, "Covered by the 714 unit tests, not live. One of the eight, <code>openai-codex-responses</code>, and OAuth refresh were removed in 2.0.0"),
 ("Build", "cargo fmt --check, cargo build, cargo test (689+25), Clippy -D warnings", T, ""),
 ("Build", "make check, make build", T, "make check skipped vuln (cargo-audit absent at that point)"),
 ("Build", "cargo audit", T, "Fails: RUSTSEC-2026-0285 (F-04)"),
 ("Build", "make dist, release workflow, CI workflows", I, "Needs zig/cross targets and GitHub"),
 ("Build", "install.sh, install.ps1", I, "Not run (would install system-wide / no PowerShell)"),
 ("Platforms", "Linux x86_64", T, ""),
 ("Platforms", "macOS, Windows", B, "No machines available"),
]

MODULE_COVERAGE = [
 ("main.rs, state.rs, ui.rs, markdown.rs, tui_login.rs, line_editor.rs, session_picker.rs", T),
 ("runtime.rs, config.rs, agent.rs, turns.rs, compaction.rs, llm.rs, stream.rs", T),
 ("providers.rs (completions path), catalog.rs, provider_cli.rs, oauth.rs (flow start)", T),
 ("bedrock.rs, mistral.rs, google_auth.rs, omni_prompt_tools.rs", I),
 ("tools.rs, session.rs, sessionlog.rs, sessions.rs, export_html.rs, resources.rs, prompts.rs", T),
 ("webaccess.rs, computeruse.rs", I),
 ("plannotator.rs, planner_runtime.rs, ralph.rs, ralph_runtime.rs, ralph_cli.rs, btw.rs, btw_runtime.rs", T),
 ("omniroute.rs, omni_cli.rs", T),
 ("aperture.rs, aperture_cli.rs, aperture_mcp.rs, aperture_tools.rs, tests/aperture_core.rs", I),
 ("grok_cli.rs, grok_accounts.rs, grok_imagine.rs (deleted in 1.3.0)", I),
 ("data/catalog.json, catalog_extra.json, catalog_overrides.json", I),
 ("Makefile, install.sh, install.ps1, scripts/*.sh, .github/workflows/*.yml, .cargo/audit.toml, rust-toolchain.toml", I),
]


def coverage():
    total = len(COVERAGE)
    c = {}
    for _, _, s, _ in COVERAGE:
        c[s] = c.get(s, 0) + 1
    rows = []
    for i, (area, item, st, note) in enumerate(COVERAGE, 1):
        rows.append(f'<tr class="unit" id="cov-{i}" data-audience="developer maintainer" data-topic="coverage" data-platform="all" data-status="{st}"><td>{area}</td><td>{item}</td><td>{badge(st)}</td><td>{note}</td></tr>')
    mods = "".join(f"<tr><td>{', '.join('<code>'+esc(x.strip())+'</code>' for x in a.split(','))}</td><td>{badge(s)}</td></tr>" for a, s in MODULE_COVERAGE)
    body = f"""<p class="lead">What the 2026-10-08 audit of 0.6.0 exercised for this handbook. {c.get(T,0)} of {total} items were verified at runtime, {c.get(I,0)} by source inspection only, and {c.get(B,0)} were blocked. The build rows describe that revision; for 0.7.0 see <a href="#dev-setup">Working on GoshCoder</a>, and each finding's resolution in <a href="#findings">Audit findings</a>.</p>
<section class="unit" id="coverage-method" data-audience="developer maintainer user" data-topic="coverage" data-platform="all" data-status="docs">
<h3><a class="anchor" href="#coverage-method">#</a>Method {badge('docs')}</h3>
<p>All 49 modules in <code>src/</code>, the integration test, the model data, the Makefile, both installers, the scripts and both workflows were read by six parallel source reviews (agent and tools; providers and catalog; authentication; sessions and resources; extensions and gateways; interface and packaging), whose top findings were then checked against the code. The release binary and a debug build were run on Linux in an isolated agent directory, driven through tmux against a scripted local gateway that logged every request. Screenshots are captures of the real terminal rendered to PNG, and of the real pages in Chromium. Generated files (<code>target/</code>), third-party crates, and the gitignored <code>reference/pi</code> clone are excluded.</p>
<p><strong>Not covered:</strong> live providers and logins, Grok CLI beyond logged-out states, Aperture, web search against real services, desktop control, gist upload, macOS and Windows. Grok CLI, the Anthropic subscription login and the Meta login have since been removed (1.3.0), and so have the <code>openai-codex</code> and <code>github-copilot</code> providers and the sign-ins of <code>xai</code> and <code>kimi-coding</code> (2.0.0); their rows stay here as the record of what that audit did.</p>
</section>
<div class="tablewrap"><table><thead><tr><th scope="col">Area</th><th scope="col">Item</th><th scope="col">Status</th><th scope="col">Notes</th></tr></thead><tbody>{''.join(rows)}</tbody></table></div>
<section class="unit" id="coverage-modules" data-audience="developer maintainer" data-topic="coverage architecture" data-platform="all" data-status="source">
<h3><a class="anchor" href="#coverage-modules">#</a>Modules {badge('source')}</h3>
<p>Every module was read. “Verified at runtime” means code in that module ran during the session above.</p>
<div class="tablewrap"><table><thead><tr><th scope="col">Modules</th><th scope="col">Deepest verification</th></tr></thead><tbody>{mods}</tbody></table></div>
</section>"""
    return chapter("coverage", "Coverage", "", body)
