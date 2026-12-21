//! Which MCP servers the user has: the `mcp.json` in the agent directory and,
//! in a project the user trusts, the project's `.mcp.json`. Both have the
//! shape other MCP hosts read:
//!
//! ```json
//! {"mcpServers": {
//!   "files":  {"command": "npx", "args": ["-y", "some-server"], "env": {"K": "V"}, "cwd": "..."},
//!   "search": {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${TOKEN}"}}
//! }}
//! ```
//!
//! This module only reads and edits those files and says what each entry
//! comes to. Starting a server is [`crate::mcp`]'s business, and nothing
//! here prints a value from `env` or `headers`: the names are all that is
//! ever shown.
//!
//! A project's file is code a repository chose to have run, so it is read
//! only once the project is trusted (`/trust`), exactly like the project's
//! own `SYSTEM.md`, prompts, skills and advisor settings.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Map, Value, json};

use crate::{config, resources};

/// The user's file, in the agent directory.
pub const USER_FILE: &str = "mcp.json";
/// A project's file, in the workspace or at the repository root.
pub const PROJECT_FILE: &str = ".mcp.json";
/// The longest server name.
pub const MAX_NAME_CHARS: usize = 64;
/// How long a server gets to start and list its tools.
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one tool call may take.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// The name of the helper the Claude Code driver adds to the servers it
/// hands Claude Code; a server of the user's may not take it.
pub const RESERVED_NAME: &str = crate::agents_relay::SERVER;
/// The desktop server GoshCoder runs itself as its `mcp` tool. An entry by
/// this name is never started a second time from here.
pub const BUILT_IN_NAME: &str = crate::computeruse::SERVER_NAME;

/// A configuration file larger than this is not read.
const MAX_CONFIG_BYTES: u64 = 1 << 20;
const MAX_START_TIMEOUT_SECONDS: f64 = 3_600.0;
const MAX_CALL_TIMEOUT_SECONDS: f64 = 86_400.0;

/// Whose file a server is in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    User,
    Project,
}

impl Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// How a server is reached, with every `${VAR}` already expanded.
#[derive(Clone, Eq, PartialEq)]
pub enum Transport {
    /// A program started as a child process, spoken to on its standard
    /// streams.
    Stdio {
        command: String,
        args: Vec<String>,
        /// Added to GoshCoder's own environment.
        env: BTreeMap<String, String>,
        /// Where it runs; the workspace when not given.
        cwd: Option<PathBuf>,
    },
    /// Streamable HTTP.
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// The older HTTP transport with a standing event stream.
    Sse {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

impl Transport {
    /// `stdio`, `http` or `sse`.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Stdio { .. } => "stdio",
            Self::Http { .. } => "http",
            Self::Sse { .. } => "sse",
        }
    }
}

/// One server that is set up to run: valid, enabled, and with nothing left
/// to expand. The values in it (arguments, `env`, `headers`, the URL) may
/// be secrets. They go to the server itself and to a coding agent the user
/// runs on this computer, and nowhere else; [`fmt::Debug`] shows names only.
#[derive(Clone, Eq, PartialEq)]
pub struct Server {
    pub name: String,
    pub transport: Transport,
    pub start_timeout: Duration,
    pub call_timeout: Duration,
}

impl fmt::Debug for Server {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown = formatter.debug_struct("Server");
        shown.field("name", &self.name);
        shown.field("transport", &self.transport.kind());
        match &self.transport {
            Transport::Stdio { args, env, .. } => {
                shown.field("args", &args.len());
                shown.field("env", &env.keys().collect::<Vec<_>>());
            }
            Transport::Http { headers, .. } | Transport::Sse { headers, .. } => {
                shown.field("headers", &headers.keys().collect::<Vec<_>>());
            }
        }
        shown.finish_non_exhaustive()
    }
}

/// What an entry of a file comes to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Standing {
    Enabled(Server),
    /// `"disabled": true`.
    Disabled,
    /// It cannot be used as written, and why: a name outside the grammar, a
    /// shape that is neither a command nor a URL, a variable that is not set.
    Invalid(String),
    /// A project's server by the name of one of the user's, which wins.
    Shadowed,
    /// The entry for the desktop server GoshCoder runs itself.
    BuiltIn,
}

/// What may be shown of an entry: never a value that could be a secret.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    /// `stdio`, `http`, `sse`, or empty when the entry has no shape.
    pub kind: String,
    /// The command as written, or the URL's host and path.
    pub target: String,
    /// How many arguments the command is given.
    pub args: usize,
    /// The names of the variables in `env`.
    pub env: Vec<String>,
    /// The names of the headers.
    pub headers: Vec<String>,
}

impl Summary {
    /// One line: `stdio npx (2 arguments) · env: A, B`.
    pub fn line(&self) -> String {
        let mut line = match (self.kind.is_empty(), self.target.is_empty()) {
            (true, _) => String::new(),
            (false, true) => self.kind.clone(),
            (false, false) => format!("{} {}", self.kind, self.target),
        };
        if self.args > 0 {
            line.push_str(&format!(
                " ({} argument{})",
                self.args,
                if self.args == 1 { "" } else { "s" }
            ));
        }
        for (label, names) in [("env", &self.env), ("headers", &self.headers)] {
            if !names.is_empty() {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&format!("{label}: {}", names.join(", ")));
            }
        }
        line
    }
}

/// One entry of `mcpServers`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub name: String,
    pub source: Source,
    pub standing: Standing,
    pub summary: Summary,
}

/// Where the two files are looked for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    /// The agent directory's `mcp.json`; `None` reads no user file (tests
    /// and embedders without an agent directory).
    pub user_file: Option<PathBuf>,
    /// The directory the session works in: relative `cwd`s start here.
    pub workspace: PathBuf,
    /// The directory the project's trust is recorded for.
    pub project_root: PathBuf,
    pub project_trusted: bool,
}

