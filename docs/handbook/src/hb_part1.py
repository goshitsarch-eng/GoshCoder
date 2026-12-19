from hb_lib import *


def overview():
    m = META
    units = []
    units.append(unit("what-it-is", "What GoshCoder is", f"""
<p>GoshCoder is a terminal coding agent written in Rust. You type a request; a large language model answers and, when tools are enabled, reads and edits files in your project and runs shell commands for you. It is a reimplementation of the TypeScript agent <a href="https://github.com/earendil-works/pi">pi</a>: it uses pi's session file format, credential file format, tool names and model catalog on purpose, so the two tools can share data.</p>
<div class="grid2">
<div class="card"><h4>Interfaces</h4><p>A fullscreen terminal interface (Ratatui), a plain line-mode chat for pipes and screen readers, and a one-shot <code>run</code> command for scripts.</p></div>
<div class="card"><h4>Providers</h4><p>As of 2.4.1, 54 provider definitions and 1,657 bundled generative models. A model is reached in two ways: with an API key, a gateway or cloud credentials (42 model API/gateway providers over eight wire protocols, plus TypeSafe's structured decision API), or through one of eleven coding agents run on your computer. GoshCoder signs in to nobody's subscription: a plan is used through its vendor's agent. Its one sign-in, OpenRouter's, mints an API key.</p></div>
<div class="card"><h4>Tools</h4><p><code>read</code>, <code>write</code>, <code>edit</code>, <code>ls</code>, <code>grep</code>, <code>find</code>, <code>bash</code>, <code>web_search</code>, plus optional desktop control and gateway connector tools.</p></div>
<div class="card"><h4>Built-in extensions</h4><p>Planner (plan review in the browser), Ralph (long-running loops), BTW (side questions), the model advisor with optional read-only Independent Arbitrator (2.2.0), optional <strong>Intelligent Auto Mode</strong> powered by TypeSafe Jev (2.3.0, disabled by default), official-interface usage/allowance reporting, and the eleven coding agents GoshCoder runs for you (Claude Code, Codex, GitHub Copilot CLI, Grok Build, Kimi Code CLI, Mistral Vibe, OpenCode, Devin, Kiro, Antigravity, Muse Code).</p></div>
</div>
""", audience="user developer", topic="overview", status="runtime"))

    units.append(unit("audited-version", "Audited version and limits of this handbook", f"""
<dl class="kv">
<dt>Describes</dt><dd>GoshCoder {m['current_version']} ({m['current_date']}), built with {m['current_toolchain']}. Early interface screenshots are from the 0.6.0 audit; the <a href="#advisor">Advisor</a> screenshots are from 1.0.0; the <a href="#arbitrator">Independent Arbitrator</a> and 2.2.0 usage sidebar screenshots are from 2.2.0; and the <a href="#agents-usage">2.3.4 Provider Usage &amp; model-first Engineering Team sidebar</a> screenshots are rendered directly from the 2.3.4 Ratatui UI. Version 1.3.0 removed three logins (Grok CLI, Claude Pro/Max, Meta) and version 2.0.0 removed the rest (<code>openai-codex</code>, <code>github-copilot</code>, <code>xai</code>, <code>kimi-coding</code> sign-ins); <a href="#removed-logins">Sign-ins removed in 1.3.0 and 2.0.0</a> describes the migration. Version 2.1.0 fixed end-of-turn reviews, Ralph loops on coding agents, and Muse Code background command tracking; 2.1.1 fixed read-only agent advisors and Windows/PowerShell evidence freshness; 2.1.2 fixed Muse Code live context occupancy; 2.2.0 added the optional read-only <a href="#arbitrator">Independent Arbitrator</a> and official-interface <a href="#agents-usage">usage, allowance and rate-limit reporting</a>; 2.3.0 added optional <a href="#auto-mode">Intelligent Auto Mode</a> powered by TypeSafe's structured Jev decision engine; 2.3.1 completed an independent engineering audit resolving 21 defects; 2.3.2 enforced the mandatory 9-state structured audit contract and blocking-finding hardening gates; 2.3.3 delivered non-blocking TUI worker threads with the 25-state activity taxonomy, persistent 8-role Engineering Team sidebar, autonomous hardening continuation, deterministic hardening completion, 4-hour background job tracking, complete advisor feedback delivery, and truthful live external CLI status; and <strong>2.3.4</strong> adds the compact <code>PROVIDER USAGE</code> resource section beneath Lifecycle (deduplicated subscription allowances with live reset countdowns, per-model metered API expenditure aggregated across all 5 roles, configured task budget strictly separated from off-thread OpenRouter <code>GET /api/v1/key</code> balance, honest freshness/unavailable states), <strong>model-first coding-agent identity resolution</strong> (resolving actual active models such as <code>codex-cli/default</code> → <code>Astra 6.3</code> above <code>Codex CLI · ChatGPT subscription</code> from official non-secret config &amp; live runtime metadata with zero hardcoded versions or extra billable calls), <strong>safe in-mission profile reassignment</strong> (<code>/auto profile reapply</code> with profile drift detection, pre-switch validation, audit-independence archiving, automatic Auto Mode restoration on <code>-continue</code>, and configurable bounded <code>rateLimitRecovery</code>), and <strong>anti-audit-loop scheduling</strong> (post-audit &amp; post-hardening timer/Ralph/Git resets, unique audit cycle counting, milestone deduplication, minimum dev cooldowns, Ralph resumption, and <code>NextAuditSchedule</code>). Version 2.4.0 added the configuration wizard, portable configuration bundles, deterministic Git automation, provider failover, and mission scope authorization; 2.4.1 fixed large workspace-state persistence by separating the 64 KiB preferred target from the 4 MiB mandatory limit.</dd>
<dt>Audited</dt><dd>GoshCoder {m['version']}, revision <code>{m['revision_full']}</code> on branch <code>{m['branch']}</code> (27 commits after tag <code>v0.6.0</code>), on {m['audit_date']}; <a href="#findings">Audit findings</a> records what that audit found and how 0.7.0 resolved each item</dd>
<dt>Test machine</dt><dd>Linux x86_64 container, {m['toolchain']}, tmux 3.4, Chromium (Playwright) for 0.6.0/1.0.0 screenshots, tmux truecolor capture for 2.2.0 screenshots, direct Ratatui truecolor buffer rendering for 2.3.4 Provider Usage screenshots</dd>
<dt>Platforms</dt><dd>Release archives for Linux amd64/arm64, macOS amd64/arm64 and Windows amd64. CI runs unit/hermetic suites on Linux, macOS, and Windows; interactive PTY, stress, and soak campaigns ran on Linux x86_64.</dd>
</dl>
<div class="callout warn">
<p><strong>What the audit verified, and what it did not.</strong> In the audit of 0.6.0, every screen and most commands were exercised on Linux against a local mock OpenAI-compatible gateway (configured through OmniRoute), so turns, tools, retries, errors, sessions, exports, Planner, Ralph and BTW ran for real. The audit used no real provider account: browser and device-code logins were started and cancelled but never completed (every device-code login and every subscription login has since been removed, in 1.3.0 and 2.0.0), and Grok CLI (since removed, in 1.3.0), Aperture, web search, desktop control and gist upload were not exercised against live services. In the audit, macOS and Windows behaviour came from source inspection only.</p>
<p><strong>Since the audit.</strong> GoshCoder has been run for real with Muse Code, Claude Code (Opus), Codex (Astra), Gemini Neon, Claude Haiku, and TypeSafe Jev on Windows against GoshDOS (<code>ff8fd97</code>, <code>5e17081</code>); the live integration defects fixed in 2.1.1, 2.1.2, 2.3.2, 2.3.3, and 2.3.4 were observed directly there. All 2.3.4 automated suites (<strong>1,293 passing tests, 0 failed</strong> across both standard and hermetic runs, including compiled-binary regression tests in <code>tests/provider_usage_v234.rs</code> and <code>tests/live_reassignment_audit_v234.rs</code>), BEFORE/AFTER Ratatui layout captures across 80×24 through 200×60 terminals (zero Engineering Team role displacement), a compiled-binary stress test (20 rapid metered turns with 0.0 USD drift, 2 temporary 429 injections, 1 unpriced call honestly flagged, 120 resizes, 200 navigation keys, 2.87 ms median key latency, 28.35 MB median/max RSS, 0 errors), and an uninterrupted <strong>121.0-minute (7,260.3 s) compiled release-binary PTY + Auto Mode soak</strong> (478 samples, 31.84 MB median / 32.25 MB max RSS returning to 27.77 MB on restart, 0.20% median / 0.67% max CPU, 0.0 FPS idle redraws, 0.07 ms median active-wait key latency across 40 probes, 59/59 CLI cycles with 0.0 USD drift and 5/5 HTTP 429 recoveries, 180 resizes, 3/3 clean restarts, 0 orphaned processes, 0 unexplained anomalies) were verified against realistic loopback protocol fixtures and stand-in coding-agent bridges (no live third-party API keys or external vendor CLIs were installed in the build VM; live workstation subscription quota and model acceptance remain user-verified via the checklist in <a href="{REPO_ROOT}docs/auto-mode-guide.md">docs/auto-mode-guide.md</a>).</p>
</div>
<p>Each section and finding carries a badge: {badge('runtime')} means it was exercised on the running program; {badge('source')} means it was read in the code; {badge('inferred')} is a conclusion from code that was not observed; {badge('blocked')} could not be checked here. See <a href="#coverage">Coverage</a> for the item-by-item list.</p>
""", audience="user developer maintainer", topic="overview", status="docs"))

    units.append(unit("limitations", "Current limitations at a glance", f"""
<ul>
<li>No plugin host, package manager, LSP or custom <code>models.json</code> loading beyond provider URL overrides (pi has these). <a href="#mcp">MCP servers</a> are supported for their tools only.</li>
<li>Radius models (pi's <code>pi-messages</code> protocol) are in the catalog but hidden: that protocol is not ported.</li>
<li>Amazon Bedrock uses static keys, the Bedrock bearer token, container credentials and <code>credential_process</code>; SSO, assume-role and web-identity profiles are not supported (and are not reported as configured).</li>
<li>On Windows, CI builds GoshCoder and runs its tests, while live interactive terminal behaviour and third-party vendor CLI subscriptions (Muse Code, Claude Code, Codex ChatGPT) are verified on user workstations.</li>
<li>Subscription allowance reporting relies strictly on official agent mechanisms: Claude Code is passive (<code>rate_limit_event</code> during turns, zero background polling) and standard ACP agents report <code>Allowance unavailable</code> unless they advertise <code>agentCapabilities.quota</code>.</li>
</ul>
""", audience="user", topic="overview", status="source"))

    units.append(unit("orientation", "How this handbook is organised", """
<p><a href="#getting-started">Getting started</a> and the <a href="#manual">User manual</a> are for people using GoshCoder. <a href="#architecture">Architecture</a>, <a href="#development">Development</a> and <a href="#build-release">Build and release</a> are for people changing it. <a href="#troubleshooting">Troubleshooting</a> collects real error messages. <a href="#findings">Audit findings</a> lists defects with evidence, kept apart from the instructions; <a href="#coverage">Coverage</a> lists what was tested.</p>
<p>Use the search box (press <kbd>/</kbd>) and the filters to narrow everything down; matching sections open automatically. Every heading has a stable link you can bookmark.</p>
""", audience="user developer maintainer", topic="overview", status="docs"))

    return chapter("overview", "Overview", f'<p class="lead">User manual, architecture guide, and historical source/runtime audit for GoshCoder {META["current_version"]}, with verification status shown per section.</p>', "\n".join(units))


