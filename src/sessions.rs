//! Command-line session inspection, export, import, and garbage collection.
//!
//! These commands use the same pi-compatible store as the interactive runtime,
//! so a session created by the Rust client remains inspectable even when it is
//! opened from another process or originated in an older pi installation.

use std::{
    error::Error,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use time::{OffsetDateTime, format_description::FormatItem, macros::format_description};

use crate::{
    config, export_html,
    llm::{self, ContentBlock},
    sessionlog::{self, ListOptions, SessionInfo, Store, Tree},
};

const MINUTE_FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day] [hour]:[minute] UTC");
const SECOND_FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second] UTC");

pub fn command(args: &[String]) -> Result<(), Box<dyn Error>> {
    let cwd = std::env::current_dir()?;
    let store = Store::new(config::sessions_dir());
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut confirm = terminal_confirmation;
    run_with_confirmation(&store, &cwd, args, &mut stdout, &mut stderr, &mut confirm)
}

/// Asks on the terminal; anything but y/yes declines, and so does a stdin
/// that is not a terminal, where `--yes` is the way to confirm.
fn terminal_confirmation(question: &str) -> io::Result<bool> {
    use std::io::{BufRead, IsTerminal};
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    let mut stderr = io::stderr();
    write!(stderr, "{question} [y/N] ")?;
    stderr.flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Runs a session command against an explicit store, declining every
/// confirmation (destructive commands then need `--yes`). Keeping the command
/// dependency-injected makes its data-loss protections directly testable.
pub fn run(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    run_with_confirmation(store, cwd, args, output, diagnostics, &mut |_| Ok(false))
}

/// [`run`] with the question destructive commands ask before acting.
pub fn run_with_confirmation(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
    confirm: &mut dyn FnMut(&str) -> io::Result<bool>,
) -> Result<(), Box<dyn Error>> {
    match args.split_first() {
        None => list(store, cwd, &[], output, diagnostics),
        // `goshcoder sessions --all`: with no subcommand named, flags are
        // the list's, which is what the list's own hint tells people to type.
        Some((flag, _)) if flag.starts_with('-') => list(store, cwd, args, output, diagnostics),
        Some((subcommand, rest)) => match subcommand.as_str() {
            "list" => list(store, cwd, rest, output, diagnostics),
            "show" => show(store, cwd, rest, output, diagnostics),
            "rm" | "remove" | "delete" => remove(store, cwd, rest, diagnostics, confirm),
            "gc" => gc(store, cwd, rest, output, diagnostics),
            "export" => export(store, cwd, rest, output, diagnostics),
            "import" => import(store, cwd, rest, output, diagnostics),
            "share" => share(store, cwd, rest, output, diagnostics),
            other => Err(format!(
                "unknown sessions subcommand {other:?}; use list, show, rm, gc, export, import or share"
            )
            .into()),
        },
    }
}

fn list(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let mut all_workspaces = false;
    for argument in args {
        match argument.as_str() {
            "--all" | "-all" | "-a" => all_workspaces = true,
            _ => return Err(format!("unknown flag {argument:?} for sessions list").into()),
        }
    }
    let sessions = store.list(
        cwd,
        ListOptions {
            all_workspaces,
            ..ListOptions::default()
        },
    )?;
    if sessions.is_empty() {
        if all_workspaces {
            writeln!(diagnostics, "no sessions recorded yet")?;
        } else {
            writeln!(
                diagnostics,
                "no sessions for {} (use --all to see every workspace)",
                cwd.display()
            )?;
        }
        return Ok(());
    }

    for (info, short_id) in sessions.iter().zip(sessionlog::short_ids(&sessions)) {
        let marker = if info.locked { "*" } else { " " };
        write!(
            output,
            "{marker} {short_id}  {}  {:>3} msg",
            format_time(info.modified, false),
            info.messages,
        )?;
        if info.cleared > 0 {
            write!(output, " (+{} cleared)", info.cleared)?;
        }
        writeln!(output, "  {}", clean(info.title()))?;
        if all_workspaces {
            writeln!(output, "     {}", clean(&info.cwd))?;
        }
    }
    if sessions.iter().any(|info| info.locked) {
        writeln!(diagnostics, "* open in another window")?;
    }
    Ok(())
}

fn show(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let mut full = false;
    let mut reference = None;
    for argument in args {
        match argument.as_str() {
            "--full" | "-full" => full = true,
            _ if reference.is_none() => reference = Some(argument.as_str()),
            _ => return Err("sessions show takes one session".into()),
        }
    }
    let reference =
        reference.ok_or_else(|| "sessions show needs a session id, prefix, or path".to_owned())?;
    let info = store.resolve(cwd, reference)?;
    let (tree, header, report) = store.load(&info.path)?;

    writeln!(output, "id        {}", info.id)?;
    writeln!(output, "path      {}", info.path.display())?;
    writeln!(output, "workspace {}", clean(&header.cwd))?;
    if !info.name.is_empty() {
        writeln!(output, "name      {}", clean(&info.name))?;
    }
    if let Some(parent) = header.parent_session.filter(|parent| !parent.is_empty()) {
        writeln!(output, "forked    {parent}")?;
    }
    writeln!(
        output,
        "created   {}",
        info.created
            .map(|created| created.format(SECOND_FORMAT).unwrap_or_default())
            .unwrap_or_else(|| format_time(info.modified, true))
    )?;
    writeln!(output, "modified  {}", format_time(info.modified, true))?;
    write!(output, "messages  {}", info.messages)?;
    if info.cleared > 0 {
        write!(output, " (+{} before the last clear)", info.cleared)?;
    }
    writeln!(output)?;
    writeln!(output, "size      {}", human_bytes(info.size))?;
    if info.locked {
        writeln!(output, "state     open in {}", info.owner)?;
    }
    if report.migrated {
        writeln!(
            output,
            "format    v{}, read as v{} (fork it to continue)",
            report.source_version,
            sessionlog::FORMAT_VERSION
        )?;
    }
    for warning in report.warnings {
        writeln!(diagnostics, "warning: {warning}")?;
    }
    if full {
        writeln!(
            diagnostics,
            "{} entries on the full path",
            tree.path(None).len()
        )?;
    }
    writeln!(output)?;
    render_transcript(&tree, full, output)?;
    Ok(())
}

fn remove(
    store: &Store,
    cwd: &Path,
    args: &[String],
    diagnostics: &mut dyn Write,
    confirm: &mut dyn FnMut(&str) -> io::Result<bool>,
) -> Result<(), Box<dyn Error>> {
    let yes = args
        .iter()
        .any(|argument| matches!(argument.as_str(), "--yes" | "-yes" | "-y"));
    let references = args
        .iter()
        .filter(|argument| !matches!(argument.as_str(), "--yes" | "-yes" | "-y"))
        .collect::<Vec<_>>();
    if references.is_empty() {
        return Err("sessions rm needs at least one session id, prefix, or path".into());
    }
    // Everything is resolved before anything is deleted, so a typo in the
    // third reference cannot leave the first two half-done.
    let workspace = sessionlog::try_absolute_path(cwd)?;
    let mut doomed = Vec::new();
    let mut failures = Vec::new();
    for reference in references {
        match store.resolve(cwd, reference) {
            // `resolve` retries a prefix across every workspace when this one
            // has no match. Deleting is not the place for that: a short or
            // mistyped prefix could remove another project's session. A full
            // id or a path still reaches any workspace.
            Ok(info)
                if info.id != *reference
                    && !reference.ends_with(".jsonl")
                    && !reference.contains(['/', '\\'])
                    && Path::new(&info.cwd) != workspace =>
            {
                failures.push(format!(
                    "{reference}: only matches {} in another workspace ({}); pass its full id or path to delete it",
                    info.short_id(),
                    info.cwd
                ));
            }
            Ok(info) => doomed.push(info),
            Err(error) => failures.push(format!("{reference}: {error}")),
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("; ").into());
    }
    if !yes {
        for info in &doomed {
            writeln!(diagnostics, "{}  {}", info.short_id(), clean(info.title()))?;
        }
        if !confirm(&format!(
            "Delete {} session(s)? This cannot be undone.",
            doomed.len()
        ))? {
            return Err("nothing was deleted; confirm at the prompt or pass --yes".into());
        }
    }
    for info in doomed {
        match store.remove(&info) {
            Ok(()) => writeln!(
                diagnostics,
                "removed {}  {}",
                info.short_id(),
                clean(info.title())
            )?,
            Err(error) => failures.push(format!("{}: {error}", info.short_id())),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; ").into())
    }
}

fn export(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let mut format = None;
    let mut reference = None;
    let mut destination = None;
    for argument in args {
        match argument.as_str() {
            "--jsonl" | "-jsonl" => format = Some(ExportFormat::Jsonl),
            "--md" | "-md" | "--markdown" => format = Some(ExportFormat::Markdown),
            "--html" | "-html" => format = Some(ExportFormat::Html),
            _ if reference.is_none() => reference = Some(argument.as_str()),
            _ if destination.is_none() => destination = Some(argument.as_str()),
            _ => return Err("sessions export takes one session and one output path".into()),
        }
    }
    let reference = reference
        .ok_or_else(|| "sessions export needs a session id, prefix, or path".to_owned())?;
    // Without a flag the output name decides, as pi's `/export` does; a
    // stream gets the lossless JSONL.
    let format = format.unwrap_or_else(|| {
        destination
            .filter(|destination| *destination != "-")
            .map(|destination| ExportFormat::for_destination(Path::new(destination)))
            .unwrap_or(ExportFormat::Jsonl)
    });
    let info = store.resolve(cwd, reference)?;
    let content = export_content(store, &info, format)?;
    match destination {
        None | Some("-") => output.write_all(&content)?,
        Some(destination) => {
            // The export carries the whole transcript, so it gets the same
            // owner-only mode as the session log.
            write_export(Path::new(destination), &content)?;
            writeln!(diagnostics, "exported {} to {destination}", info.short_id())?;
        }
    }
    Ok(())
}

fn import(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let [source] = args else {
        return Err("sessions import needs exactly one .jsonl path".into());
    };
    let source = store
        .resolve(cwd, source)
        .map_err(|error| format!("read {source}: {error}"))?;
    let mut writer = store.fork(&source, None, cwd)?;
    let path = writer.path().to_path_buf();
    let id = writer.id().to_owned();
    writer.close()?;
    writeln!(diagnostics, "imported as {}", short_id(&id))?;
    writeln!(output, "{}", path.display())?;
    Ok(())
}

fn gc(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let mut older_than = None;
    let mut keep_named = false;
    let mut apply = false;
    let mut all_workspaces = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--all" | "-all" | "-a" => all_workspaces = true,
            "--older-than" | "-older-than" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err("--older-than needs a duration like 30d".into());
                };
                older_than = Some(value.as_str());
            }
            "--keep-named" | "-keep-named" => keep_named = true,
            "--yes" | "-yes" | "-y" => apply = true,
            other => return Err(format!("unknown flag {other:?} for sessions gc").into()),
        }
        index += 1;
    }
    let older_than = older_than
        .ok_or_else(|| "sessions gc needs --older-than, e.g. --older-than 30d".to_owned())?;
    let cutoff = age_cutoff(older_than)?;
    // This workspace only, like `sessions list`; `--all` widens it.
    let doomed = store
        .list(
            cwd,
            ListOptions {
                all_workspaces,
                ..ListOptions::default()
            },
        )?
        .into_iter()
        .filter(|info| info.modified <= cutoff && !info.locked)
        .filter(|info| !keep_named || info.name.is_empty())
        .collect::<Vec<_>>();
    if doomed.is_empty() {
        writeln!(diagnostics, "nothing to remove")?;
        return Ok(());
    }
    let freed = doomed.iter().map(|info| info.size).sum::<u64>();
    for info in &doomed {
        writeln!(
            output,
            "{}  {}  {}",
            info.short_id(),
            format_time(info.modified, false),
            clean(info.title())
        )?;
    }
    writeln!(
        diagnostics,
        "{} session(s), {}, {}",
        doomed.len(),
        human_bytes(freed),
        if all_workspaces {
            "across all workspaces"
        } else {
            "in this workspace (--all for every workspace)"
        }
    )?;
    if !apply {
        writeln!(
            diagnostics,
            "nothing was deleted; re-run with --yes to apply"
        )?;
        return Ok(());
    }
    for info in &doomed {
        if let Err(error) = store.remove(info) {
            writeln!(diagnostics, "skipped {}: {error}", info.short_id())?;
        }
    }
    Ok(())
}