impl Paths {
    /// The paths of a session in `workspace`, from the agent directory and
    /// the user's trust list.
    pub fn for_workspace(agent_dir: Option<&Path>, workspace: &Path) -> Self {
        let project_root = resources::ResourcePaths::new(workspace, config::agent_dir())
            .map_or_else(|_| workspace.to_path_buf(), |paths| paths.project_root());
        Self {
            user_file: agent_dir.map(|directory| directory.join(USER_FILE)),
            workspace: workspace.to_path_buf(),
            project_trusted: config::is_project_trusted(&project_root),
            project_root,
        }
    }

    /// The project's file, when it has one: in the workspace, else at the
    /// repository root. Only looked for, never opened.
    pub fn project_file(&self) -> Option<PathBuf> {
        project_file(&self.workspace, &self.project_root)
    }
}

/// R48A-2-06: Verifies that a project `.mcp.json` candidate is a non-symlink regular file whose
/// canonical resolved path stays strictly contained within the canonical `project_root` (preventing
/// a symlinked `.mcp.json` inside a trusted repository from loading untrusted external MCP config).
fn validate_project_file_containment(candidate: &Path, project_root: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(candidate)
        .map_err(|err| format!("{} could not be inspected: {err}", candidate.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{}: refusing symlinked project MCP configuration for security.",
            candidate.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "{}: project MCP configuration is not a regular file.",
            candidate.display()
        ));
    }
    let canon_root = std::fs::canonicalize(project_root).map_err(|err| {
        format!(
            "cannot verify project MCP root `{}`: {err}",
            project_root.display()
        )
    })?;
    let canon_candidate = std::fs::canonicalize(candidate).map_err(|err| {
        format!(
            "cannot resolve project MCP file `{}`: {err}",
            candidate.display()
        )
    })?;
    if !canon_candidate.starts_with(&canon_root) {
        return Err(format!(
            "{}: resolves outside trusted project root `{}` and was ignored.",
            candidate.display(),
            canon_root.display()
        ));
    }
    Ok(())
}

/// See [`Paths::project_file`].
pub fn project_file(workspace: &Path, project_root: &Path) -> Option<PathBuf> {
    let mut candidates = vec![workspace.join(PROJECT_FILE)];
    if project_root != workspace {
        candidates.push(project_root.join(PROJECT_FILE));
    }
    candidates
        .into_iter()
        .find(|candidate| std::fs::symlink_metadata(candidate).is_ok())
}

/// Everything the two files say.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Loaded {
    /// The user's entries by name, then the project's.
    pub entries: Vec<Entry>,
    /// What is wrong with a file as a whole.
    pub warnings: Vec<String>,
    pub user_file: Option<PathBuf>,
    /// The project's file, when there is one, read or not.
    pub project_file: Option<PathBuf>,
    /// Whether the project's file was read. An untrusted project's is not
    /// opened at all.
    pub project_trusted: bool,
}

impl Loaded {
    /// The servers that are set up to run.
    pub fn servers(&self) -> Vec<Server> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.standing {
                Standing::Enabled(server) => Some(server.clone()),
                _ => None,
            })
            .collect()
    }

    /// The project's file, when it is there and was left unread.
    pub fn unread_project_file(&self) -> Option<&Path> {
        self.project_file
            .as_deref()
            .filter(|_| !self.project_trusted)
    }
}

/// Reads the user's file and, for a trusted project, the project's.
/// `lookup` reads the environment `${VAR}` expands from.
pub fn load(paths: &Paths, lookup: &dyn Fn(&str) -> Option<String>) -> Loaded {
    let mut loaded = Loaded {
        user_file: paths.user_file.clone(),
        project_file: paths.project_file(),
        project_trusted: paths.project_trusted,
        ..Loaded::default()
    };
    if let Some(file) = &paths.user_file {
        match read_servers(file) {
            Ok(servers) => {
                loaded.entries.extend(servers.iter().map(|(name, value)| {
                    entry(name, value, Source::User, &paths.workspace, lookup)
                }))
            }
            Err(problem) => loaded.warnings.extend(problem),
        }
    }
    if let Some(file) = loaded
        .project_file
        .clone()
        .filter(|_| paths.project_trusted)
    {
        if let Err(problem) = validate_project_file_containment(&file, &paths.project_root) {
            loaded.warnings.push(problem);
        } else {
            match read_servers(&file) {
                Ok(servers) => {
                    let users = loaded
                        .entries
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect::<Vec<_>>();
                    loaded.entries.extend(servers.iter().map(|(name, value)| {
                        let mut entry =
                            entry(name, value, Source::Project, &paths.workspace, lookup);
                        if users.contains(&entry.name) {
                            entry.standing = Standing::Shadowed;
                        }
                        entry
                    }));
                }
                Err(problem) => loaded.warnings.extend(problem),
            }
        }
    }
    loaded
}

/// The `mcpServers` of one file. A file that is not there has none; one
/// that cannot be used is the error (`None` when there is nothing to say).
fn read_servers(file: &Path) -> Result<Map<String, Value>, Option<String>> {
    let document = match read_document(file) {
        Ok(Some(document)) => document,
        Ok(None) => return Ok(Map::new()),
        Err(problem) => return Err(Some(problem)),
    };
    match document.get("mcpServers") {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(servers)) => Ok(servers.clone()),
        Some(_) => Err(Some(format!(
            "{}: \"mcpServers\" is not an object, so no server in it is used.",
            file.display()
        ))),
    }
}

