from hb_lib import *


def kb(*keys):
    return "+".join(f"<kbd>{esc(k)}</kbd>" for k in keys)


def manual():
    u = []

    # ---------------- interface ----------------
    u.append(unit("interface-tour", "A tour of the interface", f"""
<p>Fullscreen chat is the default when GoshCoder runs in a terminal. It draws on the terminal's alternate screen, so your scrollback is untouched when you leave.</p>
{fig("interface-tour-annotated", "The main screen at 140×42 columns. Numbers refer to the list below; the unannotated original is in the quick-start tutorial.", "Annotated GoshCoder main screen: 1 header, 2 transcript with tool cards, 3 composer, 4 status bar, 5 sidebar.")}
<ol class="callouts">
<li><strong>Header</strong>: the session name, or the first message, or “interactive session”.</li>
<li><strong>Transcript</strong>: your messages on a grey bar, replies rendered as Markdown, tool calls as cards (<code>●</code> running, <code>✓</code> done, <code>×</code> failed), notices (<code>i Notice</code>), errors (<code>× Error</code>) and echoed commands (<code>◇ Command</code>). It is anchored to the bottom and capped at 124 columns wide.</li>
<li><strong>Composer</strong>: where you type. It grows to eight lines. Type <kbd>/</kbd> for the command palette.</li>
<li><strong>Status bar</strong>: <code>● Ready</code>, or a spinner with the current activity and elapsed time, and the keys that apply right now.</li>
<li><strong>Sidebar</strong> (96 columns and wider): session title, model, thinking level and mode, whether the session is being recorded, a context-usage bar with tokens and cost, an Activity block (turns, tools, changed files, last tool), the Planner checklist when there is one, and the workspace path.</li>
</ol>
{fig("narrow-90-cols", "Below 96 columns the sidebar is hidden and the context percentage moves into the status bar.", "Narrow GoshCoder screen without a sidebar; the status bar reads Ready · 1% context.", wide=False)}
{fig("too-small", "Below 20×8 cells only this message is drawn.", "Text reading GoshCoder, Terminal is too small.", wide=False)}
{fig("startup-empty", "A new session once a model is selected: an empty transcript, the composer placeholder and the sidebar.", "Empty GoshCoder session with the composer placeholder Tell GoshCoder what to build… and a sidebar showing omni/mock-coder and 0 / 128,000 tokens.")}
""", topic="interface", status="runtime"))

    u.append(unit("composer", "Typing, sending and steering", f"""
<ul>
<li><kbd>Enter</kbd> sends. {kb('Ctrl','J')} inserts a newline ({kb('Shift','Enter')} and {kb('Ctrl','Enter')} too, on terminals with the kitty keyboard protocol). Pasted text is never sent line by line; pastes over 20 lines are shown as <code>[pasted N lines]</code>.</li>
<li>While a reply is streaming, <kbd>Enter</kbd> <strong>steers</strong> it: the message is delivered to the model at the next opportunity. {kb('Alt','Enter')} instead <strong>queues a follow-up</strong> for after the reply. Queued messages appear above the composer as <code>↳ queued …</code>; <code>/queue</code> lists them.</li>
<li><kbd>Esc</kbd> while streaming aborts the reply. Queued messages are put back into the editor so nothing runs after an interrupted turn; the partial reply is kept and marked “Interrupted”.</li>
<li><kbd>Esc</kbd> on a draft clears it; <kbd>↑</kbd> brings it back. <kbd>↑</kbd>/<kbd>↓</kbd> also move between lines and through history.</li>
<li>Editing works by grapheme, so emoji and accented letters are never split.</li>
</ul>
{fig("multiline-composer", "A two-line message typed with Ctrl+J.", "Composer containing two lines: Write a haiku about / todo lists and deadlines.")}
{fig("streaming-reply", "A reply streaming: the status bar shows the spinner, “Responding” and the elapsed time, and that typing will steer.", "Transcript with a partially streamed reply ending in a block cursor; status bar reads Responding · 6s, esc abort · type to steer.")}
{fig("aborted", "Esc during a reply: the queued steer (“Also mention tests”) is restored to the composer and the partial reply is marked as interrupted.", "Transcript with a partial reply followed by Interrupted · stopped before the reply finished; the composer contains Also mention tests.")}
""", topic="interface", status="runtime"))

    keys = [
        ("Enter", "Send; accept the palette item; steer while a reply streams"),
        ("Alt+Enter", "Queue a follow-up for after the current reply"),
        ("Ctrl+J · Shift+Enter · Ctrl+Enter", "New line (Shift/Ctrl+Enter need the kitty keyboard protocol)"),
        ("↑ / ↓", "Move in the palette, between editor lines, or through history"),
        ("← / → · Ctrl+B / Ctrl+F", "Move one character"),
        ("Alt+← / Alt+→ · Ctrl+← / Ctrl+→", "Move one word"),
        ("Home / End · Ctrl+A / Ctrl+E", "Start or end of the current line"),
        ("Ctrl+U / Ctrl+K / Ctrl+W", "Delete to line start / to line end / the previous word (line-scoped)"),
        ("Tab", "Complete the palette selection"),
        ("Shift+Tab", "Cycle thinking levels supported by the model"),
        ("Ctrl+L", "Open the model picker"),
        ("Ctrl+P · Ctrl+Shift+P", "Next model / previous model (previous needs the kitty protocol)"),
        ("Ctrl+O", "Expand or collapse tool output"),
        ("Ctrl+T", "Collapse or show thinking"),
        ("F2 · Alt+E", "Toggle Engineering Team sidebar between Compact and Expanded modes"),
        ("F3 · Alt+S", "Focus or unfocus the sidebar (↑/↓/PgUp/PgDn scroll; Space/Enter collapse section)"),
        ("F4 · Alt+T", "Open or close the full Engineering Team overlay on narrow (<96-column) terminals"),
        ("PgUp / PgDn · mouse wheel", "Scroll the transcript (or sidebar when focused / hovering over it)"),
        ("Ctrl+Home / Ctrl+End · End (empty editor)", "Jump to the top / bottom"),
        ("Esc", "Close the overlay/palette or unfocus sidebar; else abort a reply or Auto Mode wait; else clear the draft"),
        ("Ctrl+C", "Clear the draft; abort a reply; quit (asks twice when the session is not being saved)"),
        ("Ctrl+D", "Quit when the editor is empty (asks twice, like Ctrl+C, when the session is not saved); abort while streaming"),
    ]
    u.append(unit("keyboard", "Keyboard shortcuts", f"""
<p>This is the full map from the key handler ({src('src/state.rs',366)}). <code>/hotkeys</code> prints a shorter version inside chat.</p>
{table(["Keys", "Action"], [[esc(k), esc(v)] for k, v in keys])}
<p>Line mode (see <a href="#line-mode">Line mode</a>) has a smaller set: <kbd>Enter</kbd> sends, <kbd>Ctrl</kbd>+<kbd>C</kbd> clears or (twice) exits, <kbd>Ctrl</kbd>+<kbd>D</kbd> exits on an empty line, <kbd>Ctrl</kbd>+<kbd>A</kbd>/<kbd>E</kbd>/<kbd>U</kbd>/<kbd>K</kbd>/<kbd>W</kbd> edit, <kbd>↑</kbd>/<kbd>↓</kbd> browse history.</p>
{fig("hotkeys", "<code>/hotkeys</code> inside chat.", "Notice listing keyboard shortcuts as printed by /hotkeys.")}
<p>Mouse: only the wheel is used. Because the interface captures the mouse, select text with your terminal's bypass modifier (usually <kbd>Shift</kbd>) held down.</p>
""", topic="interface keyboard", status="runtime"))

    u.append(unit("palette", "The command palette and pickers", f"""
<p>Type <kbd>/</kbd> to open the palette. Arrows select, <kbd>Tab</kbd> completes, <kbd>Enter</kbd> runs. Typing filters the list; a long list shows its position (<code>1/45</code>) in the title. Your saved prompt templates and skills appear after the built-in commands.</p>
{fig("command-palette", "The command palette.", "Command palette listing /help, /model, /login, /omni, /aperture, /btw, /thinking, /tools and /status.")}
<p>Four commands open a searchable picker when run without an argument: <code>/model</code> (or {kb('Ctrl','L')}), <code>/thinking</code>, <code>/login</code> and <code>/resume</code>. Every word you type must appear in an entry.</p>
{fig("model-picker", "<code>/model</code> lists the models of every authenticated provider; the current one is marked.", "Select Model picker listing omni/auto variants and omni/mock-coder marked current.")}
{fig("thinking-picker", "<code>/thinking</code> lists only the levels the current model supports (here a model without reasoning, so only “off”).", "Thinking Level picker with the single entry off, No extended reasoning, current.")}
""", topic="interface", status="runtime"))

    cmds = [
        ("/help, /?", "List commands", ""),
        ("/hotkeys", "Show keyboard shortcuts", ""),
        ("/model [provider/id]", "Open the model picker, or switch directly; the choice is remembered", "#models"),
        ("/thinking [level]", "Pick a reasoning level supported by the model", "#models"),
        ("/login [provider] [key]", "Provider picker, or add one provider's API key; <code>key</code> forces the key route where there is also a sign-in (OpenRouter)", "#login"),
        ("/tools", "List the tools the model can use right now", "#tools"),
        ("/status, /session", "Session id, model, thinking, live role activities, separated cost scopes, Planner, Ralph, Auto Mode, context, storage", ""),
        ("/sidebar [compact|expanded|toggle|focus|overlay|collapse &lt;section&gt;]", "Control the persistent Engineering Team sidebar mode, focus, narrow overlay, and section folding", "#auto-mode"),
        ("/messages", "One line per message in the current context", ""),
        ("/queue", "Show queued steering and follow-up messages", "#composer"),
        ("/steer &lt;text&gt;, /followup &lt;text&gt;", "Steer the running reply / queue the next turn (when idle, both just send)", "#composer"),
        ("/clear, /new", "Start a fresh conversation in the same session file (recoverable)", "#sessions"),
        ("/compact [focus]", "Summarise older turns and keep recent ones", "#compaction"),
        ("/name [text]", "Show or set the session name", "#sessions"),
        ("/sessions", "List saved sessions for this workspace", "#sessions"),
        ("/resume [id]", "Picker, or switch to a saved session", "#sessions"),
        ("/tree, /fork N, /label N name", "List rewind points, rewind, name a point", "#branching"),
        ("/clone", "Copy this session into a new one and switch to it", "#branching"),
        ("/export [path]", "Save as HTML, or Markdown/JSONL by extension", "#export"),
        ("/import &lt;path&gt;", "Copy a session file into this workspace and switch to it", "#export"),
        ("/share [confirm]", "Upload as a secret GitHub gist (asks first)", "#export"),
        ("/prompt, /prompts", "List, save, edit, remove, back up or restore prompt templates", "#prompts"),
        ("/reload, /resources", "Reload / show context files, templates and skills", "#resources"),
        ("/system [text]", "Show or replace the system prompt for this session", "#resources"),
        ("/btw …", "Side questions that do not enter the transcript", "#btw"),
        ("/ralph …", "Long-running loops", "#ralph"),
        ("/planner, /planner-review, /planner-annotate, /planner-last", "Planning mode and browser review", "#planner"),
        ("/advisor [on|off|model|policy|consult|status|history|test|retry|override|cancel|reset|set …]", "A second model that reviews the work", "#advisor"),
        ("/omni …", "OmniRoute gateway", "#omniroute"),
        ("/aperture …, /aperture:onboarding, /aperture:settings", "Tailscale Aperture gateway", "#aperture"),
        ("/permissions [ask|full] [always]", "What the coding agents GoshCoder runs may do without asking", "#agents"),
        ("/skill:&lt;name&gt; [text], /&lt;template&gt; [args]", "Run a skill or prompt template", "#resources"),
        ("/exit, /quit", "Leave chat", ""),
    ]
    rows = [[f"<code>{c}</code>", d + (f' <a href="{l}">More</a>' if l else "")] for c, d, l in cmds]
    u.append(unit("slash-commands", "Slash command reference", f"""
<p>Every command the dispatcher accepts ({src('src/main.rs',2945)}). An unknown command answers <code>unknown command /x; /help lists the available commands</code>.</p>
{table(["Command", "What it does"], rows, "wrapcode")}
{fig("status", "<code>/status</code> output.", "Notice listing Session, Model, Thinking, Planner, Ralph, Context, Activity and Storage.")}
<div class="callout warn"><p>A prompt template with the same name as a built-in command currently takes precedence over it. Built-in commands always win over templates, and a repository's own prompts load only once you <code>/trust</code> it.</p></div>
""", topic="interface reference", status="runtime"))

    # ---------------- models & login ----------------
    u.append(unit("models", "Choosing a model and reasoning level", f"""
<p>Models are named <code>provider/model</code>, for example <code>anthropic/claude-sonnet-5</code>. A bare id works when only one configured provider has it.</p>
<ul>
<li><strong>At startup</strong> the model is chosen from, in order: <code>-m</code>; the <code>GOSHCODER_MODEL</code> environment variable (an unknown value is skipped with a notice); the model you last picked (stored in <code>~/.goshcoder/agent/default-model</code>); the first configured provider in a built-in preference list (Anthropic, Kimi, OpenAI, Azure, DeepSeek, xAI, Meta, Google, Vertex, Z.AI, Moonshot, MiniMax, Mistral, Xiaomi, OpenCode, Bedrock, Cloudflare); OmniRoute's <code>auto</code>; any model of the first configured provider. A remembered model or <code>GOSHCODER_MODEL</code> on a provider that was removed, or behind a sign-in GoshCoder no longer performs (see <a href="#removed-logins">Sign-ins removed in 1.3.0 and 2.0.0</a>), is passed over with a notice that says why, which model the session starts on instead and how that one is paid for; <code>goshcoder run</code> without <code>-m</code> is refused instead.</li>
<li><strong>In chat</strong> use <code>/model</code>, {kb('Ctrl','L')}, or {kb('Ctrl','P')} to cycle. A choice made this way (or by a first login) is remembered; <code>-m</code> is not.</li>
<li><strong>Reasoning</strong>: levels are <code>off</code>, <code>minimal</code>, <code>low</code>, <code>medium</code> (default), <code>high</code>, <code>xhigh</code>, <code>max</code>. Each model supports a subset, and the requested level is clamped to it; <code>/thinking</code> and {kb('Shift','Tab')} offer only supported levels. <code>-thinking &lt;level&gt;</code> sets it at startup.</li>
</ul>
<p>List models from the command line:</p>
{code('''goshcoder models              # models of configured providers
goshcoder models anthropic    # every model of one provider''')}
""", topic="providers", status="runtime"))

    u.append(unit("login", "Logging in and adding API keys", f"""
<p>As of 2.0.0 GoshCoder reaches a model in two ways: with an <strong>API key</strong> (or a gateway, or cloud credentials), or through a <a href="#agents">coding agent</a> you have installed and signed in to. It does not sign in to a subscription itself, so this section is about keys. Credentials are kept in <code>~/.goshcoder/agent/auth.json</code> (mode 0600 on Unix), in pi's format. Adding one never removes another.</p>
<h4>Inside chat</h4>
<p><code>/login</code> opens the picker, one row per way in. Almost every row is an API key; choosing it asks for the key, masked, inside the interface, and <kbd>Esc</kbd> or {kb('Ctrl','C')} cancels. OpenRouter has two rows, its sign-in and its key; <code>/login openrouter key</code> goes straight to the key prompt. A coding agent's row says whose plan it is, and choosing it says how to sign in with the agent itself.</p>
<h4>From the shell</h4>
{code('''goshcoder providers                 # what is configured, and how to set up the rest
goshcoder auth set openai           # store an API key (prompted, not echoed)
goshcoder auth login openrouter     # the one sign-in: stores an OpenRouter API key
goshcoder auth list                 # stored credentials (names only)
goshcoder auth logout openai        # remove a stored credential''')}
<p><code>auth logout</code> removes only the stored entry; a key in an environment variable keeps the provider configured.</p>
<h4>The one sign-in: OpenRouter</h4>
{table(["Provider", "What it is", "Method"], [
 ["<code>openrouter</code>", "OpenRouter's own flow for third-party applications. It registers no client, sends no client id, and mints an ordinary OpenRouter API key (metered API usage), which is what gets stored", "Browser (random local port and path)"],
])}
<p>The sign-in address is shown and also copied to the clipboard through the terminal (OSC 52), and you can paste the final redirect URL instead of waiting for the browser, so a browser on another machine works too. <code>goshcoder auth login</code> with any other provider answers that there is no sign-in and points at <code>auth set</code>. There are no device-code logins, and nothing renews a stored login: OpenRouter's key does not expire, and a login another tool stored (pi's, for <code>radius</code>) is used until it expires and then reported, never replaced by a key in the environment.</p>
<h4>Subscriptions</h4>
<p>A plan is used by running the vendor's agent itself: a ChatGPT plan through <code>codex-cli</code>, GitHub Copilot through <code>copilot-cli</code>, Claude through <code>claude-code</code>, Grok (SuperGrok, X Premium+) through <code>grok-build</code>, Kimi Code through <code>kimi-cli</code>, Muse Code through <code>muse-code</code>. See <a href="#agents">Coding agents GoshCoder runs for you</a>. The logins that earlier versions had for these plans were removed in 1.3.0 and 2.0.0: see <a href="#removed-logins">Sign-ins removed in 1.3.0 and 2.0.0</a>.</p>
""", topic="providers install", status="runtime"))

    u.append(unit("removed-logins", "Sign-ins removed in 1.3.0 and 2.0.0", f"""
<p>Earlier versions also signed in to subscriptions themselves, as the vendor's own client. 1.3.0 removed the logins for <code>anthropic</code> (Claude Pro / Max), <code>grok-cli</code> (X Premium / SuperGrok through the Grok CLI's endpoint) and <code>meta</code> (a Meta account, which minted a Model API key). 2.0.0 removed the rest: the <code>openai-codex</code> provider (ChatGPT Plus / Pro) and the <code>github-copilot</code> provider, whole, and the sign-ins of <code>xai</code> (a Grok subscription) and <code>kimi-coding</code> (a Kimi Code plan). Each plan is now used by running the vendor's agent. <code>anthropic</code>, <code>meta</code>, <code>xai</code> and <code>kimi-coding</code> remain as API-key providers.</p>
{table(["You used", "Use the plan now", "The API instead, if you choose it"], [
 ["<code>openai-codex/…</code> (a ChatGPT plan)", "Install Codex, run <code>codex</code> once and sign in there, then <code>-m codex-cli/default</code>", "<code>openai</code> is the API-key provider for OpenAI's models"],
 ["<code>github-copilot/…</code> (a Copilot plan)", "Install GitHub Copilot CLI, run <code>copilot login</code>, then <code>-m copilot-cli/default</code>", "None"],
 ["<code>xai</code>, signed in (a Grok subscription)", "Install Grok Build, run <code>grok login</code>, then <code>-m grok-build/default</code>", "<code>goshcoder auth logout xai</code>, then <code>XAI_API_KEY</code> or <code>goshcoder auth set xai</code> (billed per use)"],
 ["<code>kimi-coding</code>, signed in (a Kimi Code plan)", "Install Kimi Code CLI, run <code>kimi login</code>, then <code>-m kimi-cli/default</code>", "<code>goshcoder auth logout kimi-coding</code>, then <code>KIMI_API_KEY</code> or <code>goshcoder auth set kimi-coding</code>"],
 ["<code>anthropic</code>, signed in (Claude Pro / Max)", "Install Claude Code, run <code>claude</code> once and sign in there, then <code>-m claude-code/default</code>", "<code>goshcoder auth logout anthropic</code>, then <code>ANTHROPIC_API_KEY</code> or <code>goshcoder auth set anthropic</code> (billed per use)"],
 ["<code>meta</code>, signed in", "Install Muse Code, run <code>muse</code> once and sign in there, then <code>-m muse-code/default</code>", "<code>goshcoder auth logout meta</code>, then <code>META_API_KEY</code> or <code>goshcoder auth set meta</code> (billed per use)"],
 ["<code>grok-cli/…</code>", "Grok Build, as for <code>xai</code>", "<code>xai</code> is the API-key provider"],
 ["<code>meta-muse/…</code> (removed in 1.2.0)", "Muse Code, as for <code>meta</code>", "<code>meta</code> is the API-key provider"],
], "wrapcode")}
<h4>A login left for a provider that stays</h4>
<p><code>anthropic</code> and <code>meta</code> (since 1.3.0), <code>xai</code> and <code>kimi-coding</code> (since 2.0.0).</p>
<ul>
<li><strong>What a leftover credential does: nothing.</strong> A Claude, Meta, Grok or Kimi Code login still in <code>auth.json</code>, a Claude subscription token in <code>ANTHROPIC_OAUTH_TOKEN</code>, or an <code>sk-ant-oat</code> value given where a key goes is not sent anywhere. It also does not give way to an API key behind it: the provider reads as not configured, so that you are never moved from a plan to per-use billing without asking. <code>goshcoder providers</code>, the <code>/login</code> picker, model selection, the advisor's checks and a notice at startup say where the credential is held and what to do. For <code>xai</code> and <code>kimi-coding</code> the message is:
{code('''The Grok subscription login stored in auth.json is not used: as of 2.0.0 GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`. To use the xAI API instead, which is billed per use, run `goshcoder auth logout xai`, then set XAI_API_KEY or run `goshcoder auth set xai`.

The Kimi Code login stored in auth.json is not used: as of 2.0.0 GoshCoder no longer signs in to a Kimi Code plan. To use the plan, install Kimi Code CLI and run GoshCoder with `-m kimi-cli/default`. To use a Kimi Code API key instead, run `goshcoder auth logout kimi-coding`, then set KIMI_API_KEY or run `goshcoder auth set kimi-coding`.''', "text")}</li>
<li><strong>Moving to the API on purpose:</strong> <code>goshcoder auth logout &lt;provider&gt;</code>, then set the provider's key variable or run <code>goshcoder auth set &lt;provider&gt;</code>. For a Claude token in a variable, unset it. <code>auth set</code> over such a login is refused until <code>auth logout</code> has removed it, and after the logout GoshCoder says when a key in the environment is what the provider uses from then on. Nothing is deleted for you: pi may still be using the entry.</li>
</ul>
<h4>A provider that is gone</h4>
<p><code>meta-muse</code> (1.2.0), <code>grok-cli</code> (1.3.0), <code>openai-codex</code> and <code>github-copilot</code> (2.0.0) are unknown providers now. Wherever an old model reference, setting or <code>auth.json</code> entry names one, one sentence says where the plan went:</p>
{code('''The openai-codex provider was removed in 2.0.0: GoshCoder no longer signs in to a ChatGPT plan. To use the plan, install Codex and run GoshCoder with `-m codex-cli/default`.
The github-copilot provider was removed in 2.0.0: GoshCoder no longer signs in to a GitHub Copilot plan. To use the plan, install GitHub Copilot CLI and run GoshCoder with `-m copilot-cli/default`.
The grok-cli provider was removed in 1.3.0: GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`.
The meta-muse provider was removed in 1.2.0: GoshCoder no longer signs in to a Muse Code subscription. To use the plan, install Muse Code and run GoshCoder with `-m muse-code/default`.''', "text")}
<ul>
<li><strong>A model on one</strong> is an unknown model that says so (<code>unknown model "openai-codex/gpt-6.2-sol".</code> and the sentence), and <code>auth set</code>, <code>auth login</code>, <code>models</code> and <code>/login</code> answer <code>unknown provider "openai-codex".</code> with it.</li>
<li><strong>A stored credential for one</strong> is neither read nor deleted. <code>goshcoder auth list</code> marks it as not used, and <code>goshcoder auth logout &lt;id&gt;</code> removes it. A <code>grok-cli</code> entry and <code>GROK_CLI_OAUTH_TOKEN</code> do not sign <code>xai</code> in.</li>
<li><strong>A session saved on one</strong> still opens, on another model, with a notice that says so.</li>
</ul>
<h4>A default model or an advisor that named any of these</h4>
<ul>
<li><strong>An interactive session never moves from a plan to a key without saying which key and how it is paid for.</strong> The startup notice begins <code>Login: &lt;model&gt;, the default model, is not what this session starts on.</code>, gives the reason, and ends with what happens instead, for example <code>This session starts on openai/gpt-6.2-sol instead, which uses: API key from OPENAI_API_KEY (metered API usage). `/model` chooses another.</code> or, with nothing else configured, <code>This session starts with no model selected.</code></li>
<li><strong><code>goshcoder run</code> without <code>-m</code> is refused outright</strong>, since nobody is there to read a notice: <code>&lt;model&gt;, the default model, cannot be used.</code>, the reason, and <code>To run on another model, pass -m provider/model.</code></li>
<li><strong>An advisor</strong> set up on one fails its check with the same explanation until you choose another in <code>/advisor</code>; nothing is sent.</li>
</ul>
""", topic="providers security", status="source"))

    prov = [
        ("anthropic", "ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN", "Key. A subscription token in <code>ANTHROPIC_OAUTH_TOKEN</code> is not used and leaves the provider unconfigured: see <a href=\"#removed-logins\">Sign-ins removed in 1.3.0 and 2.0.0</a>"),
        ("openai", "OPENAI_API_KEY", "Key"),
        ("azure-openai-responses", "AZURE_OPENAI_API_KEY + AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME", "Key"),
        ("google", "GEMINI_API_KEY", "Key"),
        ("google-vertex", "GOOGLE_CLOUD_API_KEY, or project + location + ADC / GOOGLE_OAUTH_ACCESS_TOKEN", "Key or ambient"),
        ("amazon-bedrock", "AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY, a profile with static keys, or AWS_BEARER_TOKEN_BEDROCK", "Ambient (F-19)"),
        ("mistral", "MISTRAL_API_KEY", "Key"), ("deepseek", "DEEPSEEK_API_KEY", "Key"),
        ("xai", "XAI_API_KEY", "Key (its sign-in was removed in 2.0.0)"),
        ("meta", "META_API_KEY", "Key"),
        ("kimi-coding", "KIMI_API_KEY", "Key (its sign-in was removed in 2.0.0)"), ("moonshotai, moonshotai-cn", "MOONSHOT_API_KEY", "Key"),
        ("zai, zai-coding-cn", "ZAI_API_KEY, ZAI_CODING_CN_API_KEY", "Key"),
        ("minimax, minimax-cn", "MINIMAX_API_KEY, MINIMAX_CN_API_KEY", "Key"),
        ("openrouter", "OPENROUTER_API_KEY", "Key, or its own sign-in, which stores a key"), ("vercel-ai-gateway", "AI_GATEWAY_API_KEY", "Key"),
        ("groq, cerebras, together, fireworks, baseten, nvidia, huggingface", "GROQ_API_KEY, CEREBRAS_API_KEY, TOGETHER_API_KEY, FIREWORKS_API_KEY, BASETEN_API_KEY, NVIDIA_API_KEY, HF_TOKEN", "Key"),
        ("opencode, opencode-go", "OPENCODE_API_KEY", "Key"),
        ("qwen-token-plan(-cn, -individual)", "QWEN_TOKEN_PLAN_API_KEY, QWEN_TOKEN_PLAN_CN_API_KEY", "Key"),
        ("xiaomi, xiaomi-token-plan-ams/-cn/-sgp", "XIAOMI_API_KEY, XIAOMI_TOKEN_PLAN_*_API_KEY", "Key"),
        ("ant-ling", "ANT_LING_API_KEY", "Key"),
        ("cloudflare-ai-gateway, cloudflare-workers-ai", "CLOUDFLARE_API_KEY + CLOUDFLARE_ACCOUNT_ID (+ CLOUDFLARE_GATEWAY_ID)", "Key: currently broken (F-03)"),
        ("radius", "RADIUS_API_KEY", "Key; no bundled models"),
        ("omni", "OMNIROUTE_API_KEY (optional)", "Gateway, see OmniRoute"),
        ("aperture", "-", "Gateway, see Aperture"),
        ("muse-code, antigravity, codex-cli, claude-code, copilot-cli, kiro-cli, kimi-cli, mistral-vibe, opencode-cli, grok-build, devin-cli", "-", "A coding agent on your computer, which keeps its own sign-in: see <a href=\"#agents\">Coding agents</a>"),
    ]
    u.append(unit("providers", "Providers and API-key environment variables", f"""
<p>As of 2.0.0 GoshCoder knows 53 providers and 1,657 bundled models: 42 reached with an API key, through a gateway or with cloud credentials, and eleven that are not APIs at all but <a href="#agents">coding agents GoshCoder runs</a> on your computer. Requests to a provider's API use one of eight wire protocols: <code>openai-completions</code>, <code>openai-responses</code>, <code>azure-openai-responses</code>, <code>anthropic-messages</code>, <code>google-generative-ai</code>, <code>google-vertex</code>, <code>mistral-conversations</code> and <code>bedrock-converse-stream</code>. (The ninth, <code>openai-codex-responses</code>, went in 2.0.0 with the <code>openai-codex</code> provider; <code>github-copilot</code> went in the same release.) OmniRoute models that cannot call tools natively use a prompt-emulated adapter. Requests go straight to each provider over HTTPS; there are no vendor SDKs.</p>
<p>A key stored with <code>auth set</code> wins over an environment variable. A login stored in <code>auth.json</code> that GoshCoder uses (OpenRouter's, or one another tool stored for <code>radius</code>) is used as it is: nothing renews it, and once it has expired you are told so, and environment keys are not used as a fallback. The same goes for a login GoshCoder no longer performs (<a href="#removed-logins">removed in 1.3.0 or 2.0.0</a>): it is not used, and no environment key takes its place.</p>
{table(["Provider id", "Environment variables", "How to authenticate"], [[f"<code>{a}</code>", f"<code>{esc(b)}</code>" if b != "-" else "-", c] for a, b, c in prov], "wrapcode")}
<p>Stored keys and keys in <code>auth.json</code> may reference the environment (<code>$NAME</code>) or a command (<code>!command</code>), as in pi (<a href="#F-58">F-58</a>).</p>
""", topic="providers reference", status="runtime"))

    # ---------------- tools ----------------
    tools = [
        ("read", "path, offset, limit", "Streams the file, so any line is reachable; up to 2,000 lines or 50 KB per call, with a notice naming the next <code>offset</code>; UTF-8 text only"),
        ("write", "path, content", "Atomic; creates parent directories; keeps existing permissions"),
        ("edit", "path, edits[{oldText, newText}] (or old_text/new_text)", "Each oldText must occur exactly once (whitespace-tolerant matching as in pi); untouched lines keep their own line endings; files up to 10 MiB"),
        ("ls", "path, limit", "Default 500 entries; output up to 30 KiB"),
        ("grep", "pattern, path, glob, ignoreCase, literal, context, limit", "Built-in regex engine; uses git's file list when available; globs and printed paths are relative to <code>path</code>; files over 4 MiB are skipped and counted"),
        ("find", "pattern, path, limit", "Glob with ** and {a,b}; default 1,000 results"),
        ("bash", "command, timeout", "Runs bash in the workspace (<code>/bin/bash</code>, else <code>bash</code> on PATH, else <code>sh</code>; Git Bash on Windows); optional <code>timeout</code> in seconds, 120 s without one; keeps the last 2,000 lines or 50 KB and saves the whole output to a 0600 temp file; no stdin"),
        ("web_search", "query or queries, numResults, recencyFilter, domainFilter, provider", "See Web search"),
        ("mcp", "server, search, tool, args", "Linux desktop control, only when computer-use-linux is installed"),
        ("ralph_start, ralph_done", "loop fields", "Ralph loops (chat only, on by default)"),
        ("planner_submit_plan", "filePath", "Only while planning"),
        ("planner_mark_done", "step", "Only while executing an approved plan"),
        ("consult_advisor", "category, reason, objective, proposed_approach, context, constraints, files, errors, attempts, questions", "Only with the advisor on and a policy other than disabled; see <a href=\"#advisor\">Advisor</a>"),
        ("respond_to_advisor", "decision, explanation", "Records what the primary model does with a <code>revise</code>: adopt, adopt_partly or reject, with its reasons"),
        ("aperture_connector_*", "varies", "Only with Aperture connectors enabled; <code>aperture_connector_output</code> pages a large result"),
    ]
    u.append(unit("tools", "Tools the model can use", f"""
<p>Tools are on by default in chat and <strong>off</strong> in <code>goshcoder run</code> unless you pass <code>-tools</code>. <code>-tools=false</code> turns off the file, shell and web tools in chat, in every Planner phase, and turns Ralph off unless <code>-ralph</code> is also given. <code>/tools</code> lists what is active.</p>
{fig("tool-cards-expanded", "Ctrl+O expands every tool card to its full output (up to 2,000 lines).", "Expanded ls tool card listing .git/, README.md, notes.txt and src/, with the hint ctrl+o to collapse.")}
{table(["Tool", "Parameters", "Limits and notes"], [[f"<code>{a}</code>", esc(b), c] for a, b, c in tools], "wrapcode")}
<p>File tools are confined to the workspace (the directory you started in, or <code>-C &lt;dir&gt;</code>): paths outside it and symbolic links pointing out are refused, and writes to the same file are serialised. The checks are made before each operation, so they are not proof against another process swapping directories at the same moment, and hard links are not detected (<a href="#F-28">F-28</a>). <code>bash</code> runs with your privileges and your whole environment, including API keys, as pi's does (<a href="#F-61">F-61</a>).</p>
""", topic="tools security", status="runtime"))

    u.append(unit("compaction", "Long conversations and compaction", f"""
<p>When a conversation approaches the model's context window (within <code>clamp(window/5, 2048, 16384)</code> tokens of it), GoshCoder summarises the older part before the next prompt and keeps roughly the last 20,000 tokens. <code>/compact [focus]</code> does the same on demand; the optional text tells the summariser what to keep.</p>
{fig("compaction", "<code>/compact</code> replaced older turns with a summary and kept the two most recent messages.", "Notice: Context compacted: 441 tokens → summary + 2 recent messages.")}
<p>Compaction also runs between the turns of a long run. <kbd>Esc</kbd> cancels it, messages you queue meanwhile are kept, and summary requests are retried like any turn. If summarising still fails before a prompt, you get a notice and the prompt is sent anyway; a summary cut off at the token limit is refused rather than replacing your history.</p>
""", topic="agent", status="runtime"))

    u.append(unit("errors-retries", "Errors and automatic retries", f"""
<p>Transient provider failures (HTTP 429 and 5xx, rate limits, overloads, timeouts, dropped streams) are retried up to three times after 2, 4 and 8 seconds. The status bar counts down; <kbd>Esc</kbd> cancels the wait. Other errors appear as <code>× Error</code> with the provider's message; quota and billing errors are not retried.</p>
{fig("retry-countdown", "A provider returning HTTP 500 three times: each failure is shown and the status bar counts down to the next attempt. (Captured in 0.6.0; 0.7.0 words it “retry 1 of 3” everywhere and keeps the notice above the eventual answer.)", "Error cards for status 500, notices Retrying in 2s (attempt 2 of 4) and Retrying in 4s (attempt 3 of 4), and a status bar reading Retrying in 3s · attempt 3/4.")}
{fig("error-400", "A non-retryable error (HTTP 400) ends the turn.", "Error card: provider request failed with status 400.")}
<p>Streams time out after 300 seconds without data, and connections after 30 seconds.</p>
""", topic="agent providers troubleshooting", status="runtime"))

    # ---------------- sessions ----------------
    u.append(unit("sessions", "Sessions: saving, resuming and naming", f"""
<p>Chat records every conversation automatically to <code>~/.goshcoder/agent/sessions/&lt;workspace&gt;/&lt;timestamp&gt;_&lt;id&gt;.jsonl</code> (pi's v3 format, mode 0600). A conversation with no reply is not kept. <code>run</code> records only with <code>-continue</code>, <code>-session</code> or <code>-name</code>.</p>
{table(["To…", "Use"], [
 ["Reopen the latest conversation here", "<code>goshcoder -continue</code>"],
 ["Pick one at startup", "<code>goshcoder -resume</code> (numbered list; type the number)"],
 ["Open a specific one", "<code>goshcoder -session &lt;id, prefix or path&gt;</code> (an unknown id creates a new session, F-34)"],
 ["Not record at all", "<code>goshcoder -no-session</code>"],
 ["Look without writing", "<code>goshcoder -session &lt;id&gt; -read-only</code>"],
 ["Store sessions elsewhere", "<code>-sessions-dir &lt;dir&gt;</code> (e.g. pi's <code>~/.pi/agent/sessions</code>)"],
 ["Switch in chat", "<code>/resume</code> (picker) or <code>/resume &lt;id&gt;</code>; <code>/sessions</code> lists"],
 ["Name it", "<code>/name &lt;text&gt;</code> or <code>-name &lt;text&gt;</code>"],
 ["Start over", "<code>/clear</code> or <code>/new</code> (same file; the old part stays recoverable)"],
], "wrapcode")}
{fig("resume-picker", "<code>goshcoder chat -resume</code>: a numbered list of this workspace's sessions; Enter starts a new one.", "Text list of five saved sessions with numbers, ids, dates, message counts and names, and a prompt to choose a number.", wide=False)}
{fig("resumed-session", "A resumed session: the transcript and sidebar are restored.", "Fullscreen interface showing a resumed session named Line mode demo.")}
<p>Only one process can write a session at a time: a lock file next to it is refreshed every 2 seconds and considered stale after 20. A second window opening the same session gets it read-only.</p>
""", topic="sessions", status="runtime"))

    u.append(unit("branching", "Rewinding, branching and cloning", f"""
<ol class="steps">
<li><code>/tree</code> lists your messages as numbered rewind points, with labels and other branches.</li>
<li><code>/fork N</code> rewinds to just before message N. In fullscreen, message N is put back in the editor so you can change it and press <kbd>Enter</kbd> to take the conversation another way. <code>/fork</code> on a point from another branch jumps back to that branch.</li>
<li><code>/label N name</code> names a point; labels show in <code>/tree</code>. <code>/label N</code> with no name removes a label.</li>
<li><code>/clone</code> copies the current branch into a new session file and switches to it.</li>
</ol>
<p>All of this needs a recorded session and an idle agent.</p>
""", topic="sessions", status="runtime"))

    u.append(unit("export", "Export, import and share", f"""
{code('''/export                       # HTML into the current directory (see warning)
/export ~/notes/spike.md      # Markdown
/export ~/backup/spike.jsonl  # the raw session file

goshcoder sessions export <id> transcript.html
goshcoder sessions export <id> --md notes.md
goshcoder sessions export <id> > copy.jsonl   # JSONL to stdout
goshcoder sessions import copy.jsonl          # adopt into this workspace
/import ~/backup/spike.jsonl                  # same, and switch to it''')}
<ul>
<li><strong>HTML</strong> is a single page with no scripts and a policy that blocks all network loads. It includes Markdown, thinking blocks and collapsible tool cards with full arguments and results, from the current context (after the last clear).</li>
<li><strong>Markdown</strong> includes user and assistant text and tool names, but no tool output or thinking.</li>
<li><strong>JSONL</strong> is the complete, lossless file (every branch and cleared message).</li>
<li>Exports are written with mode 0600 and overwrite existing files. The target directory must exist.</li>
</ul>
{fig("export-html-transcript", "An HTML export opened in a browser.", "Exported HTML transcript titled Due dates spike with session metadata and message cards.")}
<div class="callout warn"><p>Bare <code>/export</code> writes <code>goshcoder-session-&lt;id&gt;.html</code> to <code>exports/</code> in the agent directory (mode 0700), not into the project where pi puts it, so it cannot be committed by accident. Give it a path outside the repository.</p></div>
<h4>Sharing</h4>
<p><code>/share</code> explains what will be uploaded and waits for <code>/share confirm</code>; <code>goshcoder sessions share &lt;id&gt; --yes</code> does the same from the shell. It uploads the HTML page as a <strong>secret</strong> gist through the GitHub CLI (<code>gh</code> must be logged in). Secret gists are unlisted, not private. Set <code>GOSHCODER_SHARE_VIEWER_URL</code> to print a viewer link.</p>
""", topic="sessions", status="runtime"))

    u.append(unit("sessions-cli", "Managing sessions from the shell", f"""
{code('''goshcoder sessions                      # this workspace (same as: sessions list)
goshcoder sessions list --all            # every workspace
goshcoder sessions show <id> [--full]    # details and one-line previews
goshcoder sessions rm <id>... [--yes]    # asks first on a terminal
goshcoder sessions gc --older-than 30d   # dry run for this workspace
goshcoder sessions gc --older-than 30d --keep-named --all --yes''')}
<div class="callout warn"><p>There is no trash. <code>sessions rm</code> resolves every reference before deleting anything, asks for confirmation (or needs <code>--yes</code> without a terminal), and refuses a prefix that only matches a session in another workspace; give that session's full id or path instead. <code>gc</code> covers this workspace unless <code>--all</code> is given.</p></div>
<p>The <code>sessions</code> subcommands always use the default session directory; they have no <code>-sessions-dir</code> option (pass a full path instead).</p>
""", topic="sessions", status="runtime"))

    u.append(unit("backup", "Backup and recovery", f"""
<ul>
<li><strong>Everything:</strong> copy <code>~/.goshcoder/agent/</code>. It holds <code>auth.json</code> (secrets: protect the copy), sessions, prompts, skills and gateway settings.</li>
<li><strong>One session:</strong> <code>goshcoder sessions export &lt;id&gt; file.jsonl</code> is lossless; restore with <code>sessions import</code>.</li>
<li><strong>Prompt templates:</strong> <code>goshcoder prompts backup</code> writes <code>goshcoder-prompts-YYYY-MM-DD.tar.gz</code>; <code>goshcoder prompts restore &lt;archive&gt;</code> brings them back, skipping existing names unless <code>--overwrite</code>; <code>--dry-run</code> previews.</li>
<li><strong>After an accidental <code>/clear</code>:</strong> the cleared messages are still in the file. Export the JSONL to keep them, or use <code>/tree</code> and <code>/fork N</code> on the last message before the clear (this restores the conversation up to just before that message). <code>sessions show --full</code> shows only one-line previews.</li>
<li><strong>Damaged files:</strong> a half-written last line is ignored (and trimmed when the session is next opened for writing); other unreadable lines are skipped with a notice. A file with a broken header, or over 256 MiB, cannot be opened and disappears from listings.</li>
<li><strong>Durability:</strong> each entry is appended as it happens and synced to disk at the end of each prompt's run. A reply that was still streaming when the process died is lost; a power cut can lose the last entries.</li>
</ul>
<div class="callout warn"><p>Session files contain everything the agent read and every command's output, with no redaction. Use <code>-no-session</code> for work that should not be written down.</p></div>
""", topic="sessions config", status="source"))

    # ---------------- resources ----------------
    u.append(unit("resources", "Project instructions, system prompt, templates and skills", f"""
<p>GoshCoder reads these at startup and on <code>/reload</code>; <code>/resources</code> shows what was loaded and any warnings.</p>
{table(["Resource", "Where it is looked for", "Effect"], [
 ["<code>AGENTS.md</code> (or <code>AGENTS.override.md</code>, else <code>CLAUDE.md</code>)", "<code>~/.goshcoder/agent/AGENTS.md</code>, then each directory from the repository root (the first ancestor with <code>.git</code>; without one, up to <code>/</code>) down to the workspace: one file per directory", "Added to the system prompt as project context"],
 ["<code>SYSTEM.md</code>", "<code>~/.goshcoder/agent/</code>, then <code>&lt;workspace&gt;/.pi/</code>, then <code>&lt;workspace&gt;/.goshcoder/</code>: first found", "<strong>Replaces</strong> the built-in system prompt (<code>-s</code> overrides it)"],
 ["<code>APPEND_SYSTEM.md</code>", "Same three places: all found", "Appended to the system prompt"],
 ["Prompt templates <code>*.md</code>", "<code>~/.goshcoder/agent/prompts/</code>, <code>&lt;workspace&gt;/.pi/prompts/</code>, <code>&lt;workspace&gt;/.goshcoder/prompts/</code> (first name wins)", "Become <code>/&lt;name&gt;</code> commands"],
 ["Skills (<code>SKILL.md</code>)", "<code>~/.goshcoder/agent/skills</code>, <code>~/.agents/skills</code>, <code>&lt;workspace&gt;/.pi/skills</code>, <code>&lt;workspace&gt;/.goshcoder/skills</code>, and <code>.agents/skills</code> in each ancestor up to the repository root", "Listed to the model; run with <code>/skill:&lt;name&gt;</code>"],
], "wrapcode")}
<p>Templates and <code>SYSTEM.md</code> are looked up in the directory you started in, not the repository root. Symbolic links are skipped, files over 2 MiB are ignored, and project context is wrapped so it cannot impersonate the harness.</p>
{fig("resources-report", "<code>/resources</code> with a project <code>AGENTS.md</code> and a workspace <code>SYSTEM.md</code>; the warning appears only here.", "Resources report listing a custom system file, AGENTS.md, a /review template and a warning that SYSTEM.md replaces the whole system prompt.")}
<div class="callout danger"><p><strong>Repositories you did not write:</strong> a workspace's own <code>SYSTEM.md</code>, <code>APPEND_SYSTEM.md</code>, prompts and skills load only after <code>/trust</code> (or <code>goshcoder trust</code>), as in pi; until then chat names them at startup. A trusted workspace <code>SYSTEM.md</code> replaces the whole system prompt, which chat also says at startup. Read them before trusting a repository you did not write.</p></div>
<h4>Template syntax</h4>
<p>Optional front matter (<code>---</code>, <code>description:</code>, <code>argument-hint:</code>, <code>---</code>). In the body, <code>$1</code>…<code>$N</code>, <code>$@</code> / <code>$ARGUMENTS</code>, <code>${{1:-default}}</code>, <code>${{@:2}}</code> and <code>$$</code> are replaced; arguments are split like a shell command line.</p>
<p><code>/system</code> shows the current system prompt; <code>/system &lt;text&gt;</code> replaces it for the rest of this session.</p>
""", topic="resources security config", status="runtime"))

    u.append(unit("prompts", "Saving and managing prompt templates", f"""
{code('''/prompt                                   # list templates
/prompt save review Review the diff in $1  # save text as /review (user scope)
/prompt save --project review              # save your last message, in .goshcoder/prompts
/prompt edit review                        # open in $VISUAL or $EDITOR
/prompt rm review [--project]
/prompt backup [path]  ·  /prompt restore <archive> [--overwrite] [--dry-run]

goshcoder prompts list | backup [path] | restore <archive> [--overwrite] [--dry-run]''')}
<p>Names must start with a letter or digit and may not be a built-in command. Archives are gzip tar files with a manifest; on restore, member names are re-validated, non-regular files are refused, and sizes are capped (10,000 entries, 64 MiB, 2 MiB per prompt).</p>
""", topic="resources", status="runtime"))

    # ---------------- extensions ----------------
    u.append(unit("btw", "BTW: side questions", f"""
<p><code>/btw &lt;question&gt;</code> asks the current model a question with a copy of the conversation as context; the answer appears as a card and <em>does not</em> enter the main transcript. The main agent must be idle; <kbd>Esc</kbd> cancels.</p>
{code('''/btw what does notes.txt contain?
/btw                                   # list threads
/btw resume btw-1 and what about src/?
/btw bring btw-1 [latest|all|from:N]   # put the exchange into the composer to send
/btw settings [level] | model provider/id | remember on|off''')}
{fig("btw-card", "A BTW answer card. The test gateway's canned reply is shown.", "Card titled BTW · btw-1 under the /btw command.")}
<p>Settings live in <code>~/.goshcoder/agent/pi-btw.json</code>; <code>/btw settings model|thinking &lt;value&gt;</code> changes them and <code>main</code> goes back to the main thread's choice. Anything after <code>/btw</code> is a question unless it is exactly a subcommand (<code>list</code>; <code>resume &lt;id&gt; …</code> or <code>bring &lt;id&gt; …</code> with an existing id; <code>settings …</code>). Threads follow the open session: each is saved with it (newest 50) and comes back with <code>-continue</code>, <code>-resume</code> or an in-chat <code>/resume</code>; <code>/new</code> and <code>/clear</code> discard them. In line mode <code>/btw bring</code> prints the text for you to paste.</p>
""", topic="extensions", status="runtime"))

    u.append(unit("ralph", "Ralph: long-running loops", f"""
<p>A Ralph loop repeats a task over many iterations: each iteration the model works, updates <code>.ralph/&lt;name&gt;.md</code>, and calls <code>ralph_done</code> to continue, until it replies <code>&lt;promise&gt;COMPLETE&lt;/promise&gt;</code> or reaches the iteration limit (default 50).</p>
{code('''/ralph start duedates Add due dates to todo items [--max-iterations 20]
/ralph            # status of this session's loop
/ralph list [--archived]
/ralph stop [name]     # pauses the loop; /ralph resume <name> continues it
/ralph complete [name] # marks it finished
/ralph status [name] · /ralph archive <name> · /ralph delete <name>
goshcoder ralph list | start | status | stop | complete | resume | archive | delete''')}
{fig("ralph-loop", "Iteration 1 of a loop: the injected instructions and the first reply.", "Transcript showing the Ralph loop instructions (iteration 1/50) and a reply.")}
<p>Loop files live in the workspace's <code>.ralph/</code> directory. Ralph is on by default in chat; <code>-ralph=false</code> turns it off, and so does <code>-tools=false</code> unless <code>-ralph</code> is given. A loop belongs to the session that started or resumed it, so <code>-continue</code> keeps it; a loop started with <code>goshcoder ralph start</code> belongs to the next chat that picks it up, and chat names loops another session owns. A broken <code>.ralph</code> (a symlink, say) is reported once and never blocks a prompt.</p>
<h4>When a loop is complete</h4>
<p>Since 2.1.0 the completion marker closes a loop only when nothing the session requires is owed. With the <a href="#advisor">advisor</a> on, a loop said to be complete while a final review is due, a <code>revise</code> is unanswered or the advisor is paused stays open at the same iteration. The claim is kept, and the loop is closed when what was owed has been settled (<code>loop "x" completed at iteration N</code>). If only you can settle it, you are told so (<a href="#ts-loop-not-closed">loop not closed yet</a>). This holds for every model; before 2.1.0 the marker closed the loop whatever was owed.</p>
<h4>Loops on a coding agent</h4>
<p>A <a href="#agents">coding agent</a> runs its own tools and has no <code>ralph_done</code> to call, so until 2.1.0 a loop on an agent stopped after one turn. Now the end of the agent's turn is what moves the loop on:</p>
<ul>
<li><strong>The next iteration is started for the agent.</strong> Its prompt says so, in place of telling it to call a tool it does not have.</li>
<li><strong>Each iteration's work is reviewed first</strong>, where the advisor's policy requires a review of work about to be reported: under Strict, every iteration that changed the code. An iteration is not over while its review is owed. If the review is refused because the agent's checks ran before its last change, the agent is sent back to run them again (<a href="#advisor">Advisor</a>, <em>At the end of a turn</em>), and a command it left running is waited for first (<a href="#agents">Coding agents</a>, <em>Commands left running in the background</em>).</li>
<li><strong>A loop left to run is one task for the advisor's limits</strong>, which are 8 consultations a task and 40 a session by default. Under Strict a long loop reaches the first, stops where it is and tells you (<a href="#ts-loop-held">loop held</a>). The limits are settings: raise <em>Consultations per task</em> in <code>/advisor</code> for a loop you mean to leave running, or choose a policy that reviews less often.</li>
<li><strong>The agent can stop for you</strong> by ending its reply with <code>&lt;promise&gt;BLOCKED&lt;/promise&gt;</code>, which pauses the loop. Two turns in a row in which the agent ran nothing pause it too. <code>/ralph resume &lt;name&gt;</code> continues it (<a href="#ts-loop-paused">loop paused</a>).</li>
<li><strong>The iteration limit</strong> stops it: <code>loop "x" stopped: max iterations (N) reached</code>.</li>
</ul>
<p>With the advisor off the loop simply moves on at the end of each turn.</p>
<p>Since 2.1.1 a loop is no longer held by two defects of 2.1.0. The advice of an agent that had read the project with its own reading tools was discarded, which paused the session where the consultation was required; reading is what a consultation allows, and such advice is taken (<a href="#advisor-agent-reads">A coding agent as the advisor</a>). And while a test was still running and writing build output and logs, every request for the review was refused on stale evidence and counted as a time the agent was sent back, until the three were used up; such output is no longer a change to the code, a listing of file hashes is no longer a check, and a refusal is no longer counted (<a href="#advisor-evidence-freshness">Evidence freshness: what 2.1.1 corrected</a>).</p>
<p>Since 2.2.0, when the optional <a href="#arbitrator">Independent Arbitrator</a> is enabled and resolves a routine technical deadlock between the primary model and the advisor, the active Ralph iteration continues automatically rather than pausing overnight, advancing once corrective work and fresh verification pass advisor review. Held completion claims (<code>claimedIteration</code> in <code>.ralph/&lt;name&gt;.json</code>), consultation and arbitration budgets, and unresolved disputes now survive context compaction and application restarts (<code>-continue</code> / <code>/resume</code>). Pressing <kbd>Esc</kbd> or <kbd>Ctrl+C</kbd> cancels active arbitration cleanly with no stray follow-up turn.</p>
<p>A loop on an agent has been run for real, with Muse Code doing the work and Claude Code (Opus) advising, on Windows, under the Strict policy, on a real project; the defects fixed in 2.1.1 and 2.1.2 were found that way. The 2.2.0 arbitration, multi-iteration, compaction, and restart-recovery flows are verified through the shipped binary against scripted stand-ins and a local mock gateway.</p>
""", topic="extensions", status="runtime"))

    u.append(unit("planner", "Planner: plan first, then review in the browser", f"""
<ol class="steps">
<li><strong>Enter planning mode:</strong> <code>/planner</code> (toggle) or start with <code>-planner</code>. The sidebar says <code>planner</code>; <code>bash</code> is removed and <code>write</code>/<code>edit</code> are limited to Markdown files in the workspace.</li>
<li><strong>The model writes a plan</strong> (a Markdown file with <code>- [ ]</code> items) and calls <code>planner_submit_plan</code>.</li>
<li><strong>Review in the browser.</strong> GoshCoder starts a page on <code>http://127.0.0.1:&lt;random port&gt;/</code> and opens it (or prints the URL). Click a line to annotate it, add overall notes, edit the Markdown directly, then press <strong>Approve</strong> or <strong>Feedback</strong>.</li>
<li><strong>Feedback</strong> goes back to the model, which revises and resubmits; the page then shows what changed. <strong>Approve</strong> switches to executing with full tools; the sidebar tracks the checklist as the model reports <code>[DONE:n]</code>.</li>
</ol>
{fig("planner-mode", "<code>/tools</code> in planning mode: no bash, and <code>planner_submit_plan</code> is offered.", "Tool list without bash and with planner_submit_plan.")}
{fig("planner-write-blocked", "A write to <code>notes.txt</code> during planning is refused.", "Failed write tool card: Planner: during planning, writes and edits are limited to markdown files inside the workspace.")}
{fig("planner-annotate-browser", "The review page served by GoshCoder.", "Browser page titled Planner, Annotate README.md, with line-numbered content, Feedback and Approve buttons and an annotations panel.")}
{fig("planner-annotate-with-note", "Clicking line 3 asked for a note; overall notes are typed on the right.", "Planner page with an annotation for line 3 listed in the Annotations panel and text in the overall notes box.")}
{fig("planner-feedback-sent", "After Feedback the page confirms that GoshCoder received the review.", "Page reading Feedback sent. GoshCoder received your review. You can safely close this tab.", wide=False)}
{fig("planner-feedback-in-chat", "After a line annotation and overall note are sent, the feedback arrives in chat as the next prompt.", "Transcript with the Planner review feedback listing the line 3 annotation and overall notes.")}
<h4>Reviewing without a plan</h4>
{code('''/planner-review                 # review the working-tree (or staged) diff
/planner-review https://github.com/o/r/pull/1   # needs gh
/planner-annotate docs/design.md  # a file, folder, or http(s) URL
/planner-last                     # the latest assistant reply''')}
<p>The phase and checklist are stored per repository in <code>~/.goshcoder/agent/planner/</code> and shared by every window on that repository. The page accepts requests only from this machine with a matching Host header. While planning only an allow-list of tools is offered (read, ls, grep, find, Markdown-only write and edit, web search, Aperture's list/search/describe, and <code>planner_submit_plan</code>); executing restores the session's own tools plus <code>planner_mark_done</code>, and never adds tools a <code>-tools=false</code> session lacks.</p>
""", topic="extensions", status="runtime"))

    policies = [
        ("disabled", "Never. <code>/advisor consult</code> still works.", "Nothing"),
        ("on-demand", "When it judges it useful.", "Nothing"),
        ("balanced", "On its plan, on significant architecture, when work spreads across subsystems, when a check keeps failing or regresses, before high-risk operations, and before reporting substantial work complete.", "All of those except architecture, which no program can detect"),
        ("strict", "As balanced, sooner, and at each implementation stage.", "The same with lower thresholds, plus stage checkpoints"),
        ("custom", "Whatever you switch on.", "Whatever you switch on"),
    ]
    # 2.1.1: what the user is told when an agent that advises used a tool of
    # its own. The wording is the program's; `x` stands for the file.
    advisor_notes = [
        ("The advisor looked at the project itself while it answered, with its own reading tools: read notes.txt.",
         "The agent read before it answered. The advice is taken."),
        ("The advisor's first reply was discarded: it used a tool of its own for more than reading the project (`edit` of x). It was asked again and answered without tools.",
         "The agent did more than read, was corrected once, and then answered. The second answer is the advice."),
        ("That call was carried out before it could be refused (`edit` of x): a consultation is not to change or run anything, so look at what it did.",
         "Added to the note above where an agent that cannot be held to reading from outside carried the call out before anything could refuse it: Antigravity, Kiro and OpenCode. Mistral Vibe and Grok Build are held to reading only as far as they ask as documented (the table under <a href=\"#agents\">Coding agents</a>, <em>Planning</em>)."),
    ]
    u.append(unit("advisor", "Advisor: a second model that reviews the work", f"""
<p>One model does the work; a second one reviews it where a second opinion is worth a request. The <strong>primary model</strong> keeps the tools, the edits and the responsibility. The <strong>advisor</strong> changes nothing and runs nothing: it is sent a question with evidence and answers with an assessment, risks, a recommended approach, the verification it wants, open questions, and one of <code>proceed</code>, <code>revise</code> or <code>escalate</code>. A model that advises is offered no tools; a coding agent that advises may read the project with its own reading tools (<a href="#advisor-agent-reads">A coding agent as the advisor</a>). It is off until you set it up, and while it is off a session is exactly as it was without it.</p>
<p>Any model in <code>/model</code> can advise any other: same provider or another, API key, gateway or coding agent. (This unit describes the advisor as 1.0.0 shipped it; what follows about sign-ins is as of 2.0.0; <em>Stale evidence</em>, <em>At the end of a turn</em> and <em>When you are needed</em> are as of 2.1.0; and <em>A coding agent as the advisor</em> and <em>Evidence freshness: what 2.1.1 corrected</em> are as of 2.1.1.) A provider you reach with an API key advises with that key; no second key is needed because a model is advising. A subscription advises through its own agent, read-only: a ChatGPT plan through <code>codex-cli</code>, Copilot through <code>copilot-cli</code>, Claude through <code>claude-code</code>, Grok through <code>grok-build</code>, Kimi Code through <code>kimi-cli</code>, Muse Code through <code>muse-code</code> (see <a href="#agents">Coding agents</a>). GoshCoder has no login to any of those plans, so an advisor that an earlier version set up on one is refused with the reason until you choose again (<a href="#removed-logins">Sign-ins removed in 1.3.0 and 2.0.0</a>).</p>
<ol class="steps">
<li><strong>Open the settings:</strong> <code>/advisor</code>. Choose a provider and a model, check <em>Sign-in and billing</em>, and turn it on. <code>t</code> sends one tiny request and reports how it was answered: a stored login, a coding agent's own sign-in, an API key, a gateway or a cloud account.</li>
<li><strong>Work as usual.</strong> The primary model consults the advisor when the policy calls for it, and GoshCoder holds file changes at the enforced points until it has.</li>
<li><strong>Read the advice</strong> in the transcript (<code>Ctrl+O</code> expands it), in <code>/advisor status</code> and <code>/advisor history</code>, and in the sidebar's Advisor block.</li>
</ol>
{fig("advisor-settings", "<code>/advisor</code>: the advisor, its sign-in and the connection test, then the consultation policy with the triggers it stands for.", "Advisor settings panel: Primary and Advisor lines naming gateway billing, the Advisor section with provider, model, sign-in and a passed connection test, and the Consultation section with policy Balanced and its triggers.")}
{fig("advisor-settings-limits", "Further down: limits, what happens when the advisor cannot be reached, how advice is shown, and where the settings are saved.", "Advisor settings panel scrolled to Limits (8 consultations per task, 40 per session, 3 revision rounds, context and response budgets, timeout, retries), When the advisor is unavailable, Display and Saved in.")}
<h4>Who is billed</h4>
<p>The credential is <strong>pinned</strong>. Where a provider can be reached more than one way, you choose which, and every consultation checks that the provider still resolves to that source. If it does not (the stored key it was pinned to is gone and another key is in the environment, say) the consultation is refused with <code>auth-mismatch</code> and nothing is sent. A settings file written by hand that names no sign-in is refused the same way while the provider has two (<code>not-configured</code>), until you choose. Every advice card, the status report and the connection test name the source.</p>
<div class="callout warn"><p>An advisor on a <strong>different provider</strong> is sent excerpts of your session: your requests, project instructions, recent command output, the working-tree diff and the files under discussion. GoshCoder says so when you choose one and keeps a <em>Different providers</em> line in the panel. Credentials it knows are removed from what is sent, key-shaped text after that, and files that usually hold secrets are not attached.</p></div>
<h4>Policies</h4>
{table(["Policy", "The primary model consults", "Enforced by GoshCoder"], [[f"<code>{a}</code>", b, c] for a, b, c in policies])}
<p><em>Enforced</em> means at the tool, not in the prompt: a <code>write</code>, <code>edit</code>, file-changing or high-risk shell command, <code>planner_submit_plan</code> or <code>ralph_done</code> that is due a consultation is not run, and its result is a message beginning <code>Advisor gate:</code>. Under Balanced that happens before a task's fourth file change if nothing was consulted, when changes reach three areas of the project, when the same check has failed three times running or a passing one starts failing, before a high-risk command or protected path, and at the end of a turn when four or more file changes have had no final review. High-risk commands are recognised by pattern (<code>sudo</code>, recursive deletes, force-pushes and history rewrites, <code>git reset --hard</code>, destructive SQL, dependency changes, deploys, a downloaded script piped to a shell); add your own paths with <em>Protected paths</em>.</p>
<p>The advisor's approval never loosens anything: workspace confinement, Planner restrictions, project trust and <code>-tools=false</code> hold whatever it says.</p>
{fig("advisor-consulting", "The primary model is waiting on the advisor. The sidebar and the status line say so; Esc stops it.", "Transcript with a running advisor card for a planning consultation, the sidebar showing consulting, planning, 0.7s, and the status line Waiting on the advisor.")}
{fig("advisor-revise", "The advisor answered <code>revise</code>. File changes are held until the primary model sends a corrected plan or records why not.", "Advisor card: planning, revise, 3 risks raised, assessed independently before seeing the proposal; the sidebar shows number 1 revise, unanswered.")}
{fig("advisor-advice-expanded", "<code>Ctrl+O</code>: the advisor's independent assessment, written before it saw the proposal, then its evaluation of the proposal.", "Expanded advisor card with an Independent assessment section followed by Evaluation of the proposal: assessment, three identified risks, recommended approach, required verification.")}
<h4>Independent review</h4>
<p>For planning, architecture, risk and final-verification consultations, and any the policy required, the advisor is asked in two steps. First it is sent the problem and the evidence only (your requests, the reason for the consultation, the checks and tool activity GoshCoder recorded, the diff, the files) and writes its own assessment. That assessment is saved. Only then is it shown what the primary model proposes. This keeps it from simply agreeing with a confident summary. It costs a second request; <em>Independent review</em> can be set to always or off.</p>
<h4 id="advisor-agent-reads">A coding agent as the advisor</h4>
<p>A <a href="#agents">coding agent</a> consulted as the advisor works in a session of its own that may only read, and it may read: Claude Code is started with exactly <code>Read</code>, <code>Glob</code> and <code>Grep</code>. What the agent does with its own tools is reported to GoshCoder as calls already made. Until 2.1.1 the advisor took any reply that carried such a call for an attempt to call a tool, and threw the advice away: <code>Advisor: unavailable (invalid-response): The advisor tried to call a tool instead of giving advice; its reply was discarded.</code> Where the consultation was required the session paused (<code>Gated work is paused until you decide</code>) and a <a href="#ralph">Ralph loop</a> was held. So GoshCoder was rejecting reading that the consultation permits. This was found in real use, with Muse Code doing the work and Claude Code (Opus) advising. Mistral Vibe as the advisor, which reads by asking, would have failed this way every time.</p>
<p>Since 2.1.1 the advisor follows a consulting agent's turn through its own reading to its answer, and what the agent wrote is the advice. What counts as reading is decided from each call as it was recorded:</p>
<ul>
<li>reading a file of the project that holds no credentials and does not lie outside the project;</li>
<li>a search (<code>Glob</code>, <code>Grep</code> and their like);</li>
<li>a shell command, only when every command on its line is one known to only read (<code>cat</code>, <code>ls</code>, <code>grep</code>, <code>rg</code>, <code>git diff</code>, <code>git log</code>, <code>git status</code>, <code>git show</code>, <code>Get-Content</code>, <code>Get-ChildItem</code>, <code>Get-FileHash</code>, <code>find</code> without an action, and their like), nothing is written and nothing is started.</li>
</ul>
<p>Everything else is not reading: a write, an edit, a command that changes, builds, tests or runs something, anything that reaches outside the machine (<code>curl</code>), a credential file, a file outside the project, a tool with no counterpart, anything not recognised. Credential files and files outside the project are recognised by their Windows paths as well (<code>C:\\Users\\x\\.ssh\\config</code>, <code>..\\other\\x</code>, <code>\\\\server\\share\\x</code>), and on Windows a project file that an agent names with its directory in another case is still a project file.</p>
<p><strong>One correction.</strong> When a reply comes with something other than reading, the agent's turn is stopped and the reply is discarded. The advisor is asked once more, in a message that begins <code>Advisor correction:</code> and says why the reply was discarded and what a consultation allows, tells it <code>Do not use any tool now</code>, and asks for its advice from the evidence already supplied. A second such reply fails the consultation as <code>invalid-response</code>, as before (<code>…Both replies were discarded and no advice was taken.</code>), and a required consultation still pauses the session. Nothing is approved by a discarded reply. The correction is not one of the retries for transient failures (the <code>retries</code> setting) and is not repeated. A model that advises and writes a tool call is treated the same, one correction and then failure: it is offered no tools, and nothing ever runs what it asks for. A consulting agent that makes more than 40 calls of its own without answering is stopped and asked once to answer from the evidence.</p>
<p><strong>What you are told.</strong> A note comes with the advice and is kept with the consultation's record.</p>
{table(["Note", "When"], [[f"<code>{esc(a)}</code>", b] for a, b in advisor_notes], "wrapcode")}
<p><strong>What the primary model is told.</strong> The advice as handed to the working model ended <code>…it was given without access to the files or the ability to run anything</code>. From an agent that advises it ends <code>…given by a coding agent in a session that is only for reading: it may have read files in the project itself, and it was not to change or run anything.</code></p>
<p>No restriction on what a consultation may do was loosened. The agents are started exactly as before, with the same switches and the same refusal of every request for permission. MCP servers still never go to a consultation, and secret files still never reach the advisor through GoshCoder.</p>
<h4>A <code>revise</code> has to be answered</h4>
<p>After <code>revise</code> or <code>escalate</code>, gated work waits for one of: a new consultation that ends in <code>proceed</code>; <code>respond_to_advisor</code> with <code>adopt</code> (at the planning checkpoint the corrected plan still has to go back); <code>respond_to_advisor</code> with <code>reject</code> or <code>adopt_partly</code> and a real justification, which you are shown and the advisor sees next time; or you. An <code>escalate</code> is yours to settle: the advisor cannot withdraw it by answering a later question.</p>
{fig("advisor-workflow", "A whole task under the Strict policy: plan revised, corrected plan approved, files written, tests run, final review requested by GoshCoder and passed.", "Transcript with advisor cards planning revise and planning proceed, two write cards, a bash card running unit tests, an advisor gate line requesting a final review, and an advisor card final verification proceed; the sidebar shows 3 consults, 3 of 8 this task.")}
<h4>When the two models disagree</h4>
<p>After three <code>revise</code> verdicts in a row (<em>Revision rounds before you decide</em>) the exchange stops. Nothing more is sent, the work is held, and you are shown each model's position, the risks the advisor still sees, the evidence GoshCoder recorded, and your choices. Nothing is decided for you.</p>
{fig("advisor-disagreement", "The revision limit was reached: both positions, the unresolved risks, the recorded evidence, and four choices.", "Notice listing Where each stands for the primary model and the advisor, Risks the advisor considers unresolved, Verification the advisor asks for, Evidence GoshCoder recorded and Your options, above a picker titled The models disagree with Keep the primary model's approach, Allow more rounds, Turn the advisor off and Decide myself.")}
<h4>Stale evidence</h4>
<p>GoshCoder keeps its own record of changes to the code and of test, build and lint runs. A check that ran before the latest change is stale and is shown as such. A final review is refused, before any request is made and at no cost, when the newest check is older than the latest change, or when a check was started and is still running; and a review that passed stops counting as soon as the code changes. Changes GoshCoder did not make itself are noticed through git.</p>
<p><strong>What counts as a change.</strong> Since 2.1.0, only a change to the project's code. A temporary file outside the workspace (under <code>/tmp</code> and the like), the bookkeeping of a tool at work (<code>.ralph</code>, <code>.git</code>, <code>.goshcoder</code>, a coding agent's own directory such as <code>.claude</code>) and build or test output that git ignores (under <code>target/</code> or <code>node_modules/</code>, a <code>.log</code>) neither make an earlier check stale nor count toward a review. Before, a note written to <code>.ralph</code> made tests that had just passed stale. The rule is conservative: whatever cannot be told apart from code is code. So <code>.env</code> is still code although git ignores it, and a new file under <code>target/</code> is still code in a project that keeps files of its own there (until 2.1.1, in any project that did not ignore <code>target</code>). <code>git commit</code> still counts as a change, on purpose (a hook may rewrite files), so tests run before a commit are stale after it. This applies to a model that uses GoshCoder's own tools as much as to a coding agent, and a path that is protected or declares dependencies is high-risk whatever kind of file it is. Until 2.1.1 these rules were applied to the <code>write</code> and <code>edit</code> tools only, never to what a shell command writes, and git's ignore rules were the only way build output was told from code: see <a href="#advisor-evidence-freshness">Evidence freshness: what 2.1.1 corrected</a>.</p>
{fig("advisor-status", "<code>/advisor status</code>: models, the pinned sign-in, the task's counts, whether the last review still covers the files, and usage as the provider reported it.", "Notice: Advisor on, policy Strict, primary and advisor models, sign-in gateway pinned, this task 2 file changes and 3 of 8 consultations used, Review number 3 passed and the files are as it reviewed them, this session 3 consultations with token counts, last advice.")}
<h4 id="advisor-evidence-freshness">Evidence freshness: what 2.1.1 corrected</h4>
<p>2.1.1 corrects what GoshCoder takes a command for, which files it takes for the project's, and what it counts. Nothing about the Strict policy or about evidence freshness is relaxed. The defects were found in real use on Windows. With a sanitizer test still running and writing build output and logs, every request for the final review was refused: <code>A final review needs current evidence, and the last check, `copy-item &amp;&amp; get-filehash &amp;&amp; select-object`, ran before the latest 4 changes to the files, so its result (pass) says nothing about the code as it is.</code> After a few rounds the notice said <code>The primary model was sent back 3 times to bring the evidence up to date</code>, the session went back to Ready and the <a href="#ralph">Ralph loop</a> was held. A listing of file hashes had been recorded as a check that passed; a test run with its output redirected to a log had been recorded as a change to the files, so each rerun made the evidence one change staler; and every refused request had been counted as a time the primary was sent back, though GoshCoder had not sent it back once. In the other order the same defects let a final review be made and passed on the strength of a hash listing, with the tests never rerun after the last change.</p>
<p><strong>What a command line is read as.</strong> A line may be a POSIX shell's, PowerShell's or cmd's, and is not said to be any of them.</p>
<ul>
<li><strong>Windows paths.</strong> A backslash inside a word and before part of a file's name separates the parts of a Windows path: <code>build\\out\\run.log</code> is <code>build/out/run.log</code>. Elsewhere it still escapes, as in <code>my\\ file.txt</code>. Before, every backslash was read as an escape and dropped, and no path was left. A backtick at the end of a line carries a PowerShell line on.</li>
<li><strong>The files a command writes</strong> are read off its line: where output is redirected, and what is copied to, created, moved or removed (<code>cp</code>, <code>mv</code>, <code>rm</code>, <code>tee</code>, <code>mkdir</code>; <code>Copy-Item</code>, <code>Move-Item</code>, <code>Remove-Item</code>, <code>Set-Content</code>, <code>Out-File</code>, <code>New-Item</code>; <code>copy</code>, <code>del</code> and their like). Each is judged exactly as a write or an edit of that file would be (<em>What counts as a change</em>, above). A command whose every write is to something that is not the project's code is not a change to the code, so a test run with its output redirected to a log under ignored build output is evidence and not a change. Output sent nowhere (<code>/dev/null</code>, <code>$null</code>, <code>NUL</code>) or to a temporary file (<code>/tmp</code>, <code>$env:TEMP</code>, <code>%TEMP%</code>) writes nothing. A command that changes files it does not name (a formatter, <code>git checkout</code>, <code>sed -i</code>, an archive unpacked) is still a change, as before.</li>
<li><strong>Never a check, however it ends:</strong> managing files (<code>cp</code>, <code>mv</code>, <code>rm</code>, <code>copy</code>, <code>del</code>, <code>Copy-Item</code> and their like), hashing them (<code>sha256sum</code>, <code>md5sum</code>, <code>certutil</code>, <code>Get-FileHash</code>), looking things up (<code>dir</code>, <code>type</code>, <code>where</code>, <code>Test-Path</code>, <code>Get-*</code>, <code>Select-*</code>, <code>Where-*</code>, <code>Sort-*</code>, <code>Measure-*</code>, <code>Format-*</code> and their like) and version control (<code>git</code> in any form). A hash says a file is what it is, and nothing about whether the code works.</li>
<li><strong>PowerShell statements</strong> are read as what they are. <code>$x = command</code> runs the command. A value on its own (<code>"python exit=$LASTEXITCODE"</code>, <code>$LASTEXITCODE</code>), the head of a loop (<code>foreach (…)</code>, <code>for … in …</code>) and a brace run nothing. <code>wsl …</code>, <code>cmd /c …</code>, <code>powershell -Command …</code> and <code>bash -c …</code> are read as the command they run.</li>
<li><strong>A line's exit status is its last command's.</strong> A check followed by other commands that run whatever it did (<code>;</code>, a new line, <code>||</code>, a pipe) has not reported its own status, unless the line hands it on: <code>&amp;&amp;</code> to the end, <code>set -e</code>, <code>; exit $?</code>, <code>|| exit 1</code>, or PowerShell's <code>if ($LASTEXITCODE -ne 0) {{ exit … }}</code>. The result of a check that has not reported its own status is read from its output: the failure lines of the common tools, as before, and also a status the line printed for itself (<code>exit=1</code>, <code>python exit=1</code>, <code>rc=2</code>, <code>exit code: 1</code>). Where nothing says it failed, it is reported to the advisor as <code>no failure seen in its output (its own exit status was not reported: it was piped on, or other commands ran after it)</code>, not as passed. Before, <code>a; b; c</code> was trusted like <code>a &amp;&amp; b &amp;&amp; c</code>.</li>
<li><strong>Started and not waited for.</strong> <code>Start-Process</code> without <code>-Wait</code>, <code>Start-Job</code>, <code>start</code> and a trailing <code>&amp;</code> come back at once. What they started is recorded as started, neither a pass nor a failure, and never as a pass. For Muse Code, whose own background commands GoshCoder can follow to their end, the waiting of 2.1.0 still applies (<a href="#agents">Coding agents</a>, <em>Commands left running in the background</em>).</li>
</ul>
<p><strong>What is the project's.</strong> What is the project's code is told from a file's path and, for build output, from git.</p>
<ul>
<li><strong>One file under every name.</strong> A path is the same file whether PowerShell (<code>C:\\Users\\me\\proj\\build\\x.log</code>), WSL (<code>/mnt/c/Users/me/proj/build/x.log</code>), Git Bash (<code>/c/Users/…</code>), Cygwin (<code>/cygdrive/c/…</code>) or a share (<code>\\\\wsl.localhost\\Ubuntu\\home\\me\\proj\\…</code>, <code>\\\\wsl$\\…</code>) names it, and in any case of letters on a Windows drive. The temporary directories of Windows and of WSL are recognised (<code>…\\AppData\\Local\\Temp\\…</code>, <code>C:\\Windows\\Temp\\…</code>, <code>\\\\wsl.localhost\\&lt;name&gt;\\tmp\\…</code>).</li>
<li><strong>Build output is not the project's code</strong> when it reads as build output and git says so as well. It reads as build output when it lies under <code>build</code>, <code>target</code>, <code>dist</code>, <code>out</code>, <code>node_modules</code>, <code>logs</code> and the like, or is a <code>.log</code>, <code>.o</code>, <code>.pyc</code> and the like. Git says so in one of three ways: the project ignores it; or it lies in such a directory in which the project tracks no file at all; or it is such a file and the project does not track it. 2.1.0 had only the first. A file the project tracks is the project's wherever it lies, and so is a new file in a directory with a build tool's name where the project keeps other files. Outside a git repository nothing can be asked, and everything is the project's.</li>
<li><strong>The fingerprint of the workspace</strong>, by which changes that GoshCoder did not make are noticed, no longer includes untracked files that are output in that sense. Before, a log or a result file that a running test kept rewriting moved it on every look, and each move counted as a change. Tracked changes and new source files move it exactly as before.</li>
</ul>
<p><strong>What is counted.</strong> A refusal of a final review on stale evidence uses nothing up, however often the primary asks. What is bounded, at three as before, is how often GoshCoder sends the primary back for it, and that is counted where it is done. A primary that was refused when it asked, and whose turn then ends with the evidence as it was, is sent back, the first time. Sent back and returning with the evidence unchanged, it is not asked the same thing again. Being told to wait for a check that is known to be still running is not counted against those three. It has a count of its own, also three, after which a running check no longer stands in the way and is reported to the advisor as having no result. The notice when a review is owed says which happened. It reads <code>…The primary model was told so when the review was asked for, and ended its turn with the evidence as it was.</code> when the primary was never sent back, and <code>…was sent back once…</code> or <code>…was sent back N times…</code> when it was.</p>
<p><strong>What did not change.</strong> A change to a file the project keeps makes every earlier check stale, exactly as before. A final review is refused on stale evidence, exactly as before. The bound of three is the same number, and Strict gates what it gated. Copying a result into <code>docs\\</code> after the tests ran is a change to the project, and the tests are asked for again: that is the rule working, not the defect.</p>
<h4>At the end of a turn</h4>
<p>When the primary's turn ends and the policy still requires a final review, the run is kept going for it. What happens when that review is refused on the evidence was fixed in 2.1.0.</p>
<ul>
<li><strong>A model with GoshCoder's tools</strong> is told to ask for the review. A refusal is the result of its <code>consult_advisor</code> call, as before: <code>Advisor gate: no request was sent. A final review needs current evidence, and … Then request the review again.</code> A model that then reruns its checks and stops without asking again is now kept going for the review; before, it was asked once per task.</li>
<li><strong>A coding agent</strong> has no advisor tool, so GoshCoder asks for the review on its behalf. Until 2.1.0 a refusal was shown as a notice and the session went back to Ready, with nothing sent to the agent. Now the agent is sent a message from GoshCoder that begins <code>Advisor gate: this work was about to be reviewed before it is reported complete, and the review was not made, because the evidence it would rest on is not current:</code>, names the check and why it no longer counts, and tells it to run it again and change nothing else unless a check fails. You see <a href="#ts-review-not-made"><code>The review was not made yet: …</code></a>, and the review is asked for again when the agent finishes.</li>
<li><strong>Bounded.</strong> A refusal on the evidence sends nothing to the advisor and counts against no limit. The primary is sent back at most three times for one review, and only while the evidence changes in between: one that comes back with nothing rerun is not asked the same thing twice. In 2.1.0 every refusal was counted as one of the three, whoever had asked, so the three could be used up without the primary being sent back once; since 2.1.1 only being sent back is counted (<a href="#advisor-evidence-freshness">Evidence freshness</a>, <em>What is counted</em>). When it stops you are told what is owed and why (<a href="#ts-review-owed"><code>A final review is still required for this task …</code></a>), and your next message goes on with the same task, whose end asks for the review again.</li>
<li><strong>Notices that are true of an agent.</strong> An agent that has no way to consult is no longer said to have “finished without” a review. For an agent the notice reads <code>The policy requires a final review of this work, and it has not been made. Your next message goes on with this task, or run /advisor consult to ask for the review yourself.</code></li>
<li><strong>Stopping.</strong> <kbd>Esc</kbd> stops a review that is being made for an agent at once. Nothing is recorded as a failure of the advisor, nothing is paused, and nothing is sent to the agent afterwards.</li>
</ul>
<h4>When you are needed</h4>
<ul>
<li>The advisor is paused, or cannot be reached where a consultation is required.</li>
<li>The two models still disagree at the revision limit, or the advisor answered <code>escalate</code>.</li>
<li>A consultation limit is reached.</li>
<li>The evidence is still out of date after the primary was sent back three times, or it came back with nothing changed.</li>
<li>In a <a href="#ralph">Ralph loop</a> on a coding agent: the agent says it is blocked, or does nothing two turns running.</li>
<li>You stopped the run; or a coding agent asks for permission or has a question, as before.</li>
</ul>
<h4>Commands</h4>
{code("""/advisor                      settings panel (a summary in line mode)
/advisor on | off
/advisor model [provider/model]
/advisor policy [disabled|on-demand|balanced|strict|custom]
/advisor consult [question]   ask the advisor yourself
/advisor status
/advisor history [n]          list, or show consultation n in full
/advisor test                 check the connection and how it is billed
/advisor retry                try a paused consultation again; allow more rounds
/advisor override             let the waiting step through once; keep the primary's approach
/advisor cancel               stop a consultation in progress
/advisor reset [settings]     forget this session's advisory history, or the saved settings
/advisor settings             every setting, its key and where the value comes from
/advisor set [--project] <key> <value>    /advisor unset [--project] <key>""")}
<p>Asking in words works too: "get a second opinion on the locking" or "ask the advisor whether this schema is sane" makes a consultation required for that task.</p>
<h4>Limits, failures, and the rest of GoshCoder</h4>
<ul>
<li><strong>Limits:</strong> 8 consultations per task, 40 per session, 3 revision rounds, 24,000 tokens of context, a 2,000-token reply, 180 s, 2 retries, all adjustable. Identical questions on unchanged evidence are answered from the record without a request.</li>
<li><strong>When the advisor cannot be reached</strong> the failure is named (<code>auth-expired</code>, <code>rate-limited</code>, <code>network</code>, <code>timeout</code>, <code>context-too-large</code>, <code>invalid-response</code>, <code>unsupported</code> and others). An optional consultation then continues with a warning, pauses, or tries the fallback advisor you named, as you chose. A <em>required</em> one pauses the task until you retry, override once, or turn the advisor off. GoshCoder never picks another model, provider or credential by itself.</li>
<li><strong>Planner:</strong> a plan is reviewed by the advisor before it is shown to you. <strong>Ralph:</strong> a loop run by a model that calls <code>ralph_done</code> is consulted when it stalls, not every iteration; a loop on a coding agent has each iteration's work reviewed where the policy requires a final review, and for either the completion marker closes a loop only when nothing the policy requires is owed (see <a href="#ralph">Ralph</a>).</li>
<li><strong>Sessions:</strong> consultations, answers, overrides and disagreements are saved with the session and come back on <code>-continue</code> and <code>/resume</code>; after a compaction the decisions are restated to the primary model from that record.</li>
<li><strong>Settings</strong> are global (<code>advisor.json</code> in the agent directory) with per-project overrides in <code>.goshcoder/advisor.json</code>, which are ignored until you <code>/trust</code> the project. <code>s</code> in the panel switches which one you are editing.</li>
<li><strong><code>goshcoder run</code></strong> uses the advisor only with <code>-advisor</code> or the <code>nonInteractive</code> setting, and stops with a non-zero status where an interactive session would ask you.</li>
<li><strong>Tokens</strong> are shown as the provider reports them. No cost is shown for the advisor.</li>
</ul>
<p>The complete description, with every setting key, is in the <a href="{REPO_ROOT}docs/reference.md#model-advisor">reference</a>.</p>
""", topic="extensions security", status="runtime"))

    u.append(unit("arbitrator", "Independent Arbitrator: resolving technical deadlocks", f"""
<p>Since 2.2.0, GoshCoder supports an optional read-only third model role: the <strong>Independent Arbitrator</strong>: so extended autonomous sessions (such as overnight 8-12 hour <a href="#ralph">Ralph</a> runs) do not stall on routine technical disagreements between the primary model and the advisor.</p>
<p>The arbitrator is <strong>off by default</strong> (preserving all pre-2.2.0 behavior) and stays <strong>strictly dormant</strong> during normal coding when enabled. It never edits files, runs arbitrary shell commands, or expands project scope. Productive corrective work (the executor implementing fixes, rerunning checks, waiting on background tests, or the advisor catching a new defect) does not trigger arbitration; only a genuine unresolved deadlock that reaches <code>maxRevisionRounds</code> and would otherwise pause for you invokes it.</p>
{fig("arbitrator-settings", "<code>/advisor</code> scrolled to the Independent Arbitrator section in 2.3.4: separate from advisor fallback, with pinned auth, budgets, timeout, fail-closed unavailable behavior, and the 2.3.4 model-first Engineering Team &amp; Provider Usage sidebar.", "Advisor settings panel scrolled to Independent Arbitrator in GoshCoder 2.3.4 showing Arbitrator On, provider Codex, model default, sign-in, xhigh reasoning, Test arbitrator, 5 per task, 10 per session, 1 attempt per dispute, 180s timeout, and Pause and ask me when unavailable alongside the model-first sidebar (Ember 1.1, Opus 5.5, Astra 6.3) and Provider Usage.")}
<h4>Arbitration vs. advisor fallback</h4>
<p>Keep the two separate: <strong>arbitration</strong> resolves a technical deadlock between the primary model and the advisor, while <strong>advisor fallback</strong> (<code>onUnavailable: fallback</code>) handles an unavailable advisor (outage, expired auth, exhausted quota, timeout). GoshCoder never silently substitutes the arbitrator as a fallback advisor or switches billing sources.</p>
<h4>Verdicts and hard safety boundaries</h4>
<p>The arbitrator receives a bounded, secret-redacted evidence package (your requirements, workspace scope, both positions, diffs, split confirmed vs. failed/pending checks, freshness, prior attempts, and safety constraints). With <em>Independent review</em> on, it writes an evidence-only assessment before seeing either model's preferred solution. It must return one of six structured verdicts (8-section format or strict JSON): <code>uphold_advisor</code>, <code>uphold_executor</code>, <code>require_corrective_work</code>, <code>recommend_alternative</code>, <code>require_additional_evidence</code>, or <code>escalate_to_user</code>.</p>
{fig("arbitration-lifecycle", "<code>/advisor arbitrator history 1</code>: the arbitrator's verdict, reasoning, evidence, corrective actions, required verification, and two-step independent assessment.", "Transcript showing Arbitration #1 Require corrective work by codex-cli/default with reasoning, evidence, outstanding risks, corrective actions, required verification, and independent assessment alongside the 2.2.0 sidebar.")}
<div class="callout warn"><p><strong>Fail-closed safety boundaries.</strong> Arbitrator output is untrusted model-generated advice, never privileged system instructions. Malformed, partial, or contradictory verdicts pause for you and never count as approval. An arbitrator can <strong>never</strong> waive high-risk approvals (<code>requireApproval</code>), advisor <code>escalate</code> verdicts, workspace confinement, agent permissions, <code>/trust</code>, credential/billing pinning, or mandatory verification (it cannot convert a failed, stale, or unverified test into a pass). External agents that cannot enforce read-only execution from outside (<code>antigravity</code>, <code>kiro-cli</code>, <code>opencode-cli</code>) are refused as arbitrators (<a href="#ts-arbitrator-unsafe">unsafe arbitrator agent</a>).</p></div>
<h4>Commands and defaults</h4>
{code("""/advisor arbitrator on | off
/advisor arbitrator model [provider/model]
/advisor arbitrator test
/advisor arbitrator status
/advisor arbitrator history [n]
/advisor arbitrator set [--project] <key> <value>""")}
{table(["Setting (<code>arbitrator.*</code>)", "Default", "Range / Notes"], [
    ["<code>enabled</code>", "<code>false</code>", "Off until explicitly configured"],
    ["<code>provider</code> / <code>model</code> / <code>auth</code>", "unset", "Catalog-discovered; pinned credential; non-read-only agents refused"],
    ["<code>maxPerTask</code> / <code>maxPerSession</code>", "<code>5</code> / <code>10</code>", "1-50 per task, 1-100 per session; survive restart"],
    ["<code>maxAttemptsPerDispute</code>", "<code>1</code>", "1-3; identical unchanged disputes are deduplicated"],
    ["<code>timeoutSeconds</code>", "<code>180</code>", "10-1,800 seconds"],
    ["<code>onUnavailable</code>", "<code>pause</code>", "<code>pause</code> or <code>escalate</code> (never auto-approves)"],
])}
<p>Full details and unattended configuration examples live in the <a href="{REPO_ROOT}docs/reference.md#independent-arbitrator">reference</a> and <a href="{REPO_ROOT}docs/guide.md">user guide</a>.</p>
""", topic="extensions security", status="runtime"))

    u.append(unit("advisor-verification", "Advisor: how it was verified, and its limits", f"""
<p>The 1.0.0 advisor screenshots use the shipped binary against a <strong>scripted gateway on localhost</strong> ({src('scripts/advisor-eval.py')}); the 2.2.0 arbitrator and sidebar screenshots use the shipped 2.2.0 binary against deterministic stand-ins for Muse Code, Claude Code, and Codex. Everything between the endpoints is real: the interface, the agent loop, the tools, the protocol bridges, the HTTP transport, and the session log.</p>
{table(["What", "How it was checked"], [
    ["Settings, layering, project trust, pinned credentials, refusal when a credential changes", "Unit tests against the real catalog and credential code"],
    ["Gates at the tool boundary, thresholds, high-risk patterns, limits, duplicate detection, stale evidence, the revision bound", "Deterministic unit tests"],
    ["A whole task in a session, compaction, reopening, Planner, Ralph", "Tests with scripted model replies through the real agent loop and session log"],
    ["2.1.0: what is not a change to the code, checks left running, the bound on sending a primary back, the notices worded for an agent", "Deterministic unit tests"],
    ["2.1.0: a final review refused on stale evidence, the primary sent back and then reviewed (a coding agent, and a model with tools); a primary that does not rerun its checks; stopping the run during the review; a Ralph loop on a coding agent going on, closing only after its review, pausing when the agent does nothing and stopping at the consultation limit", "Tests with a scripted primary and advisor through the real agent loop; two of them run the whole sequence through the real bridge to a scripted agent as well"],
    ["2.1.0: the same sequence, unattended, in a Ralph loop under Strict", f"One test through the shipped binary, with the stand-in for Muse Code doing the work and the stand-in for Claude Code advising ({src('tests/driven_agents.rs')})"],
    ["2.1.1: an agent that advises and reads is heard, and what it read is said; one correction; a second misuse fails and is not asked a third time, for an agent and for a model; a refused call; stopping a consultation stops a reading agent; an advisor that only explores; what is and is not reading, with Windows paths", f"8 unit tests in {src('src/advisor.rs')} and 2 in {src('src/advisor_runtime.rs')}"],
    ["2.1.1: each of the eleven agents as the advisor reads a file of the project before it answers; an advisor that changes a file is corrected and the user is told", f"Two tests through the shipped binary ({src('tests/driven_agents.rs')}): <code>every_agent_as_the_advisor_may_read_the_project_before_it_answers</code> and <code>an_advisor_that_changes_a_file_is_corrected_and_the_user_is_told</code>"],
    ["2.1.1: what a command is, what is the project's and what is counted. A hash or a copy is not a check; a Windows path keeps its separators; a test run logged under ignored build output is the evidence; nothing is written by sending output nowhere; a check followed by other commands has not reported its exit; PowerShell statements are read as what they are; a process started and not waited for has no result; Windows and WSL name the same project files; being refused is not being sent back; waiting for a check that is still running uses no send-backs; only what is known to read is called reading", f"11 unit tests in {src('src/advisor_policy.rs')}"],
    ["2.1.1: a review rests on the tests and not on a listing of hashes, with the PowerShell lines of the session that showed the defect; an agent's own refused requests do not use up its send-backs; output a running test keeps writing does not move the fingerprint; git says whether what a command wrote is the project's", f"4 tests in {src('src/advisor_runtime.rs')}, with real git"],
    ["2.1.1: a Ralph loop goes on while a running test keeps writing ignored build output", f"One test through the shipped binary ({src('tests/driven_agents.rs')}, <code>a_loop_goes_on_while_a_running_test_keeps_writing_ignored_build_output</code>): the stand-in for Muse Code in a loop under Strict with the stand-in for Claude Code advising, in a git repository that ignores <code>build/</code>, while a real process ({src('tests/agents/programs/output_writer.py')}) appends to a log, rewrites a result and adds files under <code>build/</code> every 20 ms from the first turn until after the run ends. The agent's four own requests are refused and cost nothing, it is sent back once, reruns the tests and is reviewed, and the loop completes at iteration 2"],
    ["2.2.0: independent arbitration verdicts, genuine vs. false disagreement, fail-closed security boundaries, unsafe read-only agent refusal, cancellation, restart durability, Ralph continuation, and 105-iteration overnight stress", f"Unit, policy, UI, bridge, and stress tests in {src('src/advisor.rs')}, {src('src/advisor_policy.rs')}, {src('src/advisor_runtime.rs')}, {src('src/advisor_ui.rs')}, {src('src/agents.rs')}"],
    ["2.2.0: combined 16-step GoshDOS end-to-end arbitration + compaction + allowance + `-continue` restart, plus native HTTP arbitration + rate-limit headers", f"Two full-binary end-to-end tests in {src('tests/driven_agents.rs')} (<code>goshdos_end_to_end_arbitration_ralph_compaction_and_resume</code> and <code>native_models_end_to_end_arbitration_and_ralph_completion</code>) plus a 60+ minute real-time soak of the compiled 2.2.0 binary against stand-ins"],
    ["The same through the binary, fullscreen and line mode; nothing of the proposal in the first step of a two-step review", "By hand and by <code>advisor-eval.py --mock</code>, checked on the wire"],
    ["Expired logins, rate limits, outages, timeouts, malformed replies", "Simulated provider responses"],
    ["<strong>In real use</strong>", "Muse Code doing the work, with full permissions, and Claude Code (Opus) advising through its own sign-in, on Windows in PowerShell, under the Strict policy in a Ralph loop, on a real project (GoshDOS). The 2.2.0 arbitration and allowance suites use scripted stand-ins and local mock servers"],
], "wrapcode")}
<p>Each test added in 2.1.1 failed on 2.1.0 before the fix, for the reason it names.</p>
<h4>What it costs</h4>
<p>{src('scripts/advisor-eval.py')} runs one task three ways and records requests, time, tokens where reported, the task's own tests and acceptance checks the model never saw. Against the scripted gateway: 3 primary requests with the advisor off; 6 primary and 2 advisor requests with Balanced; 6 primary and 4 advisor requests with independent review. The request counts are real. The script's advisor knows the answer, so its better acceptance score (6 of 6 against 1 of 6) shows the workflow working, not that advice helps. Run it with <code>--primary</code> and <code>--advisor</code> on your own accounts to measure that.</p>
<h4>Limits</h4>
<ul>
<li>Shell commands are classified by pattern; a script that deletes or publishes in a way the patterns do not know is not caught. The gate is a tripwire, not a sandbox.</li>
<li>The primary model can still write its solution into a field meant for evidence, and the first step would then see it.</li>
<li>A justification for setting advice aside is checked for existence, not for merit.</li>
<li>Any change to the code makes every earlier check stale; GoshCoder does not know which test covers which file. Outside a git repository, changes made by other programs are not noticed.</li>
<li>What is a change to the code is told from the path and, for build output, from git: its ignore rules and, since 2.1.1, what the project tracks (<a href="#advisor-evidence-freshness">Evidence freshness</a>). Code a project keeps under an ignored directory with a build-output name (<code>build/</code>, <code>out/</code>) is not counted. Not every stale situation is detected.</li>
<li>A program GoshCoder does not know is still followed as a check; that is what lets <code>.\\run-guest-tests.ps1</code> count. The advisor is shown every check by name with whether it is current, and judges.</li>
<li>The risk gate knows <code>rm -rf</code> and does not yet know PowerShell's <code>Remove-Item -Recurse</code>.</li>
<li>A check a coding agent left running counts only when its end is confirmed, and only Muse Code's are followed to their end (see <a href="#agents">Coding agents</a>).</li>
<li>Since 2.2.0, consultation/arbitration budgets, unresolved standoff state, arbitration history, and Ralph held completion claims persist across closing and reopening a session (<code>-continue</code> / <code>/resume</code>).</li>
<li>External coding agents without enforceable read-only interfaces (<code>antigravity</code>, <code>kiro-cli</code>, <code>opencode-cli</code>) are refused as arbitrators.</li>
</ul>
""", audience="user developer", topic="extensions coverage", status="runtime"))

    u.append(unit("auto-mode", "Intelligent Auto Mode (TypeSafe Jev)", f"""
<p><strong>GoshCoder Auto Mode</strong> (introduced in <strong>2.3.0</strong>, audited in <strong>2.3.1</strong>, hardened in <strong>2.3.2</strong>, elevated for non-blocking live observability and autonomous hardening in <strong>2.3.3</strong>, enhanced in <strong>2.3.4</strong> with compact <strong>Provider Usage</strong> visibility, <strong>model-first</strong> coding-agent identity resolution, <strong>safe in-mission profile reassignment</strong>, <strong>anti-audit-loop scheduling</strong>, and <strong>configurable rate-limit recovery</strong>, hardened in <strong>2.3.5</strong> with <strong>deterministic lifecycle progression</strong>, unified external MCP relay reconciliation, audit-specific advisor approval association, durable exactly-once stage dispatch, and non-repeating resume recovery, and completed for production runtime integration in <strong>2.3.6</strong> with <strong>atomic lifecycle/profile transitions</strong>, profile/phase compatibility enforcement, safe-boundary profile override semantics, selective native Windows Codex MCP relay authorization, per-profile advisor timeout/substitution isolation, Full Auto session restoration, and accurate activity/tool/Ralph sidebar reporting; <strong>disabled / Manual by default</strong>) orchestrates the full software engineering lifecycle using the actual <strong>TypeSafe Jev</strong> structured decision model ({src('src/decision.rs')}, {src('src/auto_config.rs')}, {src('src/summarizer.rs')}, {src('src/auto_lifecycle.rs')}, {src('src/auto_runtime.rs')}, {src('src/auto_ui.rs')}, {src('src/activity.rs')}, {src('src/provider_usage.rs')}, {src('src/background.rs')}). When Manual Mode is active, Auto Mode makes zero Jev API calls and keeps no orchestration loop active.</p>
<h4>Separation of responsibilities</h4>
<ul>
<li><strong>TypeSafe Jev classifies and recommends:</strong> sends compact redacted state (including authoritative open/blocking audit findings and active background jobs) and batched structured questions (<code>choice</code>, <code>score</code>, <code>noul</code>) to <code>POST https://api.typesafe.ai/v1/systemone</code> or OpenRouter <code>POST /api/alpha/decisions</code> (<code>~typesafe/jev-latest</code>) / <code>/api/v1/systemone</code>. <code>typesafe/jev-router</code> is explicitly rejected, duplicate JSON keys and unexpected IDs are refused, and optional long-context beta uses <code>TypeSafe-Danger-Zone-Long-Context: true</code>.</li>
<li><strong>Rust enforces deterministic policy, confidence &amp; deterministic hardening completion (2.3.3):</strong> {src('src/auto_lifecycle.rs')} validates every Jev output against allowed transitions in the 16-state lifecycle machine, validated structured audit results, configured profiles, rubric rules, provider-specific catalog thinking capabilities, pinned auth/billing, eight independent budgets plus per-profile and per-model budgets, unresolved advisory objections, fresh verification checks, and active background workloads. Strict <code>&lt;</code> vs <code>&gt;=</code> boundaries apply on <code>confidenceThreshold</code> and <code>highImpactConfidenceThreshold</code> for discretionary routing; missing confidence is always represented as <code>unavailable</code> (never fabricated as <code>0%</code>), and deterministic policy decisions are never mislabeled as <code>jev-validated</code>. Crucially, once every mandatory hardening acceptance criterion is satisfied (<code>0</code> open blocking findings, structured <code>resolve_audit_findings</code> submitted, fresh reliable passing verification, <code>0</code> running/unconfirmed background jobs, required advisor <code>proceed</code>, valid authorized in-budget return profile), deterministic policy completes hardening and activates the configured return profile automatically: even if Jev returns low confidence (e.g. <code>52% / 85%</code>), malformed JSON, timeout, or HTTP 503.</li>
<li><strong>Autonomous phase continuation independent of Ralph (2.3.3):</strong> Ralph is intentionally suspended during audit and hardening phases without disabling autonomous progression. Retaining <code>Hardening</code> on a low-confidence checkpoint (such as <code>57% / 70%</code>) no longer drops silently to <code>Ready</code>: {src('src/auto_runtime.rs')} drives bounded autonomous hardening continuation (<code>maxHardeningContinuationTurns</code>, default <code>32</code>), waits for running background verification jobs and wakes on completion, and enters an explicit actionable <code>Paused</code> state after 3 consecutive stagnant turns or upon budget/limit exhaustion.</li>
<li><strong>Atomic lifecycle/profile transitions, Codex MCP relay authorization &amp; runtime integration (2.3.6):</strong> Lifecycle transitions that require a different engineering profile (such as Independent Audit Stage 2 → Hardening or Hardening → Sustained) now commit the target phase, effective profile, executor/advisor/arbitrator bindings, reasoning levels, permission boundary, and fresh external coding-agent session atomically before dispatching work. Explicit profile/phase compatibility checks (respecting compatible custom profiles by role/capabilities/policy) reject incompatible pairings (such as Hardening executing under an Audit profile) and reconcile mismatched 2.3.5 sessions safely without repeating completed audits or discarding valid approvals (<a href="#ts-auto-235-hardening-mismatch">2.3.5 Hardening/audit mismatch recovery</a>). Profile overrides (<code>/auto override &lt;profile&gt;</code>) explicitly distinguish requested, pending, validated, applied, and rejected states, apply cleanly at the next safe execution boundary, and cannot corrupt mandatory lifecycle transitions. For native Windows Codex CLI (<code>codex.exe</code>), GoshCoder sets read-only MCP tool annotations and selective per-tool <code>mcp_servers.goshcoder.tools.&lt;name&gt;.approval_mode = "approve"</code> on the trusted GoshCoder orchestration relay while keeping the repository sandbox strictly <code>readOnly</code> (preserving the structured fenced JSON fallback + host-managed mandatory review whenever MCP calls are unavailable). Per-profile advisor timeout/retry/substitution overrides rebase cleanly on <code>advisor.json</code> without leaking across profiles, enforce a 60-second unavailable-advisor loop cooldown, distinguish discretionary consultations from mandatory approval gates (never interpreting timeout as <code>proceed</code> or lifting a feature freeze), and enforce self-review and self-arbitration bans on explicitly authorized substitute advisors. Resuming an active Full Auto mission restores Full Auto even when the global default is Assisted Auto (while preserving explicit <code>-auto=manual</code>); consumed/rejected approvals immediately clear the bottom activity bar; external tool calls correlate cleanly across parallel >56-char IDs and compaction without sticking at <code>running…</code>; Ralph sidebar cards reflect authoritative <code>Active</code> / <code>Suspended · iter N/M</code> / <code>Not created</code> / <code>Disabled</code> / <code>Damaged</code> states; and deterministic/override decisions render <code>policy</code> / <code>override</code> instead of <code>0%</code> or synthetic <code>100%</code>.</li>
<li><strong>Deterministic lifecycle progression, unified MCP relay reconciliation &amp; audit-specific advisor association (2.3.5):</strong> All execution surfaces: native model tools, external coding-agent MCP relays (Codex CLI, Claude Code, Muse Code, ACP), fenced JSON fallbacks, manual <code>/auto audit submit</code>, <code>/auto resume</code>, <code>goshcoder auto resume</code>, <code>goshcoder -continue</code> startup recovery, <code>/auto approve</code>, <code>/auto profile reapply --resume</code>, and background verification completions: converge on a single authoritative <code>reconcile_lifecycle</code> engine tracking 11 explicit <code>StageLifecycleState</code> values. Discretionary Jev retention (such as 94% <code>independent-audit-stage-1</code>), low confidence, timeouts, malformed output, or HTTP 429/503 can never stall a completed Stage 1 audit, block a validated Stage 2 blocking audit from entering Hardening, or veto verified Hardening completion. Mandatory audit approvals (<code>AdvisorAuditApproval</code>) are bound to <code>(auditId, stage, resultRevision, contentHash, reviewPurpose)</code> so unrelated general <code>proceed</code> verdicts never satisfy audit review, revised submissions invalidate prior approvals, matching approvals are reused without redundant consultations, durable <code>PendingStageDispatch</code> prevents duplicate dispatches across crashes/restarts, Stage 1 withholds prior auditor conclusions while external agents with official read-only enforcement run read-only with GoshCoder relay tools attached, and <code>RalphLifecycleStatus</code> restores preserved iterations or activates iteration 1 cleanly on return to <code>sustained</code> (<a href="#ts-auto-234-stage1-recovery">2.3.4 completed Stage 1 recovery</a>).</li>
<li><strong>Safe in-mission profile reassignment &amp; configurable rate-limit recovery (2.3.4):</strong> GoshCoder detects configured-vs-effective runtime profile drift in both the live TUI and external read-only <code>goshcoder auto status</code>. Run <code>/auto profile reapply [--resume]</code> (or CLI <code>goshcoder auto profile reapply [--resume]</code>) to validate provider, model, reasoning, auth, and binary before switching: preserving budgets, findings, consultations, Git state, and Ralph iterations with zero silent fallback to the previous provider or metered API. Replacing an interrupted auditor archives incomplete evidence and opens a fresh isolated Stage 1 session without double-counting unique audits. Resuming active missions with <code>-continue</code> / <code>-resume</code> automatically restores active Auto Mode (unless <code>-auto=manual</code> is passed), and configurable <code>rateLimitRecovery</code> handles temporary HTTP <code>429</code> rate limits with bounded exponential backoff, <code>Retry-After</code> support, live countdowns, <code>Esc</code> cancellation, and same-provider continuation (<a href="#ts-auto-profile-drift">Profile drift during active mission</a>).</li>
<li><strong>Anti-audit-loop scheduling &amp; Ralph resumption (2.3.4):</strong> On both clean audit completion and hardening completion, GoshCoder resets periodic audit timers, Ralph iteration checkpoints, development turn counters, and baseline Git commit while keeping configurable thresholds (such as <code>15</code> Ralph iterations and <code>180</code> minutes). Unique audit cycles (<code>auditsInTask</code>) are counted separately from retries/restarts (<code>auditAttemptsInTask</code>, <code>auditRestartsInTask</code>), milestone and release-readiness triggers are deduplicated by commit/key, docs-only/routine commits and unchanged codebases are ignored, configurable minimum development cooldowns (<code>minDevelopmentTurnsBetweenAudits</code> default <code>4</code>, <code>minDevelopmentMinutesBetweenAudits</code> default <code>30</code>) prevent rapid back-to-back routine audits (with critical-finding and explicit-request exceptions), paused Ralph loops resume reliably at their preserved iteration, and <code>NextAuditSchedule</code> reports the next scheduled audit, its trigger conditions, and previous audit reason.</li>
<li><strong>Independent inexpensive summarizer:</strong> {src('src/summarizer.rs')} produces schema-validated <code>HandoverV1</code> narratives using a separately configured generative model with <strong>zero tools</strong> (<code>tools: []</code>), 128 KiB raw response cap, secret redaction on inputs and outputs, tag-breakout neutralization, strict 12-key schema validation, and contradiction checks against Rust's verbatim <code>AuthoritativeState</code>.</li>
<li><strong>Existing runtimes reused &amp; complete advisor feedback (2.3.3):</strong> Auto Mode drives the existing executors (native APIs and all 11 official coding-agent bridges with validated provider-specific thinking effort such as Muse <code>max</code>, Codex/Gemini Neon <code>xhigh</code>, and Claude Opus <code>high</code>), <a href="#advisor">Advisor</a> (delivering the <strong>complete actionable advisor feedback</strong>, stable consultation ID, and submission revision to the executor with phase-specific audit vs. hardening prompts and consistent <code>maxRevisionRounds</code> bounds across all review pathways), <a href="#arbitrator">Independent Arbitrator</a> (invoked only on genuine technical deadlock, never for missing evidence or provider outages, and barring self-arbitration <code>SubstituteAdvisorConflict</code>), and <a href="#ralph">Ralph</a> loops (preserving exact <code>maxIterations</code> and resuming the single suspended/paused mission loop only after audit/hardening passes).</li>
</ul>
<h4>Model-first Engineering Team sidebar, Provider Usage &amp; non-blocking TUI (2.3.3 / 2.3.4)</h4>
<ul>
<li><strong>Non-blocking event loop &amp; 25-state activity taxonomy:</strong> pre-turn Jev calls, advisor consultations, arbitrations, summarizations, context rotations, provider usage refreshes, and background job waits execute off the UI thread while maintaining live elapsed timers, accurate last-event timestamps, retry/rate-limit countdowns, and responsive <code>Esc</code> cancellation. {src('src/activity.rs')} tracks 25 explicit states so inactive or standby components never appear busy and waiting states never claim <code>Responding</code> before output arrives.</li>
<li><strong>Model-first <code>GOSHCODER: ENGINEERING TEAM</code> sidebar &amp; compact <code>PROVIDER USAGE</code> (2.3.4):</strong> continuously displays all 8 roles across 80×24 to 200×60 terminals while elevating the resolved AI model name above its coding-agent delivery subtitle (e.g. <strong>Astra 6.3</strong> over <code>Codex CLI · ChatGPT subscription</code>, <strong>Opus 5.5</strong> over <code>Claude Code · Subscription</code>, <strong>Wonder Full 1.0</strong> over <code>Muse Code · Subscription</code>) and appending a compact <code>PROVIDER USAGE</code> section strictly in available vertical space beneath Lifecycle without ever displacing an Engineering Team role (<a href="#agents-usage">Provider Usage &amp; model identity</a>). Press <kbd>F2</kbd> (<kbd>Alt</kbd>+<kbd>E</kbd>) for Expanded details, <kbd>F3</kbd> (<kbd>Alt</kbd>+<kbd>S</kbd>) to focus/scroll/fold sections, or <kbd>F4</kbd> (<kbd>Alt</kbd>+<kbd>T</kbd>) on narrow (&lt;96-column) terminals for the full overlay. The same controls are available via <code>/sidebar</code>.</li>
<li><strong>Truthful external CLI status &amp; separated accounting:</strong> live interactive sessions atomically publish PID-verified snapshots (<code>live-&lt;hash&gt;.json</code>) so external <code>goshcoder auto status</code> reports <code>Status source: LIVE session</code> (or <code>PERSISTED workspace state</code> with configured-vs-persisted drift detection and resolved coding-agent model identities when no live session is running) without mutating or pausing persisted state. Multi-tool executor spend is summed across all tool-call rounds and aggregated per model across all 5 roles without double-counting across rotations or restarts.</li>
</ul>
<h4>Operating modes &amp; commands</h4>
<p>Switch modes anytime with <code>/auto off</code> (<strong>Manual</strong>), <code>/auto on</code> / <code>/auto assisted</code> (<strong>Assisted Auto</strong>: stages transitions for <code>/auto approve</code> / <code>/auto reject</code>), or <code>/auto full</code> (<strong>Full Auto</strong>: applies permitted transitions automatically within policy and budgets). Open the 4-tab interactive TUI panel (<code>Settings</code>, <code>Profiles</code>, <code>Rubric</code>, <code>History</code>) with <code>/auto</code>, or run <code>/auto status</code>, <code>/auto profile reapply [--resume]</code>, <code>/auto reload-profile</code>, <code>/auto resume --reapply-profile</code>, <code>/auto history [n]</code>, <code>/auto explain [id]</code>, <code>/auto test [prompt]</code>, <code>/auto shadow [n]</code>, <code>/auto pause</code>, <code>/auto resume</code>, <code>/auto audit [status|recover|submit &lt;file.json&gt;]</code>, <code>/auto override &lt;profile|phase:X|clear&gt;</code>, <code>/auto profiles export [path]</code> / <code>import &lt;path&gt;</code>, <code>/auto set</code> / <code>/auto unset</code>, <code>/auto reset [state|config]</code>, and <code>goshcoder auto ...</code> from the CLI.</p>
<h4>Mandatory audit-result contract, deterministic hardening &amp; session recovery</h4>
<ul>
<li><strong>Three context strategies:</strong> <code>continue</code>, <code>compact</code> (via the cheap tool-less summarizer), and <code>fresh_session</code> (non-destructively archives the old <code>.jsonl</code> session, opens a fresh session seeded with <code>HandoverV1</code>, transfers Ralph loop ownership preserving exact iterations, and updates live session/header/sidebar labels). Active context occupancy drives automatic rotation with hysteresis and cooldowns: never cumulative processed token counts.</li>
<li><strong>Mandatory structured audit contract &amp; advisor review ordering:</strong> periodic or initial audits open a fresh session where Stage 1 withholds prior executor conclusions before Stage 2 restores prior handover context out-of-band and requires a validated structured submission via <code>submit_audit_result</code> (or fenced <code>goshcoder-audit-result-v1</code> JSON, also supported directly in Stage 1 for single-stage audits) covering all 9 <code>AuditCompletionStatus</code> states. Empty findings never imply a clean audit; prose-only or malformed output runs up to 2 bounded clarification turns and pauses safely preserving the original narrative. Mandatory audit-phase advisor review runs <em>before</em> exiting the audit phase (a <code>revise</code> verdict resets ingestion and delivers the complete actionable objections for re-review within <code>maxRevisionRounds</code>). Confirmed blocking defects deterministically enter feature-freeze <code>Hardening</code> regardless of Jev confidence and require <code>resolve_audit_findings</code> plus fresh reliable passing verification and zero pending background jobs before deterministic return to sustained development and Ralph resumption.</li>
<li><strong>13-stage transactional switching &amp; 2.3.1 / 2.3.2 / 2.3.3 recovery:</strong> serialized by an exclusive lock with a persisted write-ahead journal (<code>~/.goshcoder/agent/auto/state-*.json</code>) so failed destination initializations roll back cleanly and SIGTERM/crashes recover deterministically on <code>-continue</code> with findings and background jobs reconciled. Legacy <code>2.3.1</code> unvalidated audit transitions recover via <code>goshcoder auto audit recover</code>; <code>2.3.2</code> verified hardening pauses recover via <code>/auto resume</code> (<a href="#ts-auto-232-paused-low-conf">2.3.2 paused-low-confidence recovery</a>); and paused sessions with updated global profiles (such as GoshDOS Neon → Codex Astra) transition safely via <code>goshcoder auto profile reapply --resume</code> (<a href="#ts-auto-profile-drift">Profile drift recovery</a>).</li>
</ul>
<div class="callout warn"><p><strong>Security &amp; trust boundaries.</strong> Project overrides in <code>.goshcoder/auto.json</code> load only after <code>/trust</code> (deep-merged without discarding global nested keys). HTTP redirects on Jev endpoints are refused so bearer tokens cannot leak. Fallback profiles are cycle-checked and never switch subscription/agent-login billing to metered API keys unless <code>allowBillingChangeOnFallback</code> is explicitly enabled. Shadow evaluation refuses sending historical turns to external endpoints unless <code>decision.allowShadowExternal</code> is explicitly enabled.</p></div>
<p>Step-by-step setup, validated PowerShell setup script, GoshDOS Neon → Astra reassignment commands, 2.3.1 &amp; 2.3.2 recovery steps, Tiered AI Engineering guide, live-provider acceptance checklist, and GoshDOS readiness: <a href="{REPO_ROOT}docs/auto-mode-guide.md">Practical Auto Mode User Guide</a>; diagrams and worked examples: <a href="{REPO_ROOT}docs/guide.md#intelligent-auto-mode-typesafe-jev">User Guide</a>; complete configuration schema and verification notes: <a href="{REPO_ROOT}docs/reference.md#intelligent-auto-mode-typesafe-jev">Reference</a>.</p>
""", audience="user developer", topic="extensions coverage", status="runtime"))

    u.append(unit("mcp", "MCP servers", f"""
<p>GoshCoder can use Model Context Protocol servers you set up. Their tools are offered to GoshCoder's own models as <code>mcp__&lt;server&gt;__&lt;tool&gt;</code>, and the same servers are handed to a <a href="#agents">coding agent</a> GoshCoder runs. Tools are the whole of it: resources, prompts, sampling, sign-in flows and the older SSE transport are not supported.</p>
<ol class="steps">
<li><strong>Add one:</strong> <code>goshcoder mcp add files -- npx -y @modelcontextprotocol/server-filesystem .</code> for a program, or <code>goshcoder mcp add docs --url https://example.com/mcp --header 'Authorization: Bearer ${{DOCS_TOKEN}}'</code> for a remote one. They are written to <code>mcp.json</code> in the agent directory, in the <code>mcpServers</code> shape other tools use, readable only by you.</li>
<li><strong>Check:</strong> <code>goshcoder mcp list</code>, or <code>/mcp</code> in a session, which shows each server's state and tools. <code>/mcp reconnect</code> reads the file again.</li>
<li><strong>Work as usual.</strong> The first request waits for servers that are still starting, for a bounded time, and says which it went on without.</li>
</ol>
<ul>
<li><code>${{VAR}}</code> in a command, argument, <code>env</code> value, URL or header is filled in from the environment; an unset variable stops that server, and it is said which.</li>
<li>A project's <code>.mcp.json</code> is read only after <code>/trust</code>: a server is a program a repository chose to run. Untrusted, the file is not opened.</li>
<li>With no server set up there is no thread and no process. <code>-tools=false</code> means no MCP tools, and none are offered or run while a plan is being made.</li>
<li>Only the names of <code>env</code> variables and headers are ever shown, never their values.</li>
</ul>
<p>The automated suite tests this against a stand-in server and an HTTP server inside the tests ({src('tests/mcp')}).</p>
<p>Keys, limits and everything else: <a href="{REPO_ROOT}docs/reference.md#mcp-servers">reference</a>.</p>
""", audience="user developer", topic="extensions", status="source"))

    u.append(unit("agents", "Coding agents GoshCoder runs for you", f"""
<p>A subscription is used inside the vendor's own coding agent; some plans work nowhere else, and since 2.0.0 GoshCoder signs in to none itself. If you have that agent installed and signed in, GoshCoder can run it for you and show its work here, with GoshCoder's sessions, commands and advisor around it. The agent does the work, with its own tools, its own permission rules and sandbox, and its own sign-in. GoshCoder sends your messages, shows what the agent says and does, puts its questions to you and passes your answers back.</p>
{table(["Provider", "Agent", "Program", "How GoshCoder drives it"], [
    ["<code>muse-code</code>", "Meta's Muse Code", "<code>muse</code>", "<code>muse serve</code>, its session protocol"],
    ["<code>antigravity</code>", "Google's Antigravity", "<code>agy</code>", "<code>agy acp</code>, the Agent Client Protocol"],
    ["<code>codex-cli</code>", "OpenAI's Codex", "<code>codex</code>", "<code>codex app-server</code>"],
    ["<code>claude-code</code>", "Anthropic's Claude Code", "<code>claude</code>", "<code>claude -p</code> with JSON on its standard streams"],
    ["<code>copilot-cli</code>", "GitHub Copilot CLI", "<code>copilot</code>", "<code>copilot --acp</code>, the Agent Client Protocol"],
    ["<code>kiro-cli</code>", "AWS's Kiro", "<code>kiro-cli</code>", "<code>kiro-cli acp</code>, the Agent Client Protocol"],
    ["<code>kimi-cli</code>", "Moonshot AI's Kimi Code CLI", "<code>kimi</code>", "<code>kimi acp</code>, the Agent Client Protocol"],
    ["<code>mistral-vibe</code>", "Mistral Vibe", "<code>vibe-acp</code>", "<code>vibe-acp</code>, the Agent Client Protocol"],
    ["<code>opencode-cli</code>", "OpenCode", "<code>opencode</code>", "<code>opencode acp</code>, the Agent Client Protocol"],
    ["<code>grok-build</code>", "xAI's Grok Build", "<code>grok</code>", "<code>grok agent stdio</code>, the Agent Client Protocol"],
    ["<code>devin-cli</code>", "Cognition's Devin (the Devin CLI)", "<code>devin</code>", "<code>devin acp</code>, the Agent Client Protocol"],
])}
<p>The last five came with 1.3.0. This is how every subscription is used: a ChatGPT plan through Codex, GitHub Copilot through Copilot CLI, Claude through Claude Code, Grok (SuperGrok, X Premium+) through Grok Build, Kimi Code through Kimi Code CLI, Muse Code through Muse Code. 1.3.0 and 2.0.0 <a href="#removed-logins">removed the logins</a> that signed in to those plans from GoshCoder itself. (The rest of this unit describes the agents as of 1.3.0, except <em>Commands left running in the background</em>, <em>Ralph loops</em> and <em>With the advisor</em>, which are as of 2.1.0, with what 2.1.1 corrected for an agent that advises and for commands started and not waited for.)</p>
<p><strong>Looked at and not added.</strong> <em>ZCode</em> is a desktop application with no interface another program can drive; a Z.ai GLM Coding Plan is for the tools Z.ai lists, and can be used here by running Claude Code or OpenCode configured for it. <em>Cursor's command-line agent</em>: its documentation now redirects to Grok Build, which combines the two programs, and its older protocol flow asks the client to call <code>authenticate</code>, which GoshCoder never does.</p>
<ol class="steps">
<li><strong>Install the agent and sign in to it</strong> in a terminal: <code>muse</code>, <code>agy</code>, <code>codex</code> or <code>claude</code> once; <code>copilot login</code>; <code>kiro-cli login</code>; <code>kimi login</code>; <code>vibe --setup</code>; <code>opencode auth login</code>; <code>grok login</code>; <code>devin auth login</code>. GoshCoder has no login for it and stores no key for it.</li>
<li><strong>Check:</strong> <code>goshcoder providers</code> shows the agent as installed and says who pays.</li>
<li><strong>Choose one of its models:</strong> <code>/model</code>, or <code>goshcoder -m claude-code/default</code>. <code>default</code> is whatever the agent is set up to use; the agent's other models appear after its first session.</li>
<li><strong>Work as usual.</strong></li>
</ol>
{fig("agents-approval", "An agent asked a question, was answered, and now asks before changing a file. The choices are the agent's own. (The agent here is a stand-in for Claude Code written from its documentation; see below.)", "Transcript of a session on claude-code/sonnet: a bash card, a question with its answer, then a notice Change this file? with a diff of hello.txt, and a prompt offering Allow and Deny with a hint that typing declines with a note.")}
<h4>When the agent asks</h4>
<ul>
<li>A step the agent wants permission for, or a question it has, appears as a prompt. Choose, or where the hint says so type your own words: for a permission that declines with your note for the model.</li>
<li><strong>Nothing waits for an answer that cannot come.</strong> <code>goshcoder run</code> declines and says so; <code>Esc</code> declines; stopping the turn withdraws what is open. GoshCoder never answers for you.</li>
<li><strong>What the agent may do is set in the agent.</strong> Its own rules and sandbox decide what it asks about. GoshCoder's switches for its own tools (<code>-tools=false</code>, workspace confinement, the advisor's holds before a step) do not reach inside an agent's turn.</li>
<li><strong>“Ask” is the agent as it ordinarily runs</strong>, and the agents differ. Kimi Code CLI, Grok Build and Devin are documented to ask before edits and commands; Mistral Vibe starts in a policy that approves file edits itself and asks for shell commands. <strong>OpenCode allows everything by default</strong> and asks only where your own OpenCode permissions say so, so GoshCoder cannot make it ask: set its permissions in OpenCode.</li>
</ul>
<h4>Models and thinking</h4>
<p><code>/model</code> and the thinking level are passed on to the agent in the way it takes them, and changing the model mid-conversation continues the agent's session under the new one. An agent knows its own models, so any name can be given, listed or not: <code>-m claude-code/opus[1m]</code>, <code>/model codex-cli/&lt;a model Codex has&gt;</code>. A name the agent does not know is the agent's to refuse. Devin's options for model and thinking effort are not documented by id; GoshCoder finds them by what the session lists, and a level it cannot place is left as the agent has it.</p>
<h4>Pictures</h4>
<p>Write <code>@</code> before a picture's path to send it with your message: <code>look at @shot.png</code>, <code>@"my shot.png"</code>, <code>@~/Pictures/a.jpg</code>. Dragging a picture onto the terminal pastes its path, and a paste that is only pictures' paths becomes such mentions. PNG, JPEG, GIF and WebP are taken, told by the file's first bytes; up to ten a message, 5 MB each. Each agent gets the picture in its own form. An agent that does not say it takes pictures over the Agent Client Protocol (Grok Build does not) is told a picture was left out, and so are you. This is not only for agents: any model that takes pictures gets them the same way, and one that does not stops the message with your text back in the editor. Only what you typed is read for pictures, never a template's text or a model's.</p>
<h4>Planning</h4>
<p><a href="#planner">Planner</a> works with an agent. While a plan is being made the agent's session is read-only and it answers with the plan; GoshCoder saves that as <code>PLAN.md</code> (never over a file of yours) and opens the usual review. Approve, and the agent is told to carry it out and marks steps with <code>[DONE:n]</code>; ask for changes, and it answers with the plan again. If the <a href="#advisor">advisor</a>'s policy has it see plans first, it sees the agent's before you do.</p>
{table(["Agent", "What holds it to reading while it plans or advises"], [
    ["Claude Code", "Only its reading tools are offered, and connected tools are refused"],
    ["Codex", "Its read-only sandbox"],
    ["Muse Code", "Its Read-only profile, with anything unmatched denied"],
    ["Copilot CLI", "A run of its own started with the shell and writing tools denied"],
    ["Kimi Code CLI", "Its <code>plan</code> mode, and its own asking before edits and commands, with every request declined"],
    ["Mistral Vibe", "Its <code>ask</code> policy, in which it asks before every tool: a request to read or to search is allowed once, every other is declined. It has no planning mode"],
    ["Grok Build", "Its ask or plan mode where the session lists one (its documentation lists none over this interface); otherwise its own asking before changes, with every request declined"],
    ["Devin", "Its Plan mode, and outside it its asking before writes and commands, with every request declined"],
    ["Antigravity, Kiro", "<strong>Nothing from outside.</strong> A planning mode is chosen when the agent lists one, requests are declined and it is told to change nothing, but both let the agent write in the workspace without asking. GoshCoder says so once when one of them plans in a session that lists no planning mode."],
    ["OpenCode", "<strong>Nothing from outside, for the shell.</strong> Its <code>plan</code> mode is chosen, which keeps it from editing, but that mode leaves shell commands to OpenCode's own permissions, which allow them by default. No line is printed about it, because it does list a mode for reading."],
])}
<h4>Context and compaction</h4>
<p>An agent keeps its own context and compacts it itself, so GoshCoder's automatic compaction is off for an agent. <code>/compact</code> asks the agent to compact and the conversation goes on in the same agent session. Claude Code, Muse Code and Codex can be asked directly; Copilot CLI, Kimi Code CLI, Mistral Vibe, OpenCode, Grok Build and Devin once they have listed their <code>/compact</code> command; Antigravity and Kiro cannot, and you are told. Since 2.2.0, active <strong>context occupancy</strong> is kept strictly separate from cumulative <strong>session tokens</strong> and invalidated after compaction across drivers: Muse Code pushes live <code>session/contextUsage</code> (separating automatic agent-side compaction from manual <code>/compact</code>) vs. cumulative <code>session/tokenUsage.cumulative</code>; Codex separates per-turn active input (<code>last</code>) from cumulative (<code>total</code>) and invalidates on <code>contextCompaction</code>; Claude Code separates turn context from <code>result.modelUsage</code> and invalidates on <code>compact_boundary</code>; and ACP agents separate <code>usage_update</code> context from <code>PromptResponse.usage</code> and invalidate on <code>/compact</code>. Grok Build and Devin report nothing GoshCoder reads, so for them it shows the catalog's estimate.</p>
<h4>Full permissions</h4>
<p><code>-yolo</code> (or <code>-agent-permissions full</code>) at start, or <code>/permissions full</code> in a session, runs the agent in its own allow-everything mode: every tool, nothing asked first, no sandbox where the mode lifts one.</p>
{table(["Agent", "What full permissions are"], [
    ["Claude Code", "<code>bypassPermissions</code>, which is what <code>--dangerously-skip-permissions</code> sets"],
    ["Muse Code", "Its Unrestricted profile"],
    ["Codex", "Approval policy <code>never</code> with the <code>danger-full-access</code> sandbox"],
    ["Antigravity", "Started as <code>agy acp --dangerously-skip-permissions</code>, in a run of its own"],
    ["Copilot CLI", "Started as <code>copilot --acp --allow-all</code>, in a run of its own"],
    ["Kiro", "Its <code>allow-all</code> policy preset (on a Kiro too old to have presets, each request it makes is answered yes instead)"],
    ["Kimi Code CLI", "The session's <code>auto</code> mode. Not its <code>yolo</code> mode, which still asks about what it finds risky"],
    ["Mistral Vibe", "The session's <code>auto-approve</code> mode, which an administrator can turn off"],
    ["OpenCode", "Nothing to switch: it already allows everything unless your OpenCode permissions say otherwise, and what those make it ask is answered yes"],
    ["Grok Build", "Started as <code>grok agent --always-approve stdio</code>, in a run of its own"],
    ["Devin", "The session's Bypass Permissions mode, found by its name"],
])}
<p>A run started with a flag serves only full-permission work; consultations and planning never share it. With an agent, <code>goshcoder run -yolo</code> brings <code>-tools</code> with it; <code>-yolo -tools=false</code> is refused. The sidebar says <code>full permissions · allow all</code> while it is on.</p>
<p><strong>The setting.</strong> <code>/permissions</code> opens a picker with four choices: <code>ask</code> and <code>full</code> for this session, and <code>full always</code> and <code>ask always</code>, which save the choice for every session on this computer (in <code>extensions/agent-settings.json</code> in your agent directory, readable only by you). A flag at start overrides what is saved, for that run. Full permissions are off unless you turn them on: nothing in a project, a repository or the environment can, and a saved setting brings no tools with it, so <code>goshcoder run</code> still needs <code>-tools</code> or <code>-yolo</code>. An agent that refuses the mode (Claude Code does as root), or a session of Kimi Code CLI, Mistral Vibe or Devin that does not offer it, fails the turn and says so; nothing falls back to a lesser mode.</p>
<div class="callout warn"><p><strong>Use full permissions only where a mistake cannot hurt</strong>: a container, or a checkout you can throw away. What an agent reads can tell it to do things, and in this mode nothing asks you first. Planning and the advisor stay read-only whatever it is set to.</p></div>
<h4>An agent nothing is using is stopped</h4>
<p>An agent's program is often hundreds of megabytes. Since 1.3.0 an agent session that nothing has used for ten minutes, and that has no turn in hand, is put to rest: closed, with what GoshCoder knows of it kept, and the program is stopped once no session of it is in use. Your next message starts the agent again and continues its own session, sent only what is new. Before 1.3.0 the program ran until you left GoshCoder, even after you had moved to another model. A session that left a command running in the background is not put to rest (2.1.0).</p>
<h4>Commands left running in the background</h4>
<p>An agent can start a command in the background and end its turn (“the tests are running, I will report”). Until 2.1.0 such a command was recorded as finished the moment it was moved to the background, and so as a check that had passed; how it really ended was thrown away; and the agent's last words were taken as the end of its work. Since 2.3.3 GoshCoder maintains authoritative <code>BackgroundJob</code> records ({src('src/background.rs')}) with job ID, owning session/phase/executor, PID (when exposed), log path, start time, last activity, timeout, and completion/verification status:</p>
<ul>
<li><strong>Muse Code &amp; PID-tracked jobs:</strong> Muse Code reports how a background command ends, and native/shell background workloads with a known PID are watched via OS liveness polling (Unix process-group probing, Windows Win32 <code>OpenProcess</code>/<code>GetExitCodeProcess</code>) so GoshCoder wakes and resumes autonomous continuation when verification finishes without duplicating jobs. On restart, dead PIDs are reconciled as interrupted/unconfirmed rather than assumed passed.</li>
<li><strong>Stopping the wait &amp; 4-hour ceiling (2.3.3):</strong> <kbd>Esc</kbd> stops the wait cleanly (the external command keeps running unless explicitly cancelled; GoshCoder never kills unrelated user processes). A message you send ends the wait and is sent to the agent. The default wait ceiling was raised from 30 minutes to <strong>4 hours</strong> (<code>14,400 s</code>, configurable via <code>backgroundMaxWaitSeconds</code>) to support long QEMU guest tests, OS builds, and sanitizer suites. A job whose wait expires is recorded as <em>unconfirmed</em>: neither a pass nor a failure: and cannot satisfy deterministic hardening completion.</li>
<li><strong>A result is for the files as they were when the check started.</strong> A file changed while it ran makes it stale, and the review that follows is refused until the check has been run again.</li>
<li><strong>External agents without exit reporting (<code>UnmonitoredExternal</code>):</strong> Where an agent's tool launches a background task without exposing a monitored PID or structured exit notification (such as Claude Code's <code>run_in_background</code>), GoshCoder explicitly records the job as <code>UnmonitoredExternal</code> (<a href="#ts-bg-unmonitored-external">UnmonitoredExternal background job</a>), displays it in the sidebar, never assumes it passed, and refuses deterministic hardening completion until verified completion is recorded. Commands backgrounded with <code>&amp;</code>, <code>Start-Process</code> without <code>-Wait</code>, <code>Start-Job</code>, or <code>start</code> are likewise never assumed passed.</li>
</ul>
<p>Not handled: a turn Muse Code starts by itself when a background command ends; only the command's end is read. How Muse Code reports such an end is taken from the type declarations in the SDK Meta publishes.</p>
<p>Calls an agent makes together are recorded in the order the agent made them (2.1.0). Before, they were recorded in whichever order their results arrived, so a test run could be recorded after the edit it came before.</p>
<h4>Ralph loops</h4>
<p>A <a href="#ralph">Ralph loop</a> runs on a coding agent since 2.1.0: the next iteration is started for the agent when its turn ends, each iteration's work is reviewed first where the advisor's policy requires it, and the loop pauses when the agent says it is blocked or does nothing. The details are under <a href="#ralph">Ralph</a>, <em>Loops on a coding agent</em>.</p>
<h4>Who pays</h4>
<p>The agent, the way it is signed in. If a variable would make it bill something other than your plan, GoshCoder says so in <code>goshcoder providers</code>, on the <code>/login</code> row and in the first reply, and leaves it as it is:</p>
{table(["Agent", "Variables that change who pays"], [
    ["Muse Code", "<code>META_API_KEY</code>"],
    ["Claude Code", "<code>ANTHROPIC_API_KEY</code>, <code>ANTHROPIC_AUTH_TOKEN</code>, <code>CLAUDE_CODE_USE_BEDROCK</code>, <code>CLAUDE_CODE_USE_VERTEX</code>, <code>CLAUDE_CODE_USE_FOUNDRY</code>"],
    ["Copilot CLI", "<code>COPILOT_GITHUB_TOKEN</code>, <code>GH_TOKEN</code> or <code>GITHUB_TOKEN</code> (that token's GitHub account), and its <code>COPILOT_PROVIDER</code> variables (another model provider)"],
    ["Kimi Code CLI", "<code>KIMI_MODEL_API_KEY</code> (a model of your own naming, with its key) and <code>KIMI_CODE_BASE_URL</code> (another service)"],
    ["Mistral Vibe", "<code>MISTRAL_API_KEY</code>, used before the key Vibe was set up with"],
    ["Devin", "<code>WINDSURF_API_KEY</code>, whose account is used before the one signed in to"],
    ["Codex, Antigravity, Kiro, OpenCode, Grok Build", "None that GoshCoder can show. Codex uses whichever sign-in it has stored (GoshCoder says when that is an API key); OpenCode pays through whatever provider you connected in it; Grok Build uses <code>XAI_API_KEY</code> only when it is not signed in"],
])}
<p>When a plan's allowance runs out the turn fails with the agent's message; nothing is switched.</p>
<h4 id="agents-usage">Provider Usage, allowance, rate limits &amp; model identity reporting (2.2.0 / 2.3.4)</h4>
<p>GoshCoder keeps <strong>context occupancy</strong>, <strong>session tokens</strong>, <strong>subscription allowance</strong>, <strong>rate limits</strong>, <strong>metered API expenditure</strong>, <strong>configured task budget</strong>, and optional official <strong>provider key balance</strong> strictly separate. In <strong>2.3.4</strong>, the compact <code>PROVIDER USAGE</code> section sits strictly in available vertical space beneath Lifecycle without displacing any Engineering Team role, while coding-agent role cards elevate the resolved AI model name (e.g. <strong>Astra 6.3</strong> above <code>Codex CLI · ChatGPT subscription</code>, <strong>Opus 5.5</strong> above <code>Claude Code · Subscription</code>, <strong>Wonder Full 1.0</strong> above <code>Muse Code · Subscription</code>) using only official non-secret agent configuration and live protocol metadata: never hardcoding versions, scraping credentials, or making extra billable inference calls.</p>
<p>Models sharing one verified <code>(provider, auth_scope)</code> subscription account (such as Ember and Wonder Full on Muse, or Opus as Executor and Advisor on Claude) are deduplicated into one allowance block, while distinct accounts and model-specific quota pools stay strictly separate. Freshness is explicitly labeled (<code>current</code>, <code>cached</code>, <code>stale</code> with age, <code>Allowance unavailable</code>, temporary <code>rate-limited</code> distinct from exhausted subscription allowance, and exhausted task budget), and missing quota values are never rendered as <code>0%</code>.</p>
{fig("provider-usage-sidebar", "2.3.6 compact sidebar (160×50): model-first Engineering Team cards (Astra 6.3 over Codex CLI · ChatGPT subscription, Opus 5.5 over Claude Code · Subscription, Wonder Full 1.0 over Muse Code · Subscription) with accurate Ralph status above a clean PROVIDER USAGE section showing deduplicated subscription allowances with live reset countdowns, per-model OpenRouter spend, and configured $100 task budget.", "Fullscreen terminal showing GoshCoder 2.3.6 compact sidebar with Astra 6.3 Executor, Opus 5.5 Advisor, Wonder Full 1.0 Arbitrator, Jev 1.14, Haiku 5.5, Ralph, Lifecycle, and the PROVIDER USAGE section beneath Lifecycle.")}
{fig("provider-usage-expanded", "2.3.6 expanded sidebar (F2 / Alt+E): pins the compact team roster while scrolling full per-role details and the collapsible Provider Usage section with freshness status, grouped models/roles, session vs. task metered spend, and official OpenRouter key balance separated cleanly from the configured task budget.", "Fullscreen terminal showing GoshCoder 2.3.6 expanded sidebar with pinned roster and full scrollable Provider Usage breakdown including freshness, grouped subscription accounts, OpenRouter per-model spend, official key balance, and task budget.")}
{fig("usage-sidebar", "Earlier 2.2.0 sidebar for comparison: Primary Muse Code active context, session tokens, and window/weekly allowance; Advisor Claude Code Opus consultations and allowance; Arbitrator Codex standby status and 5h/7d windows.", "Fullscreen terminal showing the 2.2.0 sidebar during a completed Ralph loop.")}
{table(["Agent / Provider", "Allowance / rate limits / balance", "Official interface, model discovery &amp; polling"], [
    ["Muse Code", "<code>window</code> &amp; <code>weekly</code> % left, resets, tier", "<code>usage/read</code> &amp; <code>usage/changed</code>; model verified from <code>session/new</code> &amp; <code>session/modelChanged</code>; throttled (≥60 s) idle refresh only while open"],
    ["Codex", "<code>5h</code> &amp; <code>7d</code> % left, model-specific buckets, resets, ChatGPT plan", "<code>account/rateLimits/read</code> &amp; <code>updated</code>; model discovered from <code>$CODEX_HOME/config.toml</code> &amp; verified from <code>thread/start</code> / <code>turn/start</code> / <code>account/read</code>"],
    ["Claude Code", "Active window / 5h / 7d utilization when emitted", "Passive <code>rate_limit_event</code> frames (never spawns <code>claude -p</code> polls); aliases like <code>opus</code> resolved via <code>~/.claude/settings.json</code> &amp; verified via <code>system/init</code> / <code>result.modelUsage</code>"],
    ["ACP agents (Copilot CLI, Kimi Code CLI, Mistral Vibe, Grok Build, Devin, Antigravity, Kiro, OpenCode)", "Only if server advertises <code>agentCapabilities.quota</code>; otherwise <code>Allowance unavailable</code>", "Zero polling unless <code>agentCapabilities.quota</code> is advertised (<a href=\"#ts-allowance-unavailable\">allowance unavailable</a>); model verified via <code>session/new</code> / <code>current_model_update</code> where provided"],
    ["OpenRouter", "Per-model metered spend, HTTP rate-limit headers, optional key balance via <code>GET /api/v1/key</code>", "Off-thread bounded refresh (5-min TTL, 10-min error backoff, max 16 cached scopes); strictly separate from GoshCoder's configured task budget"],
    ["Other Native HTTP APIs", "<code>anthropic-ratelimit-*</code>, <code>x-ratelimit-*</code>, <code>retry-after</code>", "Zero extra requests; isolated per non-secret SHA-256 credential scope"],
])}
<h4>With the advisor</h4>
<p>An agent can be the <a href="#advisor">advisor</a>: its consultation is a separate session opened read-only, held to that as the table under Planning says (so not enforced for Antigravity, Kiro or OpenCode). In that session the agent may read the project with its own reading tools, and its advice is taken; you are told what it read. Until 2.1.1 a reply that came with such reading was discarded as <code>invalid-response</code>. If the agent does more than read (a write, an edit, a command that changes, builds, tests or runs something, a credential file, a file outside the project), its reply is discarded and it is asked once more to answer without tools; a second such reply fails the consultation, and a required consultation then pauses the session. Where the agent had already carried the call out, you are told to look at what it did (<a href="#advisor-agent-reads">Advisor</a>, <em>A coding agent as the advisor</em>).</p>
<p>An agent that does the work can have any advisor, and it is reached two ways. <strong>The agent asks it:</strong> an agent runs its own tools and cannot call one of GoshCoder's, so with the advisor on it is given a <code>consult_advisor</code> tool (on a small MCP server of GoshCoder's that goes with its work) and told once that it has it. All eleven agents are given it. <strong>GoshCoder asks for it:</strong> when the agent's turn ends and the policy calls for a review (under Balanced, four or more files changed), the advisor reviews what the agent reported and what GoshCoder recorded, and a <code>revise</code> is handed to the agent as its next message. If the review cannot rest on the evidence yet, because the agent's checks ran before its last change or one is still running, it is not made and costs nothing; since 2.1.0 the agent is then sent back to run its checks again and the review is asked for again when it finishes, at most three times (<a href="#advisor">Advisor</a>, <em>At the end of a turn</em>). Before, the refusal was shown as a notice and the run ended there. With a small change under Balanced nothing is reviewed; that is the policy.</p>
<h4>Your MCP servers</h4>
<p><a href="#mcp">MCP servers</a> you set up go to the agent with its work, and the agent runs them itself. All eleven take them: in the session's list of servers for the eight protocol agents, in the file Claude Code's <code>--mcp-config</code> names, as a session's configuration for Muse Code and as a thread's for Codex. Not while a plan is made, and not for a consultation. Muse Code and Codex keep the servers a session began with, so with either a plan is made in a session of its own.</p>
<div class="callout"><p><strong>How this was checked.</strong> Muse Code doing the work, with full permissions, and Claude Code (Opus) advising through its own sign-in have been run for real: on Windows in PowerShell, under the Strict policy in a <a href="#ralph">Ralph loop</a>, on a real project. The two defects fixed in 2.1.1 were found that way. The automated suite drives each of the eleven agents through a stand-in written from its vendor's documentation ({src('tests/agents')}), through the shipped binary, which shows that GoshCoder does what the documentation asks of a client.</p></div>
<div class="callout"><p><strong>The vendors' terms.</strong> Each vendor says what running its agent from another program requires; the <a href="{REPO_ROOT}docs/reference.md#the-vendors-terms">reference</a> quotes the passages. To read before relying on this: OpenAI permits Codex's app-server sign-in for local and open-source applications and never for commercial or hosted services; Anthropic's conditions for running Claude Code in a product include agreeing to its Commercial Terms, which is for whoever distributes GoshCoder; Kiro's subscription is said to cover “ACP compatible IDEs”, while GoshCoder is a terminal program speaking that protocol to <code>kiro-cli</code> itself; Copilot CLI's protocol server is in public preview; a Kimi Code subscription is “for interactive use only”, so not for <code>goshcoder run</code> in scripts; Mistral counts use through other programs toward the API usage of a plan, and <code>vibe-acp</code> passes on the name GoshCoder gives for itself; Devin's changelog leaves open whether a session opens on the sign-in <code>devin auth login</code> stored, which is the only one GoshCoder relies on; and xAI's legal pages could not be read when this was written. GoshCoder is not affiliated with any of these companies.</p></div>
<p>Sessions, stopping, messages sent while the agent works, and everything else: <a href="{REPO_ROOT}docs/reference.md#coding-agents-goshcoder-runs-for-you">reference</a>.</p>
""", audience="user developer", topic="extensions security", status="runtime"))

    u.append(unit("omniroute", "OmniRoute gateway", f"""
<p><a href="https://github.com/md-riaz/omniroute-agent-extension">OmniRoute</a> is a self-hosted OpenAI-compatible router. Point GoshCoder at it once and its models appear as <code>omni/…</code>.</p>
{code('''goshcoder omni setup      # prompts for the URL (default http://127.0.0.1:20128) and an optional key
goshcoder omni            # status: health, server, model count
goshcoder omni sync       # re-import /v1/models
goshcoder omni models [search] · omni test <model> · omni dashboard · omni config''')}
<p>The same commands work in chat as <code>/omni …</code>. Seven routing aliases (<code>auto</code>, <code>auto/coding</code>, <code>auto/fast</code>, <code>auto/cheap</code>, <code>auto/offline</code>, <code>auto/smart</code>, <code>auto/lkgp</code>) always come first. <code>OMNIROUTE_URL</code> overrides the stored server; the key lives in <code>auth.json</code> or <code>OMNIROUTE_API_KEY</code>; without a key the public placeholder is used. Settings are in <code>~/.goshcoder/agent/omniroute.json</code>.</p>
<p>A model the gateway reports with <code>tool_calling: false</code>, or one matching a glob in <code>promptToolModels</code>, goes through the prompt-emulated tool adapter; <code>promptToolModels</code>, <code>includeModels</code> and <code>excludeModels</code> live outside the synced list, so a <code>sync</code> keeps them. <code>setup [url]</code> uses a URL given as an argument.</p>
<p>This handbook's screenshots were made with OmniRoute pointed at a local test gateway.</p>
""", topic="extensions providers", status="runtime"))

    u.append(unit("aperture", "Tailscale Aperture gateway", f"""
<p><a href="https://tailscale.com/docs/features/aperture">Aperture</a> is an AI gateway on your tailnet. GoshCoder can use it three ways: a dedicated <code>aperture</code> provider with the gateway's models; a proxy that routes existing providers through it; and connector tools exposed by the gateway (MCP).</p>
{code('''goshcoder aperture onboarding        # wizard: URL + health check, capability, providers, recap
goshcoder aperture status | sync | providers | connectors
goshcoder aperture settings [<key> <value>]   # e.g. connectors.enabled enabled
goshcoder aperture pin <tool> · unpin <tool>''')}
<p>In chat: <code>/aperture …</code>, <code>/aperture:onboarding</code>, <code>/aperture:settings</code>. Configuration is in <code>~/.goshcoder/agent/extensions/aperture.json</code>, with a model cache beside it so models load offline. Connectors are off by default; the wizard asks whether to enable them, and <code>pin</code>/<code>status</code> say when pinned tools are inactive. A large connector result is paged with <code>aperture_connector_output</code>.</p>
<p>Not tested here (no gateway available); the description comes from the code.</p>
""", topic="extensions providers", status="source"))

    u.append(unit("grok-cli", "Grok CLI, its accounts and Grok Imagine (removed in 1.3.0)", f"""
<p>Versions up to 1.2.0 had a <code>grok-cli</code> provider that used an X Premium or SuperGrok subscription through the endpoint the official Grok CLI uses, presenting itself as that client. It came with several accounts and rotation between them, a weekly usage report, and Grok Imagine (the <code>/grok-cli-imagine</code> command and the <code>image_gen</code> tool). All of it was removed in 1.3.0: the provider, its login, <code>goshcoder grok-cli</code>, every <code>/grok-cli-…</code> command, its ten bundled models and the <code>PI_GROK_CLI_*</code> and <code>GROK_CLI_*</code> variables.</p>
<ul>
<li><strong>The plan is used by running Grok Build:</strong> install it, run <code>grok login</code>, and choose <code>grok-build/default</code>. See <a href="#agents">Coding agents GoshCoder runs for you</a>.</li>
<li><strong>The API</strong> is the <code>xai</code> provider, with <code>XAI_API_KEY</code> or a stored key, billed per use. Its own sign-in, which used the same client id as <code>grok-cli</code>, was removed in 2.0.0.</li>
<li><strong>What is left behind:</strong> a <code>grok-cli</code> entry in <code>auth.json</code> is not read (<code>goshcoder auth logout grok-cli</code> removes it), and neither is <code>GROK_CLI_OAUTH_TOKEN</code>. The <code>grok-cli/</code> directory in the agent directory (extra accounts, quota cache, the image switch) is no longer read and can be deleted. A session saved on a <code>grok-cli</code> model opens on another model, with a notice.</li>
<li><strong>Not replaced:</strong> several accounts, the usage report and image generation. GoshCoder has no image generation now.</li>
</ul>
""", topic="extensions providers", status="source"))

    u.append(unit("meta", "Meta", f"""
<p><code>meta</code> reaches Meta's Model API with a key: paste one (<code>/login meta key</code>, <code>goshcoder auth set meta</code>) or set <code>META_API_KEY</code>.</p>
{code("goshcoder auth set meta   # then pick meta/muse-spark-1.3")}
<p>There is no Meta sign-in. Versions up to 1.2.0 signed in to a Meta account by device code and minted a Model API key through the Muse Code key endpoint; 1.3.0 removed that login. A Meta login it left in <code>auth.json</code> is not used and does not give way to <code>META_API_KEY</code>: <code>goshcoder auth logout meta</code> removes it, after which a key is what the provider uses (see <a href="#removed-logins">Sign-ins removed in 1.3.0 and 2.0.0</a>).</p>
<p>A Muse Code <em>subscription</em> is used by running Muse Code itself: <a href="#agents"><code>muse-code</code></a>. Versions up to 1.1.0 also had a <code>meta-muse</code> provider that signed in to the subscription from GoshCoder; Meta says a subscription works only through Muse Code, so it was removed. A <code>meta-muse</code> entry left in <code>auth.json</code> is not used, and <code>goshcoder auth logout meta-muse</code> removes it.</p>
""", topic="extensions providers", status="source"))

    u.append(unit("web-search", "Web search", f"""
<p>The <code>web_search</code> tool is enabled with the other tools. It takes one query or several, a result count (default 5), a recency filter and domain filters, and returns cited results. Configure it in <code>~/.goshcoder/agent/web-search.json</code>:</p>
{code('''{
  "provider": "auto",            // auto | openai | exa | kagi
  "kagiApiKey": "$KAGI_API_KEY", // or set KAGI_API_KEY
  "exaApiKey": "$EXA_API_KEY"    // optional
}''', "json")}
<p>In <code>auto</code> mode Exa is tried first (with <code>EXA_API_KEY</code>, or its public endpoint without one), then OpenAI with an API key, then Kagi when a key is set; filters and result counts do not change the order. The ChatGPT-plan route that used to come first went in 2.0.0 with the <code>openai-codex</code> provider: OpenAI search uses an OpenAI API key only. Cancelling a search returns at once.</p>
<p>Not exercised against live search services.</p>
""", topic="tools extensions", status="source"))

    u.append(unit("desktop-control", "Desktop control on Linux", f"""
<p>If the <a href="https://github.com/agent-sh/computer-use-linux">computer-use-linux</a> server is installed (<code>COMPUTER_USE_LINUX_BIN</code> as an absolute path to an executable, then absolute <code>PATH</code> entries, then <code>~/.local/bin</code>), chat registers an <code>mcp</code> tool that lets the model read accessibility trees, take screenshots and send input. The server gets only the desktop environment variables, never your API keys. GoshCoder no longer writes <code>mcp.json</code>; an entry an earlier release left there is reported so you can remove it.</p>
{code('''npm install -g @avifen/computer-use-linux    # or: cargo install computer-use-linux
computer-use-linux doctor | jq .readiness''')}
<p>Linux only. Not exercised (no desktop session in the test container).</p>
""", topic="tools extensions", platform="linux", status="source"))

    # ---------------- other modes ----------------
    u.append(unit("line-mode", "Line mode", f"""
<p>When standard input or standard error is not a terminal, or with <code>-fullscreen=false</code>, chat uses a plain line interface: replies stream to standard output, tool activity to standard error, and slash commands work as in fullscreen. This mode is the better choice for screen readers and honours <code>NO_COLOR</code>.</p>
{code('''goshcoder -fullscreen=false
printf 'summarise README.md\\n/exit\\n' | goshcoder chat -no-session''')}
{fig("line-mode", "Line-mode chat with a tool call and <code>/status</code>.", "Plain terminal text: a prompt, a tool call line, the reply, token counts and the /status output.", wide=False)}
<p>In line mode, <kbd>Ctrl</kbd>+<kbd>C</kbd> during a reply aborts it (Unix only); twice at an empty prompt exits. Terminal escape sequences in model and tool output are removed before printing (from stdout only when it is a terminal).</p>
""", topic="interface accessibility", status="runtime"))

    u.append(unit("run-mode", "One-shot runs for scripts", f"""
{code('''goshcoder run -m openai/gpt-5.6-terra "summarise the changes in CHANGELOG.md"
goshcoder run -tools -C ~/code/app "run the tests and fix the first failure"
goshcoder run -continue -tools "keep going"     # continue (and record) the last session''')}
<p>The answer goes to standard output; reasoning, tool lines, notices and token usage go to standard error. The exit status is 1 when the turn fails or is aborted. <code>run</code> has no tools unless <code>-tools</code> is given, does not start Ralph or the Planner, and records a session only with <code>-continue</code>, <code>-session</code> or <code>-name</code>. It never asks questions: without an authenticated model it exits with an error.</p>
""", topic="interface tools", status="runtime"))

    flags = [
        ("-m, -model &lt;ref&gt;", "Model as provider/id, or a unique bare id"),
        ("-s, -system &lt;text&gt;", "System prompt (replaces SYSTEM.md and the default)"),
        ("-thinking &lt;level&gt;", "off, minimal, low, medium (default), high, xhigh, max"),
        ("-tools[=false]", "File, shell and web tools (on in chat, off in run)"),
        ("-ralph[=false]", "Ralph loops (on in chat)"),
        ("-planner, -plan", "Start in planning mode (only if the stored phase is idle)"),
        ("-advisor[=false]", "Use the model advisor for this session, or not (default: as saved; <code>run</code> uses it only with this flag or the <code>nonInteractive</code> setting)"),
        ("-C &lt;dir&gt;", "Workspace directory"),
        ("-continue", "Reopen the latest session with content"),
        ("-resume", "Pick a session at startup (chat only)"),
        ("-session &lt;ref&gt;", "Session id, prefix or path"),
        ("-name &lt;text&gt;", "Session name"),
        ("-no-session", "Do not record"),
        ("-read-only", "Open the selected session without writing"),
        ("-sessions-dir &lt;dir&gt;", "Session storage root"),
        ("-fullscreen[=false]", "Fullscreen interface (default on a terminal)"),
        ("-quiet", "Hide session notices"),
        ("-claude-tui[=false]", "Accepted but has no effect (F-14)"),
    ]
    u.append(unit("flags", "Command-line flags", f"""
<p>Flags work for both <code>goshcoder [chat]</code> and <code>goshcoder run</code>. One or two leading dashes both work, and values can be given as <code>-flag=value</code>. Boolean flags accept <code>true</code>/<code>false</code>, <code>1</code>/<code>0</code>, <code>t</code>/<code>f</code>.</p>
{table(["Flag", "Meaning"], [[f"<code>{a}</code>", b] for a, b in flags])}
<p>Conflicts are rejected: <code>-no-session</code> with <code>-continue</code>/<code>-resume</code>/<code>-session</code>/<code>-name</code>; <code>-continue</code> with <code>-session</code>; <code>-resume</code> with <code>-session</code> or <code>-continue</code>. <code>goshcoder &lt;command&gt; --help</code> prints usage for every subcommand.</p>
""", topic="reference config", status="runtime"))

    # ---------------- reference ----------------
    u.append(unit("files", "Files and directories", f"""
<p>Everything GoshCoder keeps lives in the agent directory: <code>$GOSHCODER_AGENT_DIR</code>, else <code>~/.goshcoder/agent</code> (on Windows <code>%USERPROFILE%\\.goshcoder\\agent</code>).</p>
<pre class="tree">~/.goshcoder/agent/
├── auth.json                 credentials (0600) · auth.json.lock
├── default-model             last model chosen with /model or a login
├── sessions/&lt;--workspace--&gt;/&lt;timestamp&gt;_&lt;id&gt;.jsonl   (+ .lock while open)
├── prompts/*.md              user prompt templates
├── skills/                   user skills
├── AGENTS.md, SYSTEM.md, APPEND_SYSTEM.md   optional global instructions
├── web-search.json           web search settings (hand-written)
├── omniroute.json            OmniRoute gateway and synced models
├── pi-btw.json               BTW settings
├── advisor.json              model advisor settings (no credentials)
├── planner/&lt;hash&gt;-&lt;repo&gt;.json      Planner phase per repository
└── extensions/aperture.json, aperture-cache.json, agent-models.json, agent-sessions.json, agent-settings.json</pre>
<p>A <code>grok-cli/</code> directory left by 1.2.0 or earlier is no longer read (<a href="#grok-cli">Grok CLI was removed in 1.3.0</a>) and can be deleted.</p>
<p>In the workspace: <code>.ralph/</code> (Ralph loops), and optionally <code>.pi/</code> or <code>.goshcoder/</code> with <code>SYSTEM.md</code>, <code>APPEND_SYSTEM.md</code>, <code>prompts/</code> and <code>skills/</code>, and <code>.goshcoder/advisor.json</code> for a project's own advisor settings (read only in a trusted project). Files GoshCoder creates are 0600 and directories 0700 on Unix; Windows relies on the profile's ACLs. If neither <code>HOME</code> nor <code>USERPROFILE</code> nor <code>GOSHCODER_AGENT_DIR</code> is set, GoshCoder refuses to start rather than putting credentials in the current directory.</p>
""", topic="config reference", status="runtime"))

    envs = [
        ("GOSHCODER_AGENT_DIR", "Agent directory"),
        ("GOSHCODER_MODEL", "Default model (wins over the remembered one)"),
        ("GOSHCODER_SHARE_VIEWER_URL", "Viewer base URL printed after /share"),
        ("GOSHCODER_OAUTH_CALLBACK_HOST, PI_OAUTH_CALLBACK_HOST", "Loopback bind host for OpenRouter's browser sign-in"),
        ("OMNIROUTE_URL, OMNIROUTE_API_KEY", "OmniRoute server and key"),
        ("GOSHCODER_MUSE_BIN, GOSHCODER_AGY_BIN, GOSHCODER_CODEX_BIN, GOSHCODER_CLAUDE_BIN, GOSHCODER_COPILOT_BIN, GOSHCODER_KIRO_BIN, GOSHCODER_KIMI_BIN, GOSHCODER_VIBE_BIN, GOSHCODER_OPENCODE_BIN, GOSHCODER_GROK_BIN, GOSHCODER_DEVIN_BIN", "Where a coding agent's program is, when GoshCoder does not find it"),
        ("KAGI_API_KEY, EXA_API_KEY", "Web search keys"),
        ("COMPUTER_USE_LINUX_BIN", "Path to the desktop-control server"),
        ("AWS_REGION, AWS_DEFAULT_REGION, AWS_PROFILE, AWS_SHARED_CREDENTIALS_FILE, AWS_CONFIG_FILE, AWS_BEDROCK_SKIP_AUTH, AWS_BEDROCK_FORCE_CACHE, PI_CACHE_RETENTION", "Bedrock"),
        ("AZURE_OPENAI_API_VERSION, AZURE_OPENAI_DEPLOYMENT_NAME_MAP", "Azure endpoint details"),
        ("GOOGLE_CLOUD_PROJECT, GCLOUD_PROJECT, GOOGLE_CLOUD_LOCATION, GOOGLE_APPLICATION_CREDENTIALS, GOOGLE_OAUTH_ACCESS_TOKEN", "Vertex AI"),
        ("VISUAL, EDITOR", "Editor for /prompt edit"),
        ("NO_COLOR", "Plain output in line mode and run (fullscreen ignores it)"),
        ("GOSHCODER_INSTALL_DIR, GOSHCODER_VERSION, GOSHCODER_FROM_SOURCE", "Installers"),
    ]
    u.append(unit("environment", "Environment variables", f"""
<p>Provider API-key variables are listed under <a href="#providers">Providers</a>. Everything else (the <code>GROK_CLI_*</code> and <code>PI_GROK_CLI_*</code> variables went with <a href="#grok-cli">Grok CLI</a> in 1.3.0, and <code>GOSHCODER_XAI_OAUTH_CLIENT_ID</code>, <code>KIMI_CODE_OAUTH_HOST</code> and <code>KIMI_OAUTH_HOST</code> with the xAI and Kimi sign-ins in 2.0.0; none of them is read by anything):</p>
{table(["Variable", "Effect"], [[f"<code>{esc(a)}</code>", b] for a, b in envs], "wrapcode")}
""", topic="config reference", status="source"))

    u.append(unit("accessibility", "Accessibility", f"""
<ul>
<li>Fullscreen uses fixed colours on a near-black background (body text about 15:1, muted text and key hints about 5.8:1); with <code>NO_COLOR</code> set it uses the terminal's own colours, showing the selection in reverse video.</li>
<li>Fullscreen redraws about ten times a second while busy and uses the alternate screen, which many screen readers handle poorly. <strong>Line mode</strong> (<code>-fullscreen=false</code>) is plain text and honours <code>NO_COLOR</code>.</li>
<li>Everything is reachable from the keyboard; the mouse is only used for scrolling.</li>
<li>The Planner review page is a normal web page with buttons, a text area and a light/dark theme toggle.</li>
</ul>
""", topic="accessibility interface", status="source"))

    u.append(unit("v240-configuration-git-failover-scope", "Configuration Wizard, Git Automation, Provider Failover & Mission Scope (2.4.0)", f"""
<p><strong>Jev recommends discretionary engineering decisions. Rust enforces mandatory lifecycle and safety rules.</strong></p>
<p>GoshCoder 2.4.0 preserves the full Tiered AI Engineering (TAIE) architecture and all 2.3.1-2.3.6 lifecycle guarantees while adding five governance capabilities across both the standalone CLI and in-session TUI:</p>
<ul>
<li><strong>Interactive 10-Stage Configuration Wizard</strong> (<code>goshcoder setup [--advanced] [--project] [--edit]</code>, <code>/setup</code>, <code>/settings</code>): guided Basic and full Advanced editing directly over <code>auto.json</code> (schema v2) with async cancellable host provider discovery, searchable model &amp; reasoning pickers, capability-driven presets (Single-agent, Economical, TAIE, Balanced, Maximum Assurance, Custom), live diffs, atomic backups/rollbacks, deferred activation during active turns, and secret-free portable JSON bundles (<code>goshcoder config validate|export|import|backups|rollback</code>, <code>/config</code>).</li>
<li><strong>Deterministic Automated Git Management</strong> (<code>goshcoder git status|checkpoint|publish|authorize|revoke</code>, <code>/git</code>): Manual, Automatic Local Checkpoints, and Automatic Verified Publication modes backed by content-fingerprinted file provenance (<code>f:&lt;sha256&gt;</code> + Git blob OIDs) to preserve dirty user worktrees, pre-commit/pre-push secret scanning, explicit per-repository/remote/branch authorization, verification + bound advisor gates, idempotent push reconciliation, and safe divergence pauses (never force-pushing).</li>
<li><strong>Intelligent Subscription &amp; Provider Failover</strong> (<code>goshcoder failover status|test|approve|restore</code>, <code>/failover</code>): respects provider limits rather than bypassing them. Classifies subscription exhaustion vs. temporary HTTP 429 rate limits (<code>Retry-After</code> backoff), outages, expired auth, and budget caps; supports temporary team failover across all 5 roles (Executor, Advisor, Arbitrator, Summarizer, Jev) while keeping permanent profiles untouched, enforcing self-review bans, 3-way provider-family diversity, and billing policies (<code>subscription-only</code> default), and restoring original teams safely with anti-flapping holds.</li>
<li><strong>Persistent Mission Scope &amp; Roadmap Authorization</strong> (<code>goshcoder scope authorize|status|decide|policy</code>, <code>/scope</code>): pins roadmap document SHA-256 digests and phase structures into workspace state so Ralph progresses automatically across approved roadmap phases without repeated user prompts while detecting unauthorized roadmap drift and escalating genuine scope expansions with explicit <code>--request-id</code> decision binding.</li>
<li><strong>Non-destructive 2.3.x migration</strong>: existing v1 <code>auto.json</code> files upgrade to v2 with atomic backups without resetting Ralph missions, audit findings, advisor approvals, budgets, usage history, background verification jobs, or pending Git operations.</li>
</ul>
{fig("wizard-stage1-welcome", "Configuration Wizard Stage 1: Basic/Advanced mode, Global/Project scope, and capability-driven engineering presets.", "GoshCoder 2.4.0 Setup Wizard Stage 1")}
{fig("wizard-stage3-team", "Configuration Wizard Stage 3: Engineering Team assignments across all six TAIE profiles.", "GoshCoder 2.4.0 Setup Wizard Stage 3")}
{fig("wizard-model-picker", "Searchable Model &amp; Reasoning Picker with provider filtering, billing filter, pricing, and supported reasoning efforts.", "GoshCoder 2.4.0 Searchable Model Picker")}
{fig("wizard-stage4-mission-scope", "Configuration Wizard Stage 4: Auto Mode, TypeSafe Jev thresholds, and Mission Scope &amp; Roadmap Authorization.", "GoshCoder 2.4.0 Setup Wizard Stage 4")}
{fig("wizard-stage6-git", "Configuration Wizard Stage 6: Deterministic Git automation modes, secret scanning, and explicit repository authorization.", "GoshCoder 2.4.0 Setup Wizard Stage 6")}
{fig("wizard-stage7-failover", "Configuration Wizard Stage 7: Limit-respecting subscription &amp; provider failover, billing boundaries, and rate-limit recovery.", "GoshCoder 2.4.0 Setup Wizard Stage 7")}
{fig("wizard-stage9-validation", "Configuration Wizard Stage 9: Live validation diagnostics, configuration diff, secret-free export/import, and rollback.", "GoshCoder 2.4.0 Setup Wizard Stage 9")}
{fig("tui-240-sidebar", "Updated GoshCoder 2.4.0 TUI showing Engineering Team, Git automation status, and Provider Usage sidebar.", "GoshCoder 2.4.0 TUI Sidebar")}
""", topic="config interface providers security reference", platform="linux macos windows", status="runtime"))

    u.append(unit("v241-state-persistence", "Large workspace-state persistence (2.4.1)", f"""
<p>GoshCoder 2.4.1 fixes the 2.4.0 regression that refused legitimate long-running workspace state above 64 KiB and destructively trimmed state before writing. The current model separates a <strong>64 KiB preferred size</strong> from the <strong>4 MiB mandatory safety limit</strong>.</p>
<ul>
<li>Above the preferred target, GoshCoder uses lossless compaction: billing digests and executor identities move to the integrity-checked <code>billing-digests-&lt;hex&gt;.jsonl</code> sidecar, configuration recovery payloads move to SHA-256-verified <code>cfg-blobs/</code> files, ledger-covered caches are compacted, and JSON is written compactly.</li>
<li>The removed 2.4.0 pre-write pass no longer truncates audit results, history, archives, handovers, background jobs, budgets, or Ralph state. Ordinary collection caps still apply: 200 history entries, 200 archived-session index entries, and 100 audit findings.</li>
<li>Git provenance can overflow into its dedicated sidecar above 4 MiB. State above the mandatory limit is refused rather than silently truncated. Interrupted durability-fenced migrations reconcile on restart.</li>
</ul>
<p>The state contract is in <a href="../reference.md#configuration-files-and-trust-boundary">the reference</a>, and recovery procedures are in <a href="../auto-mode-guide.md#recovery-and-troubleshooting">the Auto Mode guide</a>. The production-shaped regression record is in <a href="../../CHANGELOG.md">the changelog</a>, with executable coverage in {src('src/v240_tests.rs')}. Screenshots in this handbook remain 2.4.0 captures and were not recaptured for 2.4.1.</p>
""", topic="config state recovery reference", platform="linux macos windows", status="source"))

    u.append(unit("platforms", "Platform differences", f"""
{table(["Area", "Linux / macOS", "Windows"], [
 ["Signals", "SIGTERM/SIGHUP end chat cleanly (exit 128+n); verified on Linux", "No handling; closing the console skips the session close"],
 ["File permissions", "0600 files, 0700 directories", "Inherited ACLs"],
 ["bash tool", "<code>/bin/bash</code>, else <code>bash</code> on PATH, else <code>sh</code>", "Git Bash (Program Files, then the one beside <code>git.exe</code>), else <code>bash.exe</code> on PATH; an error when there is none"],
 ["Typing", "All keys", "AltGr characters supported (F-27 fixed)"],
 ["Line-mode Ctrl+C during a reply", "Aborts the reply", "Aborts the reply"],
 ["Desktop control", "Linux only", "-"],
 ["Release build", "musl static (Linux), native (macOS)", "x64 (ARM64 via emulation)"],
])}
<p>Only Linux was run for the original 0.6.0 handbook audit. Current rows combine source inspection with release-specific test evidence recorded in the changelog; they are not a fresh cross-platform run.</p>
""", topic="install interface", platform="linux macos windows", status="source"))

    return chapter("manual", "User manual", '<p class="lead">Everything the interface and command line can do, with the exact labels and commands.</p>', "\n".join(u))