/// The shapes a session can be exported in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    Jsonl,
    Markdown,
    Html,
}

impl ExportFormat {
    /// Picks the format from an output name: `.jsonl` keeps the lossless
    /// log, `.md` writes Markdown, anything else (pi's default) is HTML.
    pub fn for_destination(destination: &Path) -> Self {
        match destination
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("jsonl") | Some("json") => Self::Jsonl,
            Some("md") | Some("markdown") => Self::Markdown,
            _ => Self::Html,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Markdown => "md",
            Self::Html => "html",
        }
    }
}

/// Renders one session in the requested format.
pub fn export_content(
    store: &Store,
    info: &SessionInfo,
    format: ExportFormat,
) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(match format {
        ExportFormat::Jsonl => fs::read(&info.path)?,
        ExportFormat::Markdown => {
            let (tree, header, _) = store.load(&info.path)?;
            export_markdown(info, &header, &tree).into_bytes()
        }
        ExportFormat::Html => {
            let (tree, header, _) = store.load(&info.path)?;
            export_html(info, &header, &tree).into_bytes()
        }
    })
}

/// Exports a session to `destination` with the session log's owner-only
/// mode, returning the path written.
pub fn export_to_file(
    store: &Store,
    info: &SessionInfo,
    format: ExportFormat,
    destination: &Path,
) -> Result<(), Box<dyn Error>> {
    let content = export_content(store, info, format)?;
    write_export(destination, &content)
}