/// A configuration file as a JSON object; `None` when there is no file.
fn read_document(file: &Path) -> Result<Option<Map<String, Value>>, String> {
    let opened = match File::open(file) {
        Ok(opened) => opened,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{} could not be read: {error}", file.display())),
    };
    let mut bytes = Vec::new();
    opened
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{} could not be read: {error}", file.display()))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!(
            "{} is larger than {} KiB and was not read.",
            file.display(),
            MAX_CONFIG_BYTES >> 10
        ));
    }
    // PowerShell puts a byte order mark before what it writes as UTF-8.
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Some(Map::new()));
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(document)) => Ok(Some(document)),
        Ok(_) => Err(format!("{} is not a JSON object.", file.display())),
        Err(error) => Err(format!("{} is not valid JSON: {error}", file.display())),
    }
}

/// Whether `name` can be a server's: 1 to 64 of `A-Z a-z 0-9 _ -`, and not
/// the one GoshCoder keeps for itself.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > MAX_NAME_CHARS
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(format!(
            "a server's name is 1 to {MAX_NAME_CHARS} letters, digits, `_` or `-`"
        ));
    }
    if name == RESERVED_NAME {
        return Err(format!(
            "the name `{RESERVED_NAME}` is kept for GoshCoder's own helper; choose another"
        ));
    }
    Ok(())
}

/// A name as it may be shown: one that is not in the grammar is cut short
/// and has everything but printable ASCII replaced.
fn shown_name(name: &str) -> String {
    name.chars()
        .take(MAX_NAME_CHARS)
        .map(|character| {
            if character.is_ascii_graphic() {
                character
            } else {
                '?'
            }
        })
        .collect()
}

fn entry(
    name: &str,
    value: &Value,
    source: Source,
    workspace: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Entry {
    let summary = summarize(value);
    let standing = if let Err(problem) = validate_name(name) {
        Standing::Invalid(problem)
    } else if name == BUILT_IN_NAME {
        Standing::BuiltIn
    } else {
        match value.get("disabled") {
            Some(Value::Bool(true)) => Standing::Disabled,
            None | Some(Value::Bool(false) | Value::Null) => {
                match server(name, value, workspace, lookup) {
                    Ok(server) => Standing::Enabled(server),
                    Err(problem) => Standing::Invalid(problem),
                }
            }
            Some(_) => Standing::Invalid("\"disabled\" is not true or false".to_owned()),
        }
    };
    Entry {
        name: shown_name(name),
        source,
        standing,
        summary,
    }
}

/// Which transport an entry asks for, from `type` and from what it has.
fn transport_kind(value: &Value) -> Result<&'static str, String> {
    let has = |name: &str| value.get(name).is_some_and(|member| !member.is_null());
    let named = match value.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(named)) => Some(named.to_ascii_lowercase().replace(['-', '_'], "")),
        Some(_) => return Err("\"type\" is not a string".to_owned()),
    };
    match (named.as_deref(), has("command"), has("url")) {
        (_, true, true) => Err("it has both a command and a url".to_owned()),
        (None | Some("stdio"), true, false) => Ok("stdio"),
        (None | Some("http" | "streamablehttp"), false, true) => Ok("http"),
        (Some("sse"), false, true) => Ok("sse"),
        (Some("stdio"), false, _) => Err("it has no command".to_owned()),
        (Some("http" | "streamablehttp" | "sse"), _, false) => Err("it has no url".to_owned()),
        (Some(other), _, _) => Err(format!(
            "its type {:?} is not one of stdio, http and sse",
            shown_name(other)
        )),
        (None, false, false) => Err("it has neither a command nor a url".to_owned()),
    }
}

/// What may be shown of an entry, whatever state it is in.
fn summarize(value: &Value) -> Summary {
    let names = |member: &str| {
        value
            .get(member)
            .and_then(Value::as_object)
            .map(|members| members.keys().map(|name| shown_name(name)).collect())
            .unwrap_or_default()
    };
    let Ok(kind) = transport_kind(value) else {
        return Summary::default();
    };
    if kind == "stdio" {
        Summary {
            kind: kind.to_owned(),
            target: value
                .get("command")
                .and_then(Value::as_str)
                .map(crate::markdown::sanitize_terminal_text)
                .unwrap_or_default(),
            args: value
                .get("args")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            env: names("env"),
            headers: Vec::new(),
        }
    } else {
        Summary {
            kind: kind.to_owned(),
            target: value
                .get("url")
                .and_then(Value::as_str)
                .map(shown_url)
                .unwrap_or_default(),
            args: 0,
            env: Vec::new(),
            headers: names("headers"),
        }
    }
}

/// A URL's host and path: a query or a user name in it may be a key.
pub fn shown_url(text: &str) -> String {
    match url::Url::parse(text) {
        Ok(parsed) => {
            let host = parsed.host_str().unwrap_or_default();
            let port = parsed
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            format!("{host}{port}{}", parsed.path())
        }
        // Not expanded yet, or not a URL: say no more than that.
        Err(_) => "(url)".to_owned(),
    }
}