def getting_started():
    u = []
    u.append(unit("requirements", "System requirements", f"""
<ul>
<li><strong>Operating system:</strong> Linux (x86_64, arm64; static musl builds), macOS (Intel, Apple Silicon), Windows 10/11 (x64; ARM64 runs the x64 build under emulation).</li>
<li><strong>Terminal:</strong> any terminal with 24-bit colour for the fullscreen interface; at least 20×8 cells (below that it shows “Terminal is too small”). The sidebar appears at 96 columns and wider. A terminal with the kitty keyboard protocol makes <kbd>Shift</kbd>+<kbd>Enter</kbd> and <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>P</kbd> work.</li>
<li><strong>A way to reach a model:</strong> an API key for a model provider, a local OpenAI-compatible gateway, or a <a href="#agents">coding agent</a> of your own, installed and signed in. A subscription is used through its agent; GoshCoder has no login for one.</li>
<li><strong>Optional tools:</strong> <code>git</code> (faster <code>grep</code>/<code>find</code>, Planner code review), <code>gh</code> (<code>/share</code>, Planner PR review), <code>computer-use-linux</code> (desktop control, Linux only), <code>$VISUAL</code>/<code>$EDITOR</code> (<code>/prompt edit</code>).</li>
<li><strong>Building from source:</strong> Rust 1.100 or later. <code>rust-toolchain.toml</code> pins Rust 1.100.1 with clippy and rustfmt, and rustup selects it on first use.</li>
</ul>
""", audience="user", topic="install", platform="all", status="source"))

    u.append(unit("install", "Install", f"""
<h4>Linux and macOS (latest published GitHub release)</h4>
{code("curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.sh | sh")}
<p>Options (pass them with <code>sh -s -- …</code> when piping): <code>--dir &lt;path&gt;</code>, <code>--version &lt;tag&gt;</code>, <code>--from-source</code> (builds directly from GitHub <code>main</code>), <code>--no-modify-path</code>. The same can be set with <code>GOSHCODER_INSTALL_DIR</code>, <code>GOSHCODER_VERSION</code> and <code>GOSHCODER_FROM_SOURCE=1</code>. The default directory is the first of <code>~/.cargo/bin</code> or <code>~/.local/bin</code> that is already on <code>PATH</code>, else <code>~/.local/bin</code>.</p>
{code('curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.sh | sh -s -- --from-source')}
<h4>Windows (PowerShell)</h4>
{code('''# Latest published GitHub release:
irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1 | iex

# Newest build directly from GitHub main (preserves ~/.goshcoder/agent/ and sessions):
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1))) -FromSource''', "powershell")}
<p>The PowerShell installer takes PowerShell-style parameters: <code>-InstallDir</code> (default <code>%LOCALAPPDATA%\\Programs\\goshcoder</code>), <code>-Version</code>, <code>-FromSource</code>, <code>-NoModifyPath</code>. Through plain <code>irm | iex</code> you cannot pass parameters; use the <code>[scriptblock]::Create(...)</code> form above, set <code>GOSHCODER_INSTALL_DIR</code> / <code>GOSHCODER_VERSION</code>, or download the script and run it. Pre-built cross-platform CI archives for every commit on <code>main</code> are also available as GitHub Actions artifacts.</p>
<h4>What the installers do</h4>
<ol class="steps">
<li>Download <code>goshcoder_&lt;version&gt;_&lt;os&gt;_&lt;arch&gt;</code> (<code>.tar.gz</code>, or <code>.zip</code> on Windows) and <code>checksums.txt</code> from the GitHub release (or clone and compile <code>main</code> when <code>--from-source</code> / <code>-FromSource</code> is passed).</li>
<li>Check the SHA-256 and refuse a missing or mismatched checksum. <code>install.sh</code> verifies with <code>sha256sum</code>, <code>shasum</code> or <code>openssl</code>, and refuses to install when none exists.</li>
<li>Replace the binary in place (never overwriting <code>~/.goshcoder/agent/</code> or workspace sessions), run <code>goshcoder version</code>, and offer to add the directory to your shell profile.</li>
</ol>
<div class="callout"><p><strong>Fallback to source.</strong> When no release is published at all, both installers build the default branch from source. When the version is known (pinned, or the latest release) but its archive cannot be downloaded, they build exactly that tag, and fail if it does not exist. A checksum problem always stops the install, and Ctrl-C stops <code>install.sh</code>.</p></div>
<h4>From a checkout</h4>
{code('''git clone https://github.com/goshitsarch-eng/goshcoder
cd goshcoder
make build      # release binary in bin/goshcoder, stamped with exact tag or 2.4.1-dev+<sha>
make install    # copies it to ~/.cargo/bin (or $CARGO_INSTALL_ROOT/bin)''')}
<p><code>make build</code> stamps tagged commits with the exact tag (<code>git describe --tags --exact-match --match 'v*'</code>) and untagged <code>main</code> commits with <code>2.4.1-dev+&lt;commit&gt;</code>; a plain <code>cargo build --release --locked</code> reports the manifest version, <code>2.4.1</code>. rustup installs the pinned toolchain on first use. The Makefile targets require a POSIX shell; native Windows users can run <code>cargo build --release --locked --bin goshcoder</code> and copy <code>target\\release\\goshcoder.exe</code> onto their PATH.</p>
""", audience="user", topic="install", platform="linux macos windows", status="source"))

    u.append(unit("first-launch", "First launch", f"""
<p>Run <code>goshcoder</code> in your project directory. With no credentials it opens fullscreen chat with the <strong>Add provider</strong> picker already open.</p>
{fig("first-launch-login-picker", "First launch with no credentials, as it looked in 1.1.0: a notice explains the next step and <code>/login</code> is pre-filled, so the provider list is open. The picture predates 2.0.0 and does not show the list as it is now. Of the nine rows in it, only the three API-key rows (<code>anthropic</code>, <code>xai</code>, <code>meta</code>) still exist. The six sign-in rows are gone: the <code>anthropic</code> subscription, <code>grok-cli</code> and the <code>meta</code> account since 1.3.0, and <code>openai-codex</code>, the <code>xai</code> account and <code>github-copilot</code> since 2.0.0. The list now has API-key rows, one sign-in row (OpenRouter's, which mints a key) and a row for each coding agent, and the notice's wording has changed.", "GoshCoder 1.1.0 on first launch, showing a notice that no provider is authenticated and an Add Provider list that begins with anthropic (subscription, then API key), openai-codex, grok-cli, xai (account, then API key), meta (account, then API key) and github-copilot. Six of those nine rows no longer exist.")}
<ol class="steps">
<li>Type to filter the list (for example <code>deeps</code>), use <kbd>↑</kbd>/<kbd>↓</kbd>, and press <kbd>Enter</kbd>.</li>
<li>For an API-key provider, paste the key and press <kbd>Enter</kbd>. The key is masked and stored in <code>~/.goshcoder/agent/auth.json</code> with mode 0600.</li>
<li>For a subscription, do not look for a login: install the vendor's coding agent, sign in to it there, and choose one of its models with <code>/model</code> (for a ChatGPT plan, <code>codex-cli/default</code>). Choosing the agent's row in the list says how. See <a href="#agents">Coding agents GoshCoder runs for you</a>.</li>
<li>OpenRouter alone has a sign-in row. Its address is shown and also copied to your clipboard through the terminal, and what it stores is an OpenRouter API key. See <a href="#login">Logging in</a>.</li>
<li>The first successful login selects that provider's default model. The next thing you type is a prompt.</li>
</ol>
{fig("login-api-key-prompt", "Entering an API key: the answer field shows bullets, not the key.", "API key prompt for deepseek with the typed key shown as a row of bullets.")}
{fig("login-success", "After the key is saved the model is set (here deepseek/deepseek-v4-pro) and the sidebar shows its context window.", "Notice confirming the key was stored and the model set to deepseek/deepseek-v4-pro; the sidebar shows 0 / 1,000,000 tokens.")}
<p>To leave, type <code>/exit</code>, or press <kbd>Ctrl</kbd>+<kbd>D</kbd> on an empty editor. If the session was saved, GoshCoder prints <code>Resume with: goshcoder chat -continue</code>.</p>
""", audience="user", topic="install interface providers", status="runtime"))

    u.append(unit("quick-start", "Quick-start tutorial", f"""
<p>This walk-through uses the real commands; the screenshots come from a session against a local test gateway, so the model replies are canned.</p>
<ol class="steps">
<li><strong>Start in your project.</strong> <code>cd ~/code/todo-app &amp;&amp; goshcoder</code>. The sidebar shows the model, context use and workspace.</li>
<li><strong>Ask something.</strong> Type <code>Please list files in the project</code> and press <kbd>Enter</kbd>. While the reply streams, the status bar shows a spinner and elapsed time; typing and pressing <kbd>Enter</kbd> now <em>steers</em> the reply instead of starting a new one.</li>
<li><strong>Watch tool calls.</strong> Each tool call becomes a card (<code>✓ ls .</code>, <code>✓ read README.md</code>). Press <kbd>Ctrl</kbd>+<kbd>O</kbd> to expand or collapse their output.</li>
<li><strong>Switch model.</strong> Press <kbd>Ctrl</kbd>+<kbd>L</kbd> (or type <code>/model</code>), type part of a name, press <kbd>Enter</kbd>. The choice is remembered for next time.</li>
<li><strong>Name the session.</strong> <code>/name Due dates spike</code>. Sessions are saved automatically under <code>~/.goshcoder/agent/sessions</code>.</li>
<li><strong>Come back later.</strong> <code>goshcoder -continue</code> reopens the latest conversation in this directory; <code>goshcoder -resume</code> lets you pick one.</li>
</ol>
{fig("tool-cards", "Two turns with tool calls. Tool cards show three lines of output; <kbd>Ctrl</kbd>+<kbd>O</kbd> expands them. The sidebar's Activity block counts turns and tools and shows the last tool.", "Transcript with user messages on a grey bar, assistant replies, and tool cards for ls and read README.md; the sidebar shows 3 turns and 2 tools.")}
<p>For one-off scripted use there is <code>goshcoder run</code>. Note that <code>run</code> has <strong>no tools unless you pass <code>-tools</code></strong>:</p>
{code('''goshcoder run -m anthropic/claude-sonnet-5 -tools "explain this repository"''')}
""", audience="user", topic="interface tools", status="runtime"))

    return chapter("getting-started", "Getting started", '<p class="lead">Install GoshCoder, connect a model provider and run your first session.</p>', "\n".join(u))