/// Writes an export with the session log's owner-only mode, naming a missing
/// directory instead of reporting a bare "No such file or directory".
fn write_export(destination: &Path, content: &[u8]) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && !parent.is_dir()
    {
        return Err(format!(
            "cannot export to {}: the directory {} does not exist",
            destination.display(),
            parent.display()
        )
        .into());
    }
    sessionlog::write_private(destination, content)?;
    Ok(())
}

/// Where a bare `/export` writes: `<agent dir>/exports/`, created owner-only.
///
/// pi writes into the working directory, but an export carries every file
/// the agent read and every command's output, and a workspace is exactly
/// where `git add -A` would pick it up.
pub fn default_export_directory(agent_dir: &Path) -> io::Result<PathBuf> {
    let directory = agent_dir.join("exports");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(&directory)?;
    Ok(directory)
}

/// pi names its exports `pi-session-<id>.html`; this follows suit.
pub fn default_export_name(info: &SessionInfo, format: ExportFormat) -> String {
    format!(
        "goshcoder-session-{}.{}",
        info.short_id(),
        format.extension()
    )
}

/// Where a shared session ends up and how to view it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShareOutcome {
    pub gist_url: String,
    pub viewer_url: Option<String>,
}

impl ShareOutcome {
    pub fn render(&self) -> String {
        let mut lines = vec![format!("Secret gist: {}", self.gist_url)];
        match &self.viewer_url {
            Some(viewer) => lines.push(format!("Share URL: {viewer}")),
            None => lines.push(
                "Open the gist's raw file in a browser, or set GOSHCODER_SHARE_VIEWER_URL to a viewer that renders a gist by id."
                    .to_owned(),
            ),
        }
        lines.join("\n")
    }
}