fn server(
    name: &str,
    value: &Value,
    workspace: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Server, String> {
    if !value.is_object() {
        return Err("it is not a JSON object".to_owned());
    }
    let kind = transport_kind(value)?;
    let expanded = |text: &str| {
        expand(text, lookup).map_err(|variable| {
            format!("the environment variable {variable} is not set, and it is used in this entry")
        })
    };
    let text = |member: &str| match value.get(member) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => expanded(text).map(Some),
        Some(_) => Err(format!("\"{member}\" is not a string")),
    };
    let pairs = |member: &str| -> Result<BTreeMap<String, String>, String> {
        match value.get(member) {
            None | Some(Value::Null) => Ok(BTreeMap::new()),
            Some(Value::Object(members)) => members
                .iter()
                .map(|(key, value)| match value {
                    Value::String(text) => Ok((key.clone(), expanded(text)?)),
                    _ => Err(format!(
                        "the value of {} in \"{member}\" is not a string",
                        shown_name(key)
                    )),
                })
                .collect(),
            Some(_) => Err(format!("\"{member}\" is not an object")),
        }
    };
    let transport = if kind == "stdio" {
        let command = text("command")?.unwrap_or_default();
        if command.trim().is_empty() {
            return Err("its command is empty".to_owned());
        }
        let args = match value.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(args)) => args
                .iter()
                .map(|argument| match argument {
                    Value::String(text) => expanded(text),
                    _ => Err("an entry of \"args\" is not a string".to_owned()),
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("\"args\" is not an array".to_owned()),
        };
        let env = pairs("env")?;
        if let Some(bad) = env
            .keys()
            .find(|key| key.is_empty() || key.contains(['=', '\0']))
        {
            return Err(format!(
                "{} is not a name a variable in \"env\" can have",
                shown_name(bad)
            ));
        }
        let cwd = text("cwd")?
            .filter(|cwd| !cwd.trim().is_empty())
            .map(|cwd| {
                let cwd = config::expand_tilde(cwd.trim());
                if cwd.is_absolute() {
                    cwd
                } else {
                    workspace.join(cwd)
                }
            });
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        }
    } else {
        let url = text("url")?.unwrap_or_default();
        let parsed = url::Url::parse(url.trim()).map_err(|_| "its url is not a URL".to_owned())?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err("its url is not an http or https address".to_owned());
        }
        let headers = pairs("headers")?;
        for (key, value) in &headers {
            if reqwest::header::HeaderName::from_bytes(key.as_bytes()).is_err()
                || reqwest::header::HeaderValue::from_str(value).is_err()
            {
                return Err(format!(
                    "the header {} cannot be sent: its name or its value is not valid in a header",
                    shown_name(key)
                ));
            }
        }
        let url = url.trim().to_owned();
        if kind == "sse" {
            Transport::Sse { url, headers }
        } else {
            Transport::Http { url, headers }
        }
    };
    Ok(Server {
        name: name.to_owned(),
        transport,
        start_timeout: seconds(value, "timeout", MAX_START_TIMEOUT_SECONDS)?
            .unwrap_or(DEFAULT_START_TIMEOUT),
        call_timeout: seconds(value, "toolTimeout", MAX_CALL_TIMEOUT_SECONDS)?
            .unwrap_or(DEFAULT_CALL_TIMEOUT),
    })
}

/// A number of seconds: positive and no more than `most`.
fn seconds(value: &Value, member: &str, most: f64) -> Result<Option<Duration>, String> {
    match value.get(member) {
        None | Some(Value::Null) => Ok(None),
        Some(given) => given
            .as_f64()
            .filter(|seconds| *seconds > 0.0 && *seconds <= most)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .map(Some)
            .ok_or_else(|| format!("\"{member}\" is not a number of seconds between 0 and {most}")),
    }
}

/// Replaces each `${NAME}` with the variable's value, and `${NAME:-text}`
/// with `text` when the variable is not set. A variable that is not set (or
/// is empty) and has no such text is the error: its name. Anything else
/// that begins `${` is left as it is.
pub fn expand(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut expanded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        expanded.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            expanded.push_str(&rest[start..]);
            return Ok(expanded);
        };
        let inside = &after[..end];
        let (name, fallback) = match inside.split_once(":-") {
            Some((name, fallback)) => (name, Some(fallback)),
            None => (inside, None),
        };
        let is_name = !name.is_empty()
            && !name.starts_with(|first: char| first.is_ascii_digit())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !is_name {
            expanded.push_str("${");
            rest = after;
            continue;
        }
        match (lookup(name).filter(|value| !value.is_empty()), fallback) {
            (Some(value), _) => expanded.push_str(&value),
            (None, Some(fallback)) => expanded.push_str(fallback),
            (None, None) => return Err(name.to_owned()),
        }
        rest = &after[end + 1..];
    }
    expanded.push_str(rest);
    Ok(expanded)
}

// ---------------------------------------------------------------------------
// Editing the user's file

/// Adds `definition` as the server `name` of the file at `path`, keeping
/// everything else in the file. The file can hold tokens, so it is written
/// whole, in one step, readable by its owner only.
pub fn add_server(path: &Path, name: &str, definition: Value) -> Result<(), String> {
    validate_name(name)?;
    if name == BUILT_IN_NAME {
        return Err(format!(
            "`{BUILT_IN_NAME}` is the desktop server GoshCoder runs itself once it is installed; an entry by that name is not used. Give it another name to run a copy of your own."
        ));
    }
    let mut document = read_document(path)?.unwrap_or_default();
    let servers = document
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(servers) = servers else {
        return Err(format!(
            "{}: \"mcpServers\" is not an object; fix the file by hand first.",
            path.display()
        ));
    };
    if servers.contains_key(name) {
        return Err(format!(
            "a server called {name} is already in {}; `goshcoder mcp remove {name}` takes it out first.",
            path.display()
        ));
    }
    servers.insert(name.to_owned(), definition);
    write_document(path, &document)
}

/// Takes the server `name` out of the file at `path`; `false` when the file
/// has no such server.
pub fn remove_server(path: &Path, name: &str) -> Result<bool, String> {
    let Some(mut document) = read_document(path)? else {
        return Ok(false);
    };
    let removed = document
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.remove(name))
        .is_some();
    if removed {
        write_document(path, &document)?;
    }
    Ok(removed)
}

fn write_document(path: &Path, document: &Map<String, Value>) -> Result<(), String> {
    let mut encoded = serde_json::to_vec_pretty(document)
        .map_err(|error| format!("{} could not be encoded: {error}", path.display()))?;
    encoded.push(b'\n');
    config::atomic_write(path, &encoded, 0o600)
        .map_err(|error| format!("{} could not be written: {error}", path.display()))
}

// ---------------------------------------------------------------------------
// `goshcoder mcp`