/// The text shown before anything leaves the machine.
pub fn share_warning(info: &SessionInfo) -> String {
    let title = if info.title() == info.id {
        info.short_id()
    } else {
        info.title()
    };
    format!(
        "Sharing uploads the whole transcript of {title} ({} messages, everything the agent read included) as a secret GitHub gist under your `gh` account. Secret gists are unlisted, not private: anyone with the link can read them.",
        info.messages
    )
}

/// Why a session cannot be shared before `gh` is even asked, if it cannot.
pub fn share_refusal(info: &SessionInfo) -> Option<&'static str> {
    (info.messages == 0).then_some("Nothing to share yet: this conversation has no messages.")
}

/// Uploads the session's HTML export as a secret gist through the GitHub
/// CLI, the way pi's `/share` does. The caller has already confirmed the
/// upload with the user.
pub fn share_session(store: &Store, info: &SessionInfo) -> Result<ShareOutcome, Box<dyn Error>> {
    if let Some(refusal) = share_refusal(info) {
        return Err(refusal.into());
    }
    let status = Command::new("gh")
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => {}
        Ok(_) => return Err("GitHub CLI is not logged in. Run `gh auth login` first.".into()),
        Err(_) => {
            return Err(
                "GitHub CLI (gh) is not installed. Install it from https://cli.github.com/".into(),
            );
        }
    }

    let content = export_content(store, info, ExportFormat::Html)?;
    let directory = std::env::temp_dir().join(format!(
        "goshcoder-share-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    }
    let file = directory.join(default_export_name(info, ExportFormat::Html));
    let result = (|| -> Result<ShareOutcome, Box<dyn Error>> {
        sessionlog::write_private(&file, &content)?;
        let output = Command::new("gh")
            .args(["gist", "create", "--public=false"])
            .arg(&file)
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr = stderr.trim();
            return Err(format!(
                "Failed to create gist: {}",
                if stderr.is_empty() {
                    "unknown error"
                } else {
                    stderr
                }
            )
            .into());
        }
        let gist_url = String::from_utf8_lossy(&output.stdout)
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| line.starts_with("https://"))
            .map(str::to_owned)
            .ok_or("Failed to parse the gist URL from gh output")?;
        let gist_id = gist_url.rsplit('/').next().unwrap_or_default().to_owned();
        let viewer_url = std::env::var(SHARE_VIEWER_ENV)
            .ok()
            .map(|base| base.trim().to_owned())
            .filter(|base| !base.is_empty() && !gist_id.is_empty())
            .map(|base| format!("{base}#{gist_id}"));
        Ok(ShareOutcome {
            gist_url,
            viewer_url,
        })
    })();
    let _ = fs::remove_dir_all(&directory);
    result
}