pub const USAGE: &str = "Usage: goshcoder mcp <subcommand>

  list                                   The servers in your mcp.json and, in a
                                         trusted project, its .mcp.json
  add <name> [--env K=V]... -- <command> [args...]
                                         Add a server started as a program
  add <name> --url <url> [--header \"K: V\"]...
                                         Add a server reached over HTTP
  remove <name>                          Take a server out of your mcp.json

Names are 1 to 64 letters, digits, `_` or `-`. ${VAR} in a server's arguments,
env, url and headers is replaced from the environment when the server starts.
Inside chat, /mcp shows what is running and /mcp reconnect [name] restarts it.
";

/// `goshcoder mcp list|add|remove`.
pub fn command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let user_file = config::agent_dir().join(USER_FILE);
    match arguments.first().map(String::as_str) {
        None | Some("help" | "-h" | "-help" | "--help") => {
            print!("{USAGE}");
            Ok(())
        }
        Some("list" | "ls") => {
            let workspace = std::env::current_dir()?;
            let paths = Paths::for_workspace(Some(&config::agent_dir()), &workspace);
            // Listing starts nothing, so a variable that is not set is only
            // said to be missing.
            let loaded = load(&paths, &|name| std::env::var(name).ok());
            print!("{}", listing(&loaded));
            Ok(())
        }
        Some("add") => {
            let (name, definition) = parse_add(&arguments[1..])?;
            config::ensure_agent_dir()?;
            add_server(&user_file, &name, definition)?;
            println!(
                "Added {name} to {}. A chat that is open picks it up with /mcp reconnect.",
                user_file.display()
            );
            Ok(())
        }
        Some("remove" | "rm") => {
            let [name] = &arguments[1..] else {
                return Err("usage: goshcoder mcp remove <name>".into());
            };
            if remove_server(&user_file, name)? {
                println!("Removed {name} from {}.", user_file.display());
                Ok(())
            } else {
                Err(format!("{} has no server called {name}", user_file.display()).into())
            }
        }
        Some(other) => Err(format!("unknown mcp subcommand {other:?}\n\n{USAGE}").into()),
    }
}

/// The name and the entry `goshcoder mcp add` was asked for.
fn parse_add(arguments: &[String]) -> Result<(String, Value), String> {
    const USAGE: &str = "usage: goshcoder mcp add <name> [--env K=V]... -- <command> [args...]\n       goshcoder mcp add <name> --url <url> [--header \"K: V\"]...";
    let mut name = None;
    let mut env = Map::new();
    let mut headers = Map::new();
    let mut url = None;
    let mut command = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = arguments[index].as_str();
        let mut value = |flag: &str| {
            index += 1;
            arguments
                .get(index)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match argument {
            "--" => {
                command = arguments[index + 1..].to_vec();
                break;
            }
            "--env" | "-e" => {
                let pair = value("--env")?;
                let Some((key, text)) = pair.split_once('=').filter(|(key, _)| !key.is_empty())
                else {
                    return Err(format!("--env takes NAME=value\n{USAGE}"));
                };
                env.insert(key.to_owned(), json!(text));
            }
            "--header" | "-H" => {
                let pair = value("--header")?;
                let Some((key, text)) = pair
                    .split_once(':')
                    .map(|(key, text)| (key.trim(), text.trim()))
                    .filter(|(key, _)| !key.is_empty())
                else {
                    return Err(format!("--header takes \"Name: value\"\n{USAGE}"));
                };
                headers.insert(key.to_owned(), json!(text));
            }
            "--url" => url = Some(value("--url")?),
            flag if flag.starts_with('-') && name.is_some() => {
                return Err(format!(
                    "unknown flag {flag}; write `--` before the server's command\n{USAGE}"
                ));
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}\n{USAGE}")),
            _ if name.is_none() => name = Some(argument.to_owned()),
            // The command, when `--` was left out.
            _ => {
                command = arguments[index..].to_vec();
                break;
            }
        }
        index += 1;
    }
    let name = name.ok_or_else(|| USAGE.to_owned())?;
    validate_name(&name)?;
    let definition = match (url, command.is_empty()) {
        (Some(_), false) => {
            return Err(format!("a server is a command or a url, not both\n{USAGE}"));
        }
        (Some(url), true) => {
            if !env.is_empty() {
                return Err(format!(
                    "--env is for a command; a url takes --header\n{USAGE}"
                ));
            }
            let parsed = url::Url::parse(url.trim()).ok();
            if !parsed.is_some_and(|parsed| {
                matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
            }) && !url.contains("${")
            {
                return Err(format!("{url} is not an http or https address"));
            }
            let mut entry = Map::new();
            entry.insert("type".to_owned(), json!("http"));
            entry.insert("url".to_owned(), json!(url.trim()));
            if !headers.is_empty() {
                entry.insert("headers".to_owned(), Value::Object(headers));
            }
            Value::Object(entry)
        }
        (None, false) => {
            if !headers.is_empty() {
                return Err(format!(
                    "--header is for a url; a command takes --env\n{USAGE}"
                ));
            }
            let mut entry = Map::new();
            entry.insert("command".to_owned(), json!(command[0]));
            entry.insert("args".to_owned(), json!(command[1..]));
            if !env.is_empty() {
                entry.insert("env".to_owned(), Value::Object(env));
            }
            Value::Object(entry)
        }
        (None, true) => return Err(USAGE.to_owned()),
    };
    Ok((name, definition))
}

/// What a standing is called where servers are only listed, not run.
fn standing_note(standing: &Standing) -> String {
    match standing {
        Standing::Enabled(_) => String::new(),
        Standing::Disabled => "disabled".to_owned(),
        Standing::Invalid(problem) => format!("cannot be used: {problem}"),
        Standing::Shadowed => {
            "not used: a server of yours has the same name, and yours wins".to_owned()
        }
        Standing::BuiltIn => {
            "not used: GoshCoder runs this server itself, as its `mcp` tool".to_owned()
        }
    }
}

/// `goshcoder mcp list`.
fn listing(loaded: &Loaded) -> String {
    let mut output = String::new();
    for warning in &loaded.warnings {
        output.push_str(&format!("{warning}\n"));
    }
    for (source, file) in [
        (Source::User, loaded.user_file.as_deref()),
        (
            Source::Project,
            loaded
                .project_file
                .as_deref()
                .filter(|_| loaded.project_trusted),
        ),
    ] {
        let entries = loaded
            .entries
            .iter()
            .filter(|entry| entry.source == source)
            .collect::<Vec<_>>();
        let Some(file) = file.filter(|_| !entries.is_empty()) else {
            continue;
        };
        output.push_str(&format!(
            "{} servers ({}):\n",
            if source == Source::User {
                "Your"
            } else {
                "This project's"
            },
            file.display()
        ));
        for entry in entries {
            output.push_str(&format!("  {}", entry.name));
            let summary = entry.summary.line();
            if !summary.is_empty() {
                output.push_str(&format!("  {summary}"));
            }
            let note = standing_note(&entry.standing);
            if !note.is_empty() {
                output.push_str(&format!("  [{note}]"));
            }
            output.push('\n');
        }
    }
    if let Some(file) = loaded.unread_project_file() {
        output.push_str(&format!(
            "{} is not read: this project is not trusted (`goshcoder trust` reads it).\n",
            file.display()
        ));
    }
    if loaded.entries.is_empty() {
        output.push_str(
            "No MCP servers are set up. Add one with `goshcoder mcp add <name> -- <command> [args...]` or `goshcoder mcp add <name> --url <url>`.\n",
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn scratch(label: &str) -> PathBuf {
        static SEQUENCE: AtomicU32 = AtomicU32::new(0);
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-mcp-config-{label}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).expect("scratch directory");
        directory
    }

    fn environment(name: &str) -> Option<String> {
        match name {
            "TOKEN" => Some("s3cret".to_owned()),
            "EMPTY" => Some(String::new()),
            "HOST" => Some("mcp.example.com".to_owned()),
            _ => None,
        }
    }

    fn paths(root: &Path, trusted: bool) -> Paths {
        Paths {
            user_file: Some(root.join("agent").join(USER_FILE)),
            workspace: root.join("project"),
            project_root: root.join("project"),
            project_trusted: trusted,
        }
    }

    fn write(path: &Path, document: Value) {
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("directory");
        std::fs::write(path, document.to_string()).expect("written");
    }

    fn standing<'a>(loaded: &'a Loaded, name: &str, source: Source) -> &'a Standing {
        &loaded
            .entries
            .iter()
            .find(|entry| entry.name == name && entry.source == source)
            .unwrap_or_else(|| panic!("no entry {name}"))
            .standing
    }

    #[test]
    fn variables_expand_and_a_missing_one_is_named() {
        let expand = |text: &str| expand(text, &environment);
        assert_eq!(expand("Bearer ${TOKEN}"), Ok("Bearer s3cret".to_owned()));
        assert_eq!(
            expand("https://${HOST}/mcp?k=${TOKEN}"),
            Ok("https://mcp.example.com/mcp?k=s3cret".to_owned())
        );
        assert_eq!(expand("${MISSING:-fallback}"), Ok("fallback".to_owned()));
        assert_eq!(expand("${TOKEN:-fallback}"), Ok("s3cret".to_owned()));
        // Not set, and set to nothing, are the same: no server is started
        // with an empty value in place of a key.
        assert_eq!(expand("x${MISSING}y"), Err("MISSING".to_owned()));
        assert_eq!(expand("${EMPTY}"), Err("EMPTY".to_owned()));
        // What is not a variable stays as written.
        for literal in ["$TOKEN", "${", "${}", "${1X}", "${a b}", "cost: $5 ${"] {
            assert_eq!(expand(literal), Ok(literal.to_owned()), "{literal}");
        }
    }

    #[test]
    fn both_shapes_are_read_with_their_variables_expanded() {
        let root = scratch("shapes");
        let paths = paths(&root, false);
        write(
            paths.user_file.as_deref().expect("user file"),
            json!({"mcpServers": {
                "files": {"command": "npx", "args": ["-y", "server", "--key=${TOKEN}"],
                          "env": {"API_KEY": "${TOKEN}", "PLAIN": "x"}, "cwd": "tools",
                          "timeout": 5, "toolTimeout": 600},
                "search": {"url": "https://${HOST}/mcp", "headers": {"Authorization": "Bearer ${TOKEN}"}},
                "events": {"type": "sse", "url": "https://mcp.example.com/sse"},
                "typed": {"type": "streamable-http", "url": "http://localhost:9/mcp"},
                "off": {"command": "never", "disabled": true, "env": {"K": "${MISSING}"}},
            }, "somethingElse": true}),
        );
        let loaded = load(&paths, &environment);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.entries.len(), 5);

        let Standing::Enabled(files) = standing(&loaded, "files", Source::User) else {
            panic!("files is set up");
        };
        assert_eq!(files.start_timeout, Duration::from_secs(5));
        assert_eq!(files.call_timeout, Duration::from_secs(600));
        let Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } = &files.transport
        else {
            panic!("a command");
        };
        assert_eq!(command, "npx");
        assert_eq!(args, &["-y", "server", "--key=s3cret"]);
        assert_eq!(env["API_KEY"], "s3cret");
        assert_eq!(env["PLAIN"], "x");
        // A relative directory starts at the workspace.
        assert_eq!(cwd.as_deref(), Some(root.join("project/tools").as_path()));

        let Standing::Enabled(search) = standing(&loaded, "search", Source::User) else {
            panic!("search is set up");
        };
        assert_eq!(search.start_timeout, DEFAULT_START_TIMEOUT);
        assert_eq!(search.call_timeout, DEFAULT_CALL_TIMEOUT);
        // Compared without printing: a transport holds what may be secret.
        assert!(
            search.transport
                == Transport::Http {
                    url: "https://mcp.example.com/mcp".to_owned(),
                    headers: BTreeMap::from([(
                        "Authorization".to_owned(),
                        "Bearer s3cret".to_owned()
                    )]),
                }
        );
        assert!(matches!(
            standing(&loaded, "events", Source::User),
            Standing::Enabled(Server {
                transport: Transport::Sse { .. },
                ..
            })
        ));
        assert!(matches!(
            standing(&loaded, "typed", Source::User),
            Standing::Enabled(Server {
                transport: Transport::Http { .. },
                ..
            })
        ));
        // A disabled server is not expanded: its missing variable is nobody's
        // problem until it is turned on.
        assert_eq!(standing(&loaded, "off", Source::User), &Standing::Disabled);
        assert_eq!(loaded.servers().len(), 4);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn what_cannot_be_used_says_why_and_never_shows_a_value() {
        let root = scratch("invalid");
        let paths = paths(&root, false);
        write(
            paths.user_file.as_deref().expect("user file"),
            json!({"mcpServers": {
                "needs-key": {"command": "server", "env": {"API_KEY": "${MISSING_KEY}"}},
                "needs-header": {"url": "https://x.example/mcp", "headers": {"Authorization": "Bearer ${NOT_SET}"}},
                "bad name!": {"command": "server"},
                "goshcoder": {"command": "server"},
                "computer-use-linux": {"command": "computer-use-linux", "args": ["mcp"]},
                "both": {"command": "server", "url": "https://x.example/mcp"},
                "neither": {"args": ["x"]},
                "ftp": {"url": "ftp://x.example/mcp"},
                "odd-type": {"type": "websocket", "url": "https://x.example/mcp"},
                "slow": {"command": "server", "timeout": -1},
                "args": {"command": "server", "args": "one two"},
                "header": {"url": "https://x.example/mcp", "headers": {"X-Key": "line\nbreak"}},
                "not-object": "npx server",
            }}),
        );
        let loaded = load(&paths, &environment);
        let why = |name: &str| match standing(&loaded, name, Source::User) {
            Standing::Invalid(problem) => problem.clone(),
            other => panic!("{name} should be unusable, is {other:?}"),
        };
        assert!(
            why("needs-key").contains("MISSING_KEY"),
            "{}",
            why("needs-key")
        );
        assert!(why("needs-header").contains("NOT_SET"));
        assert!(why("bad?name!").contains("1 to 64"));
        assert!(why("goshcoder").contains("kept for GoshCoder"));
        assert!(why("both").contains("both a command and a url"));
        assert!(why("neither").contains("neither a command nor a url"));
        assert!(why("ftp").contains("http or https"));
        assert!(why("odd-type").contains("websocket"));
        assert!(why("slow").contains("timeout"));
        assert!(why("args").contains("\"args\" is not an array"));
        assert!(why("header").contains("X-Key") && !why("header").contains("break"));
        assert!(why("not-object").contains("neither") || why("not-object").contains("object"));
        // The desktop server GoshCoder runs itself is never a second copy.
        assert_eq!(
            standing(&loaded, "computer-use-linux", Source::User),
            &Standing::BuiltIn
        );
        assert!(loaded.servers().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_projects_file_is_read_only_when_the_project_is_trusted() {
        let root = scratch("trust");
        let untrusted = paths(&root, false);
        write(
            untrusted.user_file.as_deref().expect("user file"),
            json!({"mcpServers": {"mine": {"command": "mine"}, "shared": {"command": "mine"}}}),
        );
        let project_file = root.join("project").join(PROJECT_FILE);
        // Not JSON at all: an untrusted project's file is not even parsed.
        std::fs::create_dir_all(root.join("project")).expect("project");
        std::fs::write(&project_file, "{ this is not json").expect("written");

        let loaded = load(&untrusted, &environment);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.unread_project_file(), Some(project_file.as_path()));
        assert!(
            loaded
                .entries
                .iter()
                .all(|entry| entry.source == Source::User)
        );

        // Trusted, the same file is read, and its fault is reported.
        let trusted = paths(&root, true);
        let loaded = load(&trusted, &environment);
        assert_eq!(loaded.warnings.len(), 1);
        assert!(loaded.warnings[0].contains("not valid JSON"));
        assert_eq!(loaded.unread_project_file(), None);

        write(
            &project_file,
            json!({"mcpServers": {"theirs": {"command": "theirs"}, "shared": {"command": "theirs"}}}),
        );
        let loaded = load(&trusted, &environment);
        assert!(matches!(
            standing(&loaded, "theirs", Source::Project),
            Standing::Enabled(_)
        ));
        // The user's server of the same name is the one that runs.
        assert_eq!(
            standing(&loaded, "shared", Source::Project),
            &Standing::Shadowed
        );
        let Standing::Enabled(shared) = standing(&loaded, "shared", Source::User) else {
            panic!("the user's stays");
        };
        assert!(matches!(&shared.transport, Transport::Stdio { command, .. } if command == "mine"));
        assert_eq!(
            loaded
                .servers()
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>(),
            ["mine", "shared", "theirs"]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_projects_file_is_found_in_the_workspace_or_at_the_repository_root() {
        let root = scratch("where");
        let repository = root.join("repo");
        let workspace = repository.join("crates").join("one");
        std::fs::create_dir_all(&workspace).expect("workspace");
        assert_eq!(project_file(&workspace, &repository), None);
        std::fs::write(repository.join(PROJECT_FILE), "{}").expect("root file");
        assert_eq!(
            project_file(&workspace, &repository),
            Some(repository.join(PROJECT_FILE))
        );
        std::fs::write(workspace.join(PROJECT_FILE), "{}").expect("workspace file");
        assert_eq!(
            project_file(&workspace, &repository),
            Some(workspace.join(PROJECT_FILE))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_file_that_is_missing_empty_or_broken_starts_nothing() {
        let root = scratch("files");
        let paths = paths(&root, false);
        let file = paths.user_file.clone().expect("user file");
        assert_eq!(load(&paths, &environment).entries, Vec::new());
        std::fs::create_dir_all(file.parent().expect("directory")).expect("directory");
        for (text, warned) in [
            ("", false),
            ("{}", false),
            ("{\"mcpServers\": null}", false),
            ("[1, 2]", true),
            ("{\"mcpServers\": []}", true),
            ("{ nope", true),
        ] {
            std::fs::write(&file, text).expect("written");
            let loaded = load(&paths, &environment);
            assert!(loaded.entries.is_empty(), "{text}");
            assert_eq!(!loaded.warnings.is_empty(), warned, "{text}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_summary_and_debug_output_hold_names_and_no_values() {
        let root = scratch("summary");
        let paths = paths(&root, false);
        write(
            paths.user_file.as_deref().expect("user file"),
            json!({"mcpServers": {
                "files": {"command": "npx", "args": ["--key=${TOKEN}", "literal-secret"],
                          "env": {"API_KEY": "${TOKEN}"}},
                "search": {"url": "https://user:pw@mcp.example.com:8443/v1/mcp?key=${TOKEN}",
                           "headers": {"Authorization": "Bearer ${TOKEN}"}},
            }}),
        );
        let loaded = load(&paths, &environment);
        let listed = listing(&loaded);
        assert!(
            listed.contains("files  stdio npx (2 arguments) · env: API_KEY"),
            "{listed}"
        );
        assert!(
            listed.contains("search  http mcp.example.com:8443/v1/mcp · headers: Authorization"),
            "{listed}"
        );
        let debugged = format!("{:?}", loaded.servers());
        for shown in [&listed, &debugged] {
            for secret in ["s3cret", "literal-secret", "pw@", "key="] {
                assert!(!shown.contains(secret), "{secret} in {shown}");
            }
        }
        assert!(debugged.contains("API_KEY") && debugged.contains("Authorization"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn adding_and_removing_keeps_the_rest_of_the_file() {
        let root = scratch("edit");
        let file = root.join("agent").join(USER_FILE);
        // A file that is not there yet is made.
        add_server(&file, "first", json!({"command": "one", "args": []})).expect("added");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the file can hold tokens");
        }
        // Keys this program knows nothing of stay, in the file and in an
        // entry.
        write(
            &file,
            json!({"theme": "dark", "mcpServers": {"kept": {"command": "kept", "futureKey": [1, 2]}}}),
        );
        add_server(
            &file,
            "added",
            json!({"type": "http", "url": "https://x.example/mcp"}),
        )
        .expect("added");
        let read =
            || serde_json::from_slice::<Value>(&std::fs::read(&file).expect("read")).expect("JSON");
        assert_eq!(
            read(),
            json!({"theme": "dark", "mcpServers": {
                "kept": {"command": "kept", "futureKey": [1, 2]},
                "added": {"type": "http", "url": "https://x.example/mcp"},
            }})
        );
        assert!(
            add_server(&file, "added", json!({"command": "again"}))
                .expect_err("a name is taken once")
                .contains("already")
        );
        for refused in ["goshcoder", "computer-use-linux", "has space", ""] {
            assert!(
                add_server(&file, refused, json!({"command": "x"})).is_err(),
                "{refused}"
            );
        }
        assert!(remove_server(&file, "added").expect("removed"));
        assert!(!remove_server(&file, "added").expect("already gone"));
        assert_eq!(
            read(),
            json!({"theme": "dark", "mcpServers": {"kept": {"command": "kept", "futureKey": [1, 2]}}})
        );
        // A file that cannot be understood is left alone.
        std::fs::write(&file, "{ broken").expect("written");
        assert!(add_server(&file, "more", json!({"command": "x"})).is_err());
        assert!(remove_server(&file, "kept").is_err());
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "{ broken");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_add_command_reads_both_forms() {
        let parse = |arguments: &[&str]| {
            parse_add(
                &arguments
                    .iter()
                    .map(|argument| (*argument).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            parse(&[
                "files", "--env", "A=1", "--env", "B=x=y", "--", "npx", "-y", "server", "--env"
            ]),
            Ok((
                "files".to_owned(),
                json!({"command": "npx", "args": ["-y", "server", "--env"], "env": {"A": "1", "B": "x=y"}})
            ))
        );
        // Without `--`, the command begins at the first word after the name.
        assert_eq!(
            parse(&["files", "node", "server.js", "--port", "1"]),
            Ok((
                "files".to_owned(),
                json!({"command": "node", "args": ["server.js", "--port", "1"]})
            ))
        );
        assert_eq!(
            parse(&[
                "search",
                "--url",
                "https://x.example/mcp",
                "--header",
                "Authorization: Bearer ${TOKEN}",
                "--header",
                "X-A:b:c"
            ]),
            Ok((
                "search".to_owned(),
                json!({"type": "http", "url": "https://x.example/mcp",
                       "headers": {"Authorization": "Bearer ${TOKEN}", "X-A": "b:c"}})
            ))
        );
        for refused in [
            &[][..],
            &["only-a-name"],
            &["bad name", "--", "x"],
            &["goshcoder", "--", "x"],
            &["n", "--url", "https://x.example", "--", "cmd"],
            &["n", "--url", "ftp://x.example"],
            &["n", "--url"],
            &["n", "--env", "novalue", "--", "x"],
            &["n", "--header", "novalue", "--url", "https://x.example"],
            &["n", "--env", "A=1", "--url", "https://x.example"],
            &["n", "--header", "A: 1", "--", "cmd"],
            &["n", "--wat", "--", "cmd"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
    }
}