/// A viewer that renders a gist given its id after `#`, like pi's
/// `PI_SHARE_VIEWER_URL`. Unset by default: the exported page is
/// self-contained, so the gist itself is the artifact.
pub const SHARE_VIEWER_ENV: &str = "GOSHCODER_SHARE_VIEWER_URL";

fn share(
    store: &Store,
    cwd: &Path,
    args: &[String],
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
) -> Result<(), Box<dyn Error>> {
    let mut confirmed = false;
    let mut reference = None;
    for argument in args {
        match argument.as_str() {
            "--yes" | "-y" | "-yes" => confirmed = true,
            _ if reference.is_none() => reference = Some(argument.as_str()),
            _ => return Err("sessions share takes one session and --yes".into()),
        }
    }
    let reference =
        reference.ok_or_else(|| "sessions share needs a session id, prefix, or path".to_owned())?;
    let info = store.resolve(cwd, reference)?;
    if !confirmed {
        writeln!(diagnostics, "{}", share_warning(&info))?;
        return Err("re-run with --yes to upload".into());
    }
    let outcome = share_session(store, &info)?;
    writeln!(output, "{}", outcome.render())?;
    Ok(())
}

fn render_transcript(tree: &Tree, full: bool, output: &mut dyn Write) -> io::Result<()> {
    let entries = if full {
        tree.path(None)
    } else {
        tree.context_path(None)
    };
    if entries.is_empty() {
        writeln!(output, "The transcript is empty.")?;
        return Ok(());
    }
    writeln!(output, "transcript")?;
    for entry in entries {
        match entry.kind.as_str() {
            sessionlog::TYPE_COMPACTION => {
                writeln!(output, "· compacted {}", one_line(&entry.summary, 120))?;
            }
            sessionlog::TYPE_MESSAGE => {
                let Some(value) = entry.message.as_ref() else {
                    continue;
                };
                match serde_json::from_value::<llm::Message>(value.clone()) {
                    Ok(message) => writeln!(
                        output,
                        "· {:<10} {}",
                        message.role(),
                        one_line(&message.text_preview(), 120)
                    )?,
                    Err(error) => writeln!(output, "· unreadable entry {}: {error}", entry.id)?,
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn export_markdown(info: &SessionInfo, header: &sessionlog::Header, tree: &Tree) -> String {
    let mut markdown = format!(
        "# {}\n\n- Session: `{}`\n- Workspace: `{}`\n- Started: {}\n\n",
        info.title(),
        info.id,
        header.cwd,
        info.created
            .map(|time| time.format(SECOND_FORMAT).unwrap_or_default())
            .unwrap_or_else(|| format_time(info.modified, true))
    );
    for entry in tree.context_path(None) {
        match entry.kind.as_str() {
            sessionlog::TYPE_COMPACTION => {
                markdown.push_str(&format!(
                    "---\n\n**Context compacted** ({} tokens before)\n\n{}\n\n",
                    entry.tokens_before, entry.summary
                ));
            }
            sessionlog::TYPE_MESSAGE => {
                let Some(value) = entry.message.as_ref() else {
                    continue;
                };
                let Ok(message) = serde_json::from_value::<llm::Message>(value.clone()) else {
                    continue;
                };
                match message {
                    llm::Message::User(message) => {
                        markdown.push_str("## User\n\n");
                        markdown.push_str(&user_text(&message));
                        markdown.push_str("\n\n");
                    }
                    llm::Message::Assistant(message) => {
                        markdown.push_str("## Assistant\n\n");
                        for block in &message.content {
                            match block {
                                ContentBlock::Text(text) => {
                                    markdown.push_str(text.text.trim());
                                    markdown.push_str("\n\n");
                                }
                                ContentBlock::ToolCall(call) => {
                                    markdown.push_str(&format!("> called `{}`\n\n", call.name));
                                }
                                ContentBlock::Thinking(_) | ContentBlock::Image(_) => {}
                            }
                        }
                    }
                    llm::Message::ToolResult(message) => {
                        let suffix = if message.is_error { " (error)" } else { "" };
                        markdown
                            .push_str(&format!("> `{}` returned{suffix}\n\n", message.tool_name));
                    }
                }
            }
            _ => {}
        }
    }
    markdown
}

fn export_html(info: &SessionInfo, header: &sessionlog::Header, tree: &Tree) -> String {
    export_html::render_document(
        &export_html::Meta {
            title: info.title().to_owned(),
            id: info.id.clone(),
            cwd: header.cwd.clone(),
            started: info
                .created
                .map(|time| time.format(SECOND_FORMAT).unwrap_or_default())
                .unwrap_or_else(|| format_time(info.modified, true)),
            generator: format!("GoshCoder {}", env!("CARGO_PKG_VERSION")),
        },
        tree,
    )
}

fn age_cutoff(value: &str) -> Result<SystemTime, Box<dyn Error>> {
    let value = value.trim();
    let mut characters = value.chars();
    let Some(unit) = characters.next_back() else {
        return Err("empty duration".into());
    };
    let number = characters
        .as_str()
        .parse::<u64>()
        .map_err(|_| format!("cannot read {value:?} as an age; use a form like 30d or 6w"))?;
    let seconds = match unit {
        'd' => number.checked_mul(24 * 60 * 60),
        'w' => number.checked_mul(7 * 24 * 60 * 60),
        _ => None,
    }
    .ok_or_else(|| format!("cannot read {value:?} as an age; use a form like 30d or 6w"))?;
    SystemTime::now()
        .checked_sub(Duration::from_secs(seconds))
        .ok_or_else(|| format!("cannot read {value:?} as an age; use a form like 30d or 6w").into())
}

fn format_time(value: SystemTime, seconds: bool) -> String {
    let value = OffsetDateTime::from(value);
    value
        .format(if seconds {
            SECOND_FORMAT
        } else {
            MINUTE_FORMAT
        })
        .unwrap_or_else(|_| "unknown time".to_owned())
}

fn short_id(id: &str) -> &str {
    sessionlog::short_id(id)
}

/// Text from a session file on its way to the terminal. Transcripts hold
/// whatever a model or a tool produced, so escape sequences (clipboard
/// writes, title changes, cursor movement) are removed first.
fn clean(value: &str) -> String {
    crate::markdown::sanitize_terminal_text(value)
}

fn one_line(value: &str, limit: usize) -> String {
    let value = clean(value);
    let value = value.split(['\r', '\n']).next().unwrap_or_default().trim();
    let mut characters = value.chars();
    let short = characters.by_ref().take(limit).collect::<String>();
    if characters.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn user_text(message: &llm::UserMessage) -> String {
    match &message.content {
        llm::UserContent::Text(text) => text.clone(),
        llm::UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(ContentBlock::plain_text)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn human_bytes(size: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{size} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_session_is_not_offered_for_sharing() {
        let mut info = SessionInfo {
            id: "01a11c54-4a5d-7490-99dc-ac9661669796".to_owned(),
            path: PathBuf::new(),
            cwd: String::new(),
            name: String::new(),
            first_message: String::new(),
            created: None,
            modified: std::time::SystemTime::UNIX_EPOCH,
            messages: 0,
            cleared: 0,
            size: 0,
            search_text: String::new(),
            locked: false,
            owner: Default::default(),
        };
        assert!(share_refusal(&info).is_some());
        let store = Store::new(std::env::temp_dir().join("goshcoder-share-refusal"));
        assert!(
            share_session(&store, &info).is_err(),
            "refused before gh runs"
        );
        info.messages = 2;
        assert!(share_refusal(&info).is_none());
        // An untitled session is named by its short id, not the whole UUID.
        assert!(share_warning(&info).contains("of 01a11c54-4a5d ("));
    }
    use crate::sessionlog::{Entry, TYPE_MESSAGE};
    use std::path::PathBuf;

    fn temp_root(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "goshcoder-rust-sessions-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    fn assistant(text: &str) -> Entry {
        Entry {
            kind: TYPE_MESSAGE.to_owned(),
            message: Some(serde_json::json!({
                "role": "assistant",
                "content": [{"type": "text", "text": text}],
                "api": "test",
                "provider": "test",
                "model": "test",
                "usage": {},
                "stopReason": "stop",
                "timestamp": 1
            })),
            ..Entry::default()
        }
    }

    /// The list says to type `--all` for every workspace, so that has to
    /// work as typed, with or without `list` before it.
    #[test]
    fn the_flag_the_list_tells_people_to_use_works_without_naming_the_list() {
        let root = temp_root("all-flag");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(root.join("elsewhere"), None, "session-elsewhere")
            .expect("create");
        writer
            .append(assistant("work in another place"))
            .expect("append");
        writer.close().expect("close");
        let here = root.join("here");

        let listed = |arguments: &[&str]| {
            let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
            let arguments = arguments
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect::<Vec<_>>();
            run(&store, &here, &arguments, &mut output, &mut diagnostics).map(|()| {
                (
                    String::from_utf8(output).expect("text"),
                    String::from_utf8(diagnostics).expect("text"),
                )
            })
        };
        let (_, hint) = listed(&[]).expect("lists");
        assert!(hint.contains("use --all to see every workspace"), "{hint}");
        let (bare, _) = listed(&["--all"]).expect("the flag alone");
        assert!(bare.contains("session-elsewhere"), "{bare}");
        let (named, _) = listed(&["list", "--all"]).expect("the flag with the subcommand");
        assert_eq!(bare, named);
        assert!(listed(&["--nope"]).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn list_show_and_markdown_export_use_the_same_session_store() {
        let root = temp_root("commands");
        let workspace = root.join("workspace");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(&workspace, None, "session-command")
            .expect("create");
        writer.append(assistant("completed work")).expect("append");
        writer.close().expect("close");

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        run(
            &store,
            &workspace,
            &["list".to_owned()],
            &mut output,
            &mut diagnostics,
        )
        .expect("list");
        assert!(String::from_utf8_lossy(&output).contains("session-command"));

        output.clear();
        run(
            &store,
            &workspace,
            &["show".to_owned(), "session-command".to_owned()],
            &mut output,
            &mut diagnostics,
        )
        .expect("show");
        assert!(String::from_utf8_lossy(&output).contains("transcript"));

        let export_path = root.join("session.md");
        run(
            &store,
            &workspace,
            &[
                "export".to_owned(),
                "--md".to_owned(),
                "session-command".to_owned(),
                export_path.display().to_string(),
            ],
            &mut output,
            &mut diagnostics,
        )
        .expect("export");
        assert!(
            fs::read_to_string(export_path)
                .expect("read export")
                .contains("completed work")
        );
        fs::remove_dir_all(root).expect("clean test root");
    }

    #[test]
    fn rm_asks_first_and_never_deletes_another_workspace_by_prefix() {
        let root = temp_root("rm");
        let here = root.join("here");
        let there = root.join("there");
        let store = Store::new(root.join("sessions"));
        for (workspace, id) in [(&here, "alpha-session-1"), (&there, "beta-session-1")] {
            let mut writer = store.create_with_id(workspace, None, id).expect("create");
            writer.append(assistant("work")).expect("append");
            writer.close().expect("close");
        }
        let exists = |id: &str| store.resolve(&here, id).is_ok();
        let args = |items: &[&str]| {
            items
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>()
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();

        // A prefix that only matches elsewhere is refused, even with --yes.
        let error = run(
            &store,
            &here,
            &args(&["rm", "beta", "--yes"]),
            &mut output,
            &mut diagnostics,
        )
        .expect_err("cross-workspace prefix")
        .to_string();
        assert!(error.contains("another workspace"), "{error}");
        assert!(exists("beta-session-1"));

        // Declined (non-interactive `run`), then confirmed.
        let error = run(
            &store,
            &here,
            &args(&["rm", "alpha"]),
            &mut output,
            &mut diagnostics,
        )
        .expect_err("unconfirmed")
        .to_string();
        assert!(error.contains("nothing was deleted"), "{error}");
        assert!(exists("alpha-session-1"));
        let mut asked = Vec::new();
        run_with_confirmation(
            &store,
            &here,
            &args(&["rm", "alpha"]),
            &mut output,
            &mut diagnostics,
            &mut |question| {
                asked.push(question.to_owned());
                Ok(true)
            },
        )
        .expect("confirmed rm");
        assert_eq!(asked.len(), 1);
        assert!(!exists("alpha-session-1"));

        // A full id still reaches another workspace.
        run(
            &store,
            &here,
            &args(&["rm", "beta-session-1", "--yes"]),
            &mut output,
            &mut diagnostics,
        )
        .expect("full id");
        assert!(!exists("beta-session-1"));
        fs::remove_dir_all(root).expect("clean test root");
    }

    #[test]
    fn gc_covers_this_workspace_unless_asked_for_all() {
        let root = temp_root("gc");
        let here = root.join("here");
        let there = root.join("there");
        let store = Store::new(root.join("sessions"));
        for (workspace, id) in [(&here, "gc-here"), (&there, "gc-there")] {
            let mut writer = store.create_with_id(workspace, None, id).expect("create");
            writer.append(assistant("work")).expect("append");
            writer.close().expect("close");
        }
        let gc = |workspace: &Path, all: bool| {
            let mut args = vec!["gc", "--older-than", "0d", "--yes"];
            if all {
                args.push("--all");
            }
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            run(&store, workspace, &args, &mut Vec::new(), &mut Vec::new()).expect("gc");
        };
        gc(&here, false);
        assert!(store.resolve(&here, "gc-here").is_err());
        assert!(
            store.resolve(&there, "gc-there").is_ok(),
            "other workspace kept"
        );
        gc(&here, true);
        assert!(store.resolve(&there, "gc-there").is_err());
        fs::remove_dir_all(root).expect("clean test root");
    }

    #[test]
    fn exporting_into_a_missing_directory_names_it() {
        let root = temp_root("export-missing");
        let missing = root.join("no-such-dir").join("out.html");
        let error = write_export(&missing, b"x")
            .expect_err("missing directory")
            .to_string();
        assert!(error.contains("does not exist"), "{error}");
        assert!(error.contains("no-such-dir"), "{error}");
    }

    #[test]
    fn html_export_follows_the_flag_or_the_output_extension() {
        let root = temp_root("html-export");
        let workspace = root.join("workspace");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(&workspace, None, "html-session")
            .expect("create");
        writer
            .append(assistant("**bold** answer <tag>"))
            .expect("append");
        writer.close().expect("close");

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let by_flag = root.join("by-flag.txt");
        run(
            &store,
            &workspace,
            &[
                "export".to_owned(),
                "--html".to_owned(),
                "html-session".to_owned(),
                by_flag.display().to_string(),
            ],
            &mut output,
            &mut diagnostics,
        )
        .expect("export by flag");
        let html = fs::read_to_string(&by_flag).expect("read export");
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<strong>bold</strong> answer &lt;tag&gt;"));
        assert!(!html.contains("<script"));
        assert!(html.contains("html-session"));

        let by_extension = root.join("by-extension.HTML");
        run(
            &store,
            &workspace,
            &[
                "export".to_owned(),
                "html-session".to_owned(),
                by_extension.display().to_string(),
            ],
            &mut output,
            &mut diagnostics,
        )
        .expect("export by extension");
        assert!(
            fs::read_to_string(&by_extension)
                .expect("read export")
                .starts_with("<!DOCTYPE html>")
        );

        // A stream without a flag stays the lossless log.
        output.clear();
        run(
            &store,
            &workspace,
            &["export".to_owned(), "html-session".to_owned()],
            &mut output,
            &mut diagnostics,
        )
        .expect("export to stdout");
        assert!(String::from_utf8_lossy(&output).starts_with("{\"type\":\"session\""));

        assert_eq!(
            ExportFormat::for_destination(Path::new("notes.md")),
            ExportFormat::Markdown
        );
        assert_eq!(
            ExportFormat::for_destination(Path::new("copy.jsonl")),
            ExportFormat::Jsonl
        );
        assert_eq!(
            ExportFormat::for_destination(Path::new("page")),
            ExportFormat::Html
        );
        let info = store.resolve(&workspace, "html-session").expect("resolve");
        assert_eq!(
            default_export_name(&info, ExportFormat::Html),
            format!("goshcoder-session-{}.html", info.short_id())
        );
        fs::remove_dir_all(root).expect("clean test root");
    }

    #[test]
    fn share_refuses_to_upload_without_confirmation() {
        let root = temp_root("share");
        let workspace = root.join("workspace");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(&workspace, None, "share-session")
            .expect("create");
        writer.append(assistant("private")).expect("append");
        writer.close().expect("close");

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let error = run(
            &store,
            &workspace,
            &["share".to_owned(), "share-session".to_owned()],
            &mut output,
            &mut diagnostics,
        )
        .expect_err("no upload without --yes");
        assert!(error.to_string().contains("--yes"));
        let warning = String::from_utf8_lossy(&diagnostics);
        assert!(warning.contains("secret GitHub gist"));
        assert!(warning.contains("anyone with the link"));
        assert!(output.is_empty());
        fs::remove_dir_all(root).expect("clean test root");
    }

    #[test]
    fn age_cutoff_requires_explicit_day_or_week_units() {
        assert!(age_cutoff("30d").is_ok());
        assert!(age_cutoff("6w").is_ok());
        assert!(age_cutoff("30").is_err());
        assert!(age_cutoff("tomorrow").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn exports_are_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("export-mode");
        let workspace = root.join("workspace");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(&workspace, None, "private-export")
            .expect("create");
        writer.append(assistant("secret work")).expect("append");
        writer.close().expect("close");

        let export_path = root.join("session.jsonl");
        run(
            &store,
            &workspace,
            &[
                "export".to_owned(),
                "private-export".to_owned(),
                export_path.display().to_string(),
            ],
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect("export");
        assert_eq!(
            fs::metadata(&export_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        fs::remove_dir_all(root).expect("clean test root");
    }
}
