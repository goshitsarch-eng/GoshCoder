//! OmniRoute configuration, model discovery, and command-layer helpers.
//!
//! The module takes its HTTP client as an [`HttpTransport`] (`omni_cli.rs`
//! supplies the real one, tests a scripted one), so requests are built and
//! validated without a network stack here. API keys are accepted only for
//! requests and are never persisted in [`Config`].

use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::Ipv6Addr,
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:20128";
pub const OMNI_PROVIDER_ID: &str = "omni";
pub const OMNI_PROVIDER_NAME: &str = "OmniRoute";
pub const OPENAI_COMPLETIONS_API: &str = "openai-completions";
pub const PROMPT_TOOLS_API: &str = "omni-prompt-tools";
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
pub const DEFAULT_MAX_TOKENS: u64 = 16_384;
/// The bearer value the upstream extension sends when no key is configured.
/// A gateway without API keys accepts it; the health and model requests omit
/// the header entirely, exactly as the extension does.
pub const PUBLIC_API_KEY: &str = "omniroute-public";
/// Overrides the configured server URL for one process, as in the extension.
pub const ENV_SERVER_URL: &str = "OMNIROUTE_URL";
/// Comma-separated globs that replace `includeModels`/`excludeModels` for one
/// process (upstream `shared.ts` `loadConfig`). They are never written back.
pub const ENV_INCLUDE_MODELS: &str = "OMNIROUTE_INCLUDE_MODELS";
pub const ENV_EXCLUDE_MODELS: &str = "OMNIROUTE_EXCLUDE_MODELS";
/// OmniRoute's built-in routing aliases (upstream `shared.ts` `AUTO_MODELS`).
/// They are always accepted by the gateway, so they precede the synchronized
/// models whether or not `/v1/models` lists them.
pub const AUTO_MODELS: [&str; 12] = [
    "auto",
    "auto/coding",
    "auto/fast",
    "auto/cheap",
    "auto/offline",
    "auto/smart",
    "auto/lkgp",
    "auto/best-chat",
    "auto/best-coding",
    "auto/best-fast",
    "auto/best-vision",
    "auto/best-reasoning",
];
/// Health probes get the same budget as the extension: the origin can cold
/// start after idle, so one tight attempt reported a false "unreachable".
pub const HEALTH_TIMEOUT_SECS: u64 = 10;
pub const HEALTH_ATTEMPTS: usize = 2;
/// The lightweight liveness endpoint tried before `/v1/models`, with the
/// extension's short budget (upstream `shared.ts` `checkHealth`).
pub const PING_PATH: &str = "/api/health/ping";
pub const PING_TIMEOUT_SECS: u64 = 3;
/// `/omni test` waits for a real completion, so it gets a longer budget.
pub const TEST_TIMEOUT_SECS: u64 = 20;
pub const MAX_CONFIG_BYTES: usize = 4 << 20;
pub const MAX_RESPONSE_BYTES: usize = 16 << 20;

static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub type Result<T> = std::result::Result<T, OmniRouteError>;
pub type ThinkingLevelMap = BTreeMap<String, Option<String>>;

/// Errors returned while reading, validating, synchronizing, or writing an
/// OmniRoute setup.
#[derive(Debug)]
pub enum OmniRouteError {
    InvalidUrl {
        value: String,
        reason: &'static str,
    },
    ConfigTooLarge {
        limit: usize,
    },
    ConfigNotRegularFile {
        path: PathBuf,
    },
    InvalidConfig(serde_json::Error),
    ConfigEncode(serde_json::Error),
    ResponseTooLarge {
        limit: usize,
    },
    InvalidModelsPayload(serde_json::Error),
    /// The `/omni test` reply was not a chat completion; carries the start
    /// of what came back, already made safe to print.
    InvalidChatReply(String),
    Transport(HttpTransportError),
    HttpStatus {
        status: u16,
        body: String,
    },
    /// The gateway answered but refused the key (401/403). It is reachable,
    /// so this is reported apart from an outage.
    KeyRejected {
        status: u16,
    },
    Io(io::Error),
    UnknownCommand(String),
    SetupInputRequired,
    /// `/omni test` was given no model.
    TestModelRequired,
    Unconfigured {
        command: &'static str,
    },
    ClockBeforeUnixEpoch,
    ClockOutOfRange,
}

impl OmniRouteError {
    /// Reports whether this error is an absent configuration file.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Io(error) if error.kind() == io::ErrorKind::NotFound)
    }
}

impl fmt::Display for OmniRouteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl { value, reason } => write!(
                formatter,
                "invalid OmniRoute URL {value:?} (expected http:// or https://): {reason}"
            ),
            Self::ConfigTooLarge { limit } => {
                write!(formatter, "OmniRoute config exceeds {limit} bytes")
            }
            Self::ConfigNotRegularFile { path } => write!(
                formatter,
                "OmniRoute config is not a regular file: {}",
                path.display()
            ),
            Self::InvalidConfig(error) => write!(formatter, "invalid OmniRoute config: {error}"),
            Self::ConfigEncode(error) => write!(formatter, "encode OmniRoute config: {error}"),
            Self::ResponseTooLarge { limit } => {
                write!(formatter, "OmniRoute response exceeds {limit} bytes")
            }
            Self::InvalidModelsPayload(error) => {
                write!(formatter, "decode OmniRoute models: {error}")
            }
            Self::InvalidChatReply(start) => write!(
                formatter,
                "OmniRoute's reply is not a JSON chat completion; it began: {start}"
            ),
            Self::Transport(error) => write!(formatter, "OmniRoute transport: {error}"),
            Self::HttpStatus { status, body } => {
                write!(formatter, "OmniRoute returned {status}: {body}")
            }
            Self::KeyRejected { status } => write!(
                formatter,
                "OmniRoute rejected the API key (HTTP {status}); enter the right key with /omni setup or set OMNIROUTE_API_KEY"
            ),
            Self::Io(error) => error.fmt(formatter),
            Self::UnknownCommand(command) => write!(
                formatter,
                "unknown OmniRoute command {command:?}; use status, setup, sync, models, test, dashboard, config, or help"
            ),
            Self::SetupInputRequired => {
                formatter.write_str("OmniRoute setup requires URL and API-key input")
            }
            Self::TestModelRequired => formatter.write_str("usage: /omni test <model>"),
            Self::Unconfigured { command } => {
                write!(
                    formatter,
                    "OmniRoute is unconfigured; run /omni setup before {command}"
                )
            }
            Self::ClockBeforeUnixEpoch => {
                formatter.write_str("system clock is before the Unix epoch")
            }
            Self::ClockOutOfRange => {
                formatter.write_str("system clock does not fit Unix milliseconds")
            }
        }
    }
}

impl Error for OmniRouteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidConfig(error)
            | Self::ConfigEncode(error)
            | Self::InvalidModelsPayload(error) => Some(error),
            Self::Transport(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for OmniRouteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The non-secret, durable part of an OmniRoute setup.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Config {
    #[serde(rename = "serverUrl")]
    pub server_url: String,
    #[serde(
        rename = "dashboardUrl",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub dashboard_url: String,
    /// What the last sync imported. Every sync replaces it, so nothing the
    /// user sets belongs here; the keys below hold the user's choices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<Model>,
    #[serde(rename = "syncedAt", default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<i64>,
    /// Model-id globs kept in the picker; empty keeps every model. Routing
    /// aliases are exempt, as upstream's `shouldIncludeModel` makes them.
    #[serde(
        rename = "includeModels",
        default,
        deserialize_with = "deserialize_globs",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub include_models: Vec<String>,
    /// Model-id globs hidden from the picker, routing aliases included.
    #[serde(
        rename = "excludeModels",
        default,
        deserialize_with = "deserialize_globs",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub exclude_models: Vec<String>,
    /// Model-id globs served through the prompt-emulated tool adapter. Upstream
    /// has no such switch since 3.1.0; it lives here rather than on a model so
    /// that a sync, which replaces `models`, cannot drop it.
    #[serde(
        rename = "promptToolModels",
        default,
        deserialize_with = "deserialize_globs",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub prompt_tool_models: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_owned(),
            dashboard_url: String::new(),
            models: Vec::new(),
            synced_at: None,
            include_models: Vec::new(),
            exclude_models: Vec::new(),
            prompt_tool_models: Vec::new(),
        }
    }
}

impl Config {
    pub fn new(server_url: impl AsRef<str>) -> Result<Self> {
        Ok(Self {
            server_url: normalize_server_url(server_url.as_ref())?,
            ..Self::default()
        })
    }

    /// Returns the OpenAI-compatible API root for this gateway.
    pub fn api_base_url(&self) -> String {
        format!("{}/v1", self.server_url.trim_end_matches('/'))
    }

    /// Returns the explicit dashboard URL, or the normalized server root.
    pub fn dashboard(&self) -> String {
        let dashboard = self.dashboard_url.trim();
        if dashboard.is_empty() {
            self.server_url.trim_end_matches('/').to_owned()
        } else {
            dashboard.trim_end_matches('/').to_owned()
        }
    }

    /// Reads a bounded JSON configuration and normalizes its server URL.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() {
            return Err(OmniRouteError::ConfigNotRegularFile {
                path: path.to_path_buf(),
            });
        }
        if metadata.len() > MAX_CONFIG_BYTES as u64 {
            return Err(OmniRouteError::ConfigTooLarge {
                limit: MAX_CONFIG_BYTES,
            });
        }

        let contents = read_bounded(&mut file, MAX_CONFIG_BYTES)?;
        if contents.len() > MAX_CONFIG_BYTES {
            return Err(OmniRouteError::ConfigTooLarge {
                limit: MAX_CONFIG_BYTES,
            });
        }

        let mut config: Self =
            serde_json::from_slice(&contents).map_err(OmniRouteError::InvalidConfig)?;
        config.server_url = normalize_server_url(&config.server_url)?;
        Ok(config)
    }

    /// Reads the config and applies the `OMNIROUTE_URL` override the way the
    /// upstream extension does: the environment wins over the file, and a
    /// missing file is still a usable setup when the override names a server.
    /// Without either, the not-found error is returned so callers can report
    /// the gateway as unconfigured.
    pub fn load_effective(path: impl AsRef<Path>, url_override: Option<&str>) -> Result<Self> {
        let url_override = url_override.map(str::trim).filter(|url| !url.is_empty());
        let mut config = match Self::load(path) {
            Ok(config) => config,
            Err(error) if error.is_not_found() && url_override.is_some() => Self::default(),
            Err(error) => return Err(error),
        };
        if let Some(url) = url_override {
            config.server_url = normalize_server_url(url)?;
        }
        Ok(config)
    }

    /// Atomically saves this config. The temporary and final files are 0600 on
    /// Unix; a newly created parent directory is 0700 there as well.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = &resolve_write_target(path.as_ref());
        let normalized = Self {
            server_url: normalize_server_url(&self.server_url)?,
            ..self.clone()
        };
        let mut contents =
            serde_json::to_vec_pretty(&normalized).map_err(OmniRouteError::ConfigEncode)?;
        contents.push(b'\n');
        if contents.len() > MAX_CONFIG_BYTES {
            return Err(OmniRouteError::ConfigTooLarge {
                limit: MAX_CONFIG_BYTES,
            });
        }

        let directory = parent_directory(path);
        #[cfg(unix)]
        let directory_existed = directory.exists();
        fs::create_dir_all(directory)?;
        #[cfg(unix)]
        if !directory_existed {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        }

        let (temporary_path, mut temporary) = create_temporary_file(directory)?;
        let write_result = (|| -> Result<()> {
            temporary.write_all(&contents)?;
            temporary.sync_all()?;
            Ok(())
        })();
        drop(temporary);

        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary_path);
            return Err(error);
        }
        if let Err(error) = fs::rename(&temporary_path, path) {
            let _ = fs::remove_file(&temporary_path);
            return Err(error.into());
        }

        #[cfg(unix)]
        {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            sync_parent_directory(directory)?;
        }
        Ok(())
    }

    /// Converts all stored gateway metadata into the live provider catalog
    /// shape used by an OpenAI-completions runtime, filtered by the file's
    /// own globs.
    pub fn live_catalog(&self) -> LiveCatalog {
        self.live_catalog_with(&FilterOverrides::default())
    }

    /// As [`Config::live_catalog`], with the environment's filter globs in
    /// place of the file's where they are set.
    pub fn live_catalog_with(&self, overrides: &FilterOverrides) -> LiveCatalog {
        LiveCatalog::from_config(self, &ModelFilter::new(self, overrides))
    }

    /// Whether `model` is served through the prompt-emulated tool adapter: the
    /// gateway reported `tool_calling: false`, or the user listed it.
    pub fn uses_prompt_tools(&self, model: &Model) -> bool {
        model.tool_calling == Some(false)
            || self
                .prompt_tool_models
                .iter()
                .any(|pattern| glob_matches(pattern, &model.id))
    }
}

/// Accepts a glob list as a JSON array or, like the upstream config and its
/// environment overrides, one comma-separated string.
fn deserialize_globs<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::String(text) => parse_globs(&text),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    })
}

/// Splits a comma-separated glob list, dropping blanks.
pub fn parse_globs(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Matches upstream's `globMatches`: `*` is any run of characters (`/`
/// included), `?` is one character, everything else is literal, and the
/// whole id must match.
pub fn glob_matches(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let (mut p, mut v) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while v < value.len() {
        if p < pattern.len() && pattern[p] == '*' {
            backtrack = Some((p, v));
            p += 1;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if let Some((star, matched)) = backtrack {
            p = star + 1;
            v = matched + 1;
            backtrack = Some((star, matched + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|character| *character == '*')
}

/// `OMNIROUTE_INCLUDE_MODELS`/`OMNIROUTE_EXCLUDE_MODELS`, when set. They
/// replace the file's lists for this process only.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FilterOverrides {
    pub include: Option<String>,
    pub exclude: Option<String>,
}

impl FilterOverrides {
    /// Reads both variables through `lookup`; blank values count as unset.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let read = |name| lookup(name).filter(|value: &String| !value.trim().is_empty());
        Self {
            include: read(ENV_INCLUDE_MODELS),
            exclude: read(ENV_EXCLUDE_MODELS),
        }
    }
}

/// The picker's view of the synchronized list (upstream `shouldIncludeModel`).
/// It is applied when the catalog is built rather than at sync, so editing a
/// glob takes effect without a sync and the stored list stays complete.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelFilter {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl ModelFilter {
    pub fn new(config: &Config, overrides: &FilterOverrides) -> Self {
        Self {
            include: overrides
                .include
                .as_deref()
                .map_or_else(|| config.include_models.clone(), parse_globs),
            exclude: overrides
                .exclude
                .as_deref()
                .map_or_else(|| config.exclude_models.clone(), parse_globs),
        }
    }

    pub fn allows(&self, id: &str) -> bool {
        let included = is_auto_model(id)
            || self.include.is_empty()
            || self.include.iter().any(|pattern| glob_matches(pattern, id));
        included && !self.exclude.iter().any(|pattern| glob_matches(pattern, id))
    }
}

/// Bound on symlink hops followed before an atomic write; longer chains are
/// written to wherever the walk stopped rather than looping forever.
const MAX_SYMLINK_HOPS: usize = 8;

/// Follows an existing symlink chain so the atomic rename replaces the file a
/// user linked the configuration to (a dotfiles checkout, say) instead of
/// swapping the link itself for a private copy.
fn resolve_write_target(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    // A dangling link still says where the file should land.
    let mut current = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_HOPS {
        let Ok(target) = fs::read_link(&current) else {
            break;
        };
        current = match current.parent() {
            Some(parent) if !target.is_absolute() => parent.join(target),
            _ => target,
        };
    }
    match (current.parent(), current.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => fs::canonicalize(parent)
            .map(|parent| parent.join(name))
            .unwrap_or(current),
        _ => current,
    }
}

/// Replaces control characters in gateway-supplied text with spaces so it can
/// be shown on a terminal without carrying escape sequences or line breaks.
fn sanitize_gateway_text(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

pub fn default_config() -> Config {
    Config::default()
}

pub fn load_config(path: impl AsRef<Path>) -> Result<Config> {
    Config::load(path)
}

pub fn save_config(path: impl AsRef<Path>, config: &Config) -> Result<()> {
    config.save(path)
}

/// Validates a gateway root URL and removes an optional OpenAI `/v1` suffix,
/// query, fragment, and trailing slashes.
pub fn normalize_server_url(raw: &str) -> Result<String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(invalid_url(value, "a URL is required"));
    }
    if value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(invalid_url(
            value,
            "whitespace and control characters are not allowed",
        ));
    }
    if !has_valid_percent_encoding(value) {
        return Err(invalid_url(value, "invalid percent encoding"));
    }

    let Some(colon) = value.find(':') else {
        return Err(invalid_url(value, "missing URL scheme"));
    };
    let scheme = &value[..colon];
    if !is_valid_scheme(scheme) {
        return Err(invalid_url(value, "invalid URL scheme"));
    }
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid_url(value, "only HTTP and HTTPS URLs are supported"));
    }

    let after_scheme = &value[colon + 1..];
    let Some(after_authority_marker) = after_scheme.strip_prefix("//") else {
        return Err(invalid_url(value, "a host is required"));
    };
    let authority_end = after_authority_marker
        .find(['/', '?', '#'])
        .unwrap_or(after_authority_marker.len());
    let authority = &after_authority_marker[..authority_end];
    if let Some(reason) = invalid_authority_reason(authority) {
        return Err(invalid_url(value, reason));
    }

    let remainder = &after_authority_marker[authority_end..];
    let path_end = remainder.find(['?', '#']).unwrap_or(remainder.len());
    let path = &remainder[..path_end];
    if !path.is_empty() && !path.starts_with('/') {
        return Err(invalid_url(value, "invalid URL path"));
    }

    let path = path.trim_end_matches('/');
    let path = path.strip_suffix("/v1").unwrap_or(path);
    let path = path.trim_end_matches('/');
    Ok(format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        authority,
        path
    ))
}

fn invalid_url(value: &str, reason: &'static str) -> OmniRouteError {
    OmniRouteError::InvalidUrl {
        value: value.to_owned(),
        reason,
    }
}

fn is_valid_scheme(value: &str) -> bool {
    let mut characters = value.chars();
    matches!(characters.next(), Some(character) if character.is_ascii_alphabetic())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
}

fn has_valid_percent_encoding(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

fn invalid_authority_reason(authority: &str) -> Option<&'static str> {
    if authority.is_empty() {
        return Some("a host is required");
    }
    if authority.contains('@') {
        return Some("embedded credentials are not allowed");
    }
    if authority.starts_with('[') {
        let Some(closing) = authority.find(']') else {
            return Some("invalid IPv6 host");
        };
        let host = &authority[1..closing];
        if host.is_empty() || host.parse::<Ipv6Addr>().is_err() {
            return Some("invalid IPv6 host");
        }
        let remainder = &authority[closing + 1..];
        if remainder.is_empty() {
            return None;
        }
        if !remainder.starts_with(':') || !is_valid_port(&remainder[1..]) {
            return Some("invalid port");
        }
        return None;
    }
    if authority.contains(['[', ']']) {
        return Some("invalid host");
    }

    let colon_count = authority.bytes().filter(|byte| *byte == b':').count();
    if colon_count > 1 {
        return Some("IPv6 hosts must be enclosed in brackets");
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.is_empty() {
        return Some("a host is required");
    }
    if let Some(port) = port
        && !is_valid_port(port)
    {
        return Some("invalid port");
    }
    None
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn read_bounded(reader: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut contents = Vec::with_capacity(limit.min(64 * 1024));
    reader
        .take(limit.saturating_add(1) as u64)
        .read_to_end(&mut contents)?;
    Ok(contents)
}

fn parent_directory(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn create_temporary_file(directory: &Path) -> Result<(PathBuf, File)> {
    for _ in 0..256 {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(".omniroute-{}-{sequence}.tmp", process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique OmniRoute config temporary file",
    )
    .into())
}

#[cfg(unix)]
fn sync_parent_directory(directory: &Path) -> Result<()> {
    File::open(directory)?.sync_all()?;
    Ok(())
}

/// Price metadata in dollars per million tokens.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ModelCostRates {
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub input: f64,
    #[serde(default, skip_serializing_if = "is_zero_f64")]
    pub output: f64,
    #[serde(rename = "cacheRead", default, skip_serializing_if = "is_zero_f64")]
    pub cache_read: f64,
    #[serde(rename = "cacheWrite", default, skip_serializing_if = "is_zero_f64")]
    pub cache_write: f64,
}

/// A price tier selected above an input-token threshold.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ModelCostTier {
    #[serde(flatten)]
    pub rates: ModelCostRates,
    #[serde(rename = "inputTokensAbove", default)]
    pub input_tokens_above: i64,
}

/// Optional model pricing metadata preserved from a synchronized config.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ModelCost {
    #[serde(flatten)]
    pub rates: ModelCostRates,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ModelCostTier>,
}

impl ModelCost {
    pub fn has_values(&self) -> bool {
        self.rates.input != 0.0
            || self.rates.output != 0.0
            || self.rates.cache_read != 0.0
            || self.rates.cache_write != 0.0
            || !self.tiers.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        !self.has_values()
    }
}

/// Metadata for one OmniRoute model. A gateway-reported `tool_calling ==
/// Some(false)` selects the prompt-emulated tool adapter; the user's own
/// choice lives in [`Config::prompt_tool_models`].
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Model {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(rename = "ownedBy", default, skip_serializing_if = "String::is_empty")]
    pub owned_by: String,
    #[serde(rename = "contextWindow", default, skip_serializing_if = "is_zero_i64")]
    pub context_window: i64,
    #[serde(rename = "maxTokens", default, skip_serializing_if = "is_zero_i64")]
    pub max_tokens: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input: Vec<String>,
    #[serde(
        rename = "toolCalling",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub tool_calling: Option<bool>,
    #[serde(default, skip_serializing_if = "ModelCost::is_empty")]
    pub cost: ModelCost,
    #[serde(
        rename = "thinkingLevelMap",
        default,
        skip_serializing_if = "thinking_level_map_is_empty"
    )]
    pub thinking_level_map: Option<ThinkingLevelMap>,
}

impl Model {
    /// Converts persisted metadata into the live model shape consumed by a
    /// catalog. Missing or non-positive limits use the same safe defaults as
    /// the Go implementation.
    pub fn live_model(&self, config: &Config) -> LiveModel {
        let input = if self.input.is_empty() {
            vec!["text".to_owned()]
        } else {
            self.input.clone()
        };
        LiveModel {
            id: self.id.clone(),
            name: first_nonempty(&self.name, &human_name(&self.id)).to_owned(),
            api: if config.uses_prompt_tools(self) {
                PROMPT_TOOLS_API.to_owned()
            } else {
                OPENAI_COMPLETIONS_API.to_owned()
            },
            provider: OMNI_PROVIDER_ID.to_owned(),
            base_url: config.api_base_url(),
            reasoning: self.reasoning,
            thinking_level_map: self.thinking_level_map.clone().unwrap_or_default(),
            input,
            cost: self.cost.clone(),
            context_window: positive_or_default(self.context_window, DEFAULT_CONTEXT_WINDOW),
            max_tokens: positive_or_default(self.max_tokens, DEFAULT_MAX_TOKENS),
        }
    }
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !value
}

fn thinking_level_map_is_empty(value: &Option<ThinkingLevelMap>) -> bool {
    match value {
        None => true,
        Some(map) => map.is_empty(),
    }
}

fn positive_or_default(value: i64, default: u64) -> u64 {
    u64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

/// A runtime-ready OmniRoute model. Its JSON field names are compatible with
/// the application's general model catalog shape.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct LiveModel {
    pub id: String,
    pub name: String,
    pub api: String,
    pub provider: String,
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    pub reasoning: bool,
    #[serde(
        rename = "thinkingLevelMap",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub thinking_level_map: ThinkingLevelMap,
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub cost: ModelCost,
    #[serde(rename = "contextWindow")]
    pub context_window: u64,
    #[serde(rename = "maxTokens")]
    pub max_tokens: u64,
}

/// The dynamic provider entry produced from the persisted OmniRoute config.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct LiveCatalog {
    pub provider_id: String,
    pub provider_name: String,
    pub base_url: String,
    pub models: Vec<LiveModel>,
}

impl LiveCatalog {
    /// The routing aliases come first, then the synchronized models in their
    /// stored order; an alias the gateway also listed keeps its listed
    /// metadata. Models the filter rejects are left out.
    pub fn from_config(config: &Config, filter: &ModelFilter) -> Self {
        let models = auto_models()
            .into_iter()
            .filter(|auto| !config.models.iter().any(|model| model.id == auto.id))
            .chain(config.models.iter().cloned())
            .filter(|model| filter.allows(&model.id))
            .map(|model| model.live_model(config))
            .collect();
        Self {
            provider_id: OMNI_PROVIDER_ID.to_owned(),
            provider_name: OMNI_PROVIDER_NAME.to_owned(),
            base_url: config.api_base_url(),
            models,
        }
    }
}

/// Reports whether `id` is one of OmniRoute's built-in routing aliases.
pub fn is_auto_model(id: &str) -> bool {
    AUTO_MODELS.contains(&id)
}

/// The routing aliases with the metadata the upstream extension gives them:
/// text and image input, the default limits, and reasoning for the coding and
/// smart routes.
pub fn auto_models() -> Vec<Model> {
    AUTO_MODELS
        .iter()
        .map(|id| Model {
            id: (*id).to_owned(),
            name: (*id).to_owned(),
            reasoning: matches!(*id, "auto/coding" | "auto/smart"),
            input: vec!["text".to_owned(), "image".to_owned()],
            ..Model::default()
        })
        .collect()
}

/// A catalog owner can implement this to atomically replace its dynamic Omni
/// provider snapshot after a successful config synchronization.
pub trait LiveCatalogSink {
    fn replace_omniroute_catalog(&mut self, catalog: LiveCatalog);
}

/// Decodes, filters, merges, and sorts a `/v1/models` response.
pub fn parse_models_payload(payload: &[u8]) -> Result<Vec<Model>> {
    if payload.len() > MAX_RESPONSE_BYTES {
        return Err(OmniRouteError::ResponseTooLarge {
            limit: MAX_RESPONSE_BYTES,
        });
    }

    #[derive(Deserialize)]
    struct ModelsEnvelope {
        #[serde(default)]
        data: Option<Vec<Value>>,
    }

    let envelope: ModelsEnvelope =
        serde_json::from_slice(payload).map_err(OmniRouteError::InvalidModelsPayload)?;
    let mut by_id = BTreeMap::new();
    for value in envelope.data.unwrap_or_default() {
        let Some(mut model) = decode_model(&value) else {
            continue;
        };
        if let Some(previous) = by_id.remove(&model.id) {
            model = merge_model(previous, model);
        }
        by_id.insert(model.id.clone(), model);
    }

    let mut models: Vec<Model> = by_id.into_values().collect();
    models.sort_by(|left, right| {
        let left_owner = if left.owned_by.is_empty() {
            "zz"
        } else {
            &left.owned_by
        };
        let right_owner = if right.owned_by.is_empty() {
            "zz"
        } else {
            &right.owned_by
        };
        left_owner
            .cmp(right_owner)
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(models)
}

/// Decodes a single string or object entry in a `/v1/models` payload.
pub fn decode_model(value: &Value) -> Option<Model> {
    if let Some(id) = value.as_str() {
        if id.trim().is_empty() {
            return None;
        }
        return Some(Model {
            id: id.to_owned(),
            name: human_name(id),
            input: vec!["text".to_owned()],
            ..Model::default()
        });
    }

    let source: GatewayModel = serde_json::from_value(value.clone()).ok()?;
    let GatewayModel {
        id,
        name,
        owned_by,
        kind,
        input_modalities,
        input,
        output_modalities,
        output,
        context_length,
        max_input_tokens,
        max_output_tokens,
        max_tokens,
        reasoning,
        tool_calling,
        capabilities,
        pricing,
    } = source;
    let id = id.unwrap_or_default();
    if id.trim().is_empty() {
        return None;
    }
    let name = name.unwrap_or_default();
    let owned_by = owned_by.unwrap_or_default();
    let kind = kind.unwrap_or_default();
    let output = normalize_modalities(&first_nonempty_vec(output_modalities, output));
    if kind.eq_ignore_ascii_case("image") || (!output.is_empty() && !contains(&output, "text")) {
        return None;
    }

    let mut input = normalize_modalities(&first_nonempty_vec(input_modalities, input));
    if input.is_empty() {
        input.push("text".to_owned());
    }
    let capabilities = capabilities.unwrap_or_default();
    // Native tool calling is the default for every gateway model, as in the
    // upstream extension; only an explicit `tool_calling: false` selects the
    // prompt-emulated adapter. (The retired Go build guessed from a `-web`
    // suffix, which also caught models that handle tools natively.)
    let tool_calling = tool_calling.or(capabilities.tool_calling);

    let context_length = context_length.unwrap_or(0);
    let max_input_tokens = max_input_tokens.unwrap_or(0);
    let max_output_tokens = max_output_tokens.unwrap_or(0);
    let max_tokens = max_tokens.unwrap_or(0);
    Some(Model {
        id: id.clone(),
        name: if name.is_empty() {
            human_name(&id)
        } else {
            name
        },
        owned_by,
        context_window: if context_length == 0 {
            max_input_tokens
        } else {
            context_length
        },
        max_tokens: if max_output_tokens == 0 {
            max_tokens
        } else {
            max_output_tokens
        },
        reasoning: reasoning.unwrap_or(false)
            || capabilities.reasoning.unwrap_or(false)
            || capabilities.thinking.unwrap_or(false),
        input,
        tool_calling,
        cost: gateway_cost(pricing.as_ref()),
        ..Model::default()
    })
}

/// Maps `/v1/models` `pricing` onto the model cost the way upstream's
/// `normalizeCost` does (98ba0cb): the units already match (dollars per
/// million tokens), `cached` is a cache read and `cache_creation` a cache
/// write, and anything missing, negative, or not a number is zero. Read as
/// loose JSON so one odd field cannot drop the whole model.
fn gateway_cost(pricing: Option<&Value>) -> ModelCost {
    let Some(pricing) = pricing.and_then(Value::as_object) else {
        return ModelCost::default();
    };
    let rate = |name: &str| {
        pricing
            .get(name)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(0.0)
    };
    ModelCost {
        rates: ModelCostRates {
            input: rate("input"),
            output: rate("output"),
            cache_read: rate("cached"),
            cache_write: rate("cache_creation"),
        },
        tiers: Vec::new(),
    }
}

#[derive(Default, Deserialize)]
struct GatewayModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "owned_by")]
    owned_by: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default, rename = "input_modalities")]
    input_modalities: Option<Vec<String>>,
    #[serde(default)]
    input: Option<Vec<String>>,
    #[serde(default, rename = "output_modalities")]
    output_modalities: Option<Vec<String>>,
    #[serde(default)]
    output: Option<Vec<String>>,
    #[serde(default, rename = "context_length")]
    context_length: Option<i64>,
    #[serde(default, rename = "max_input_tokens")]
    max_input_tokens: Option<i64>,
    #[serde(default, rename = "max_output_tokens")]
    max_output_tokens: Option<i64>,
    #[serde(default, rename = "max_tokens")]
    max_tokens: Option<i64>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default, rename = "tool_calling")]
    tool_calling: Option<bool>,
    #[serde(default)]
    capabilities: Option<GatewayCapabilities>,
    #[serde(default)]
    pricing: Option<Value>,
}

#[derive(Default, Deserialize)]
struct GatewayCapabilities {
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    thinking: Option<bool>,
    #[serde(default, rename = "tool_calling")]
    tool_calling: Option<bool>,
}

/// Keeps only the text/image modalities, lowercased and deduplicated in
/// encounter order.
pub fn normalize_modalities(values: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    for value in values {
        let value = value.trim().to_ascii_lowercase();
        if matches!(value.as_str(), "text" | "image") && !contains(&normalized, &value) {
            normalized.push(value);
        }
    }
    normalized
}

pub fn merge_model(mut old: Model, next: Model) -> Model {
    if !next.name.is_empty() {
        old.name = next.name;
    }
    if !next.owned_by.is_empty() {
        old.owned_by = next.owned_by;
    }
    if next.context_window != 0 {
        old.context_window = next.context_window;
    }
    if next.max_tokens != 0 {
        old.max_tokens = next.max_tokens;
    }
    old.reasoning |= next.reasoning;
    old.input = union_modalities(&old.input, &next.input);
    if next.tool_calling.is_some() {
        old.tool_calling = next.tool_calling;
    }
    if next.cost.has_values() {
        old.cost = next.cost;
    }
    if next.thinking_level_map.is_some() {
        old.thinking_level_map = next.thinking_level_map;
    }
    old
}

pub fn human_name(id: &str) -> String {
    let name = id.rsplit('/').next().unwrap_or(id);
    name.replace(['-', '_'], " ")
        .split_whitespace()
        .map(capitalize_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalize_word(word: &str) -> String {
    let mut characters = word.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
        None => String::new(),
    }
}

fn first_nonempty<'a>(first: &'a str, second: &'a str) -> &'a str {
    if first.is_empty() { second } else { first }
}

fn first_nonempty_vec(first: Option<Vec<String>>, second: Option<Vec<String>>) -> Vec<String> {
    let first = first.unwrap_or_default();
    if first.is_empty() {
        second.unwrap_or_default()
    } else {
        first
    }
}

fn union_modalities(left: &[String], right: &[String]) -> Vec<String> {
    let mut combined = Vec::with_capacity(left.len() + right.len());
    combined.extend(left.iter().cloned());
    combined.extend(right.iter().cloned());
    normalize_modalities(&combined)
}

fn contains(values: &[String], target: &str) -> bool {
    values.iter().any(|value| value == target)
}

/// An abstract request method. Keeping it typed prevents a transport adapter
/// from inferring semantics from text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpMethod {
    Get,
    Post,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// A fully built request for an injected HTTP transport. It deliberately does
/// not implement `Debug`, so accidental logs do not expose Authorization.
#[derive(Clone, Eq, PartialEq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
    /// A tighter deadline than the transport's own, when the request has one.
    pub timeout: Option<Duration>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Error text returned by a concrete transport adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpTransportError {
    message: String,
}

impl HttpTransportError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for HttpTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for HttpTransportError {}

/// Supplies actual HTTP I/O. A host can implement this with its chosen HTTP
/// stack; no no-op, mock, or network-emulating implementation is provided.
pub trait HttpTransport {
    fn execute(
        &self,
        request: HttpRequest,
    ) -> std::result::Result<HttpResponse, HttpTransportError>;
}

/// Client for the public OpenAI-compatible OmniRoute API.
pub struct Client<'a, T: HttpTransport + ?Sized> {
    pub config: Config,
    api_key: String,
    transport: &'a T,
}

impl<'a, T: HttpTransport + ?Sized> Client<'a, T> {
    pub fn new(config: Config, api_key: impl Into<String>, transport: &'a T) -> Self {
        Self {
            config,
            api_key: api_key.into(),
            transport,
        }
    }

    /// Probes the gateway the way upstream's `checkHealth` does (c4f721f,
    /// c891f90): the lightweight `/api/health/ping` first, then `/v1/models`
    /// when the ping is not served. A 401/403 is a reachable gateway that
    /// refused the key, not an outage. An error means the gateway is down.
    pub fn health(&self) -> Result<Access> {
        let ping = self.send(
            HttpMethod::Get,
            &format!(
                "{}{PING_PATH}",
                self.config.server_url.trim_end_matches('/')
            ),
            None,
            Some(Duration::from_secs(PING_TIMEOUT_SECS)),
        );
        if let Ok(response) = ping {
            match response.status {
                200..=299 => return Ok(Access::Granted),
                401 | 403 => return Ok(Access::Rejected(response.status)),
                status if is_retryable_status(status) => {
                    return Err(status_error(&response));
                }
                // Older gateways have no ping route (404 and the like).
                _ => {}
            }
        }
        // A failed ping is not conclusive either: older gateways may not
        // answer it at all, so `/v1/models` decides.
        self.probe_models()
    }

    /// Probes `/v1/models`, the endpoint setup needs to work. Like the
    /// upstream extension it tries twice, because the first attempt warms an
    /// origin that cold-started after idle; a definite 4xx answer is not
    /// retried. Unlike upstream, a 4xx other than 401/403 (say, a 404 from
    /// something that is not OmniRoute) counts as down.
    pub fn probe_models(&self) -> Result<Access> {
        let url = format!("{}/models", self.config.api_base_url());
        let mut last_error = None;
        for _ in 0..HEALTH_ATTEMPTS {
            match self.send(HttpMethod::Get, &url, None, None) {
                Ok(response) => match response.status {
                    200..=299 => return Ok(Access::Granted),
                    401 | 403 => return Ok(Access::Rejected(response.status)),
                    status if is_retryable_status(status) => {
                        last_error = Some(status_error(&response));
                    }
                    _ => return Err(status_error(&response)),
                },
                Err(error) => last_error = Some(error),
            }
        }
        Err(
            last_error.unwrap_or(OmniRouteError::Transport(HttpTransportError::new(
                "health check made no attempt",
            ))),
        )
    }

    /// Smoke-tests `/v1/chat/completions` with one model and returns the
    /// reply text, or a bounded dump of an unexpected payload.
    pub fn test_chat(&self, model: &str) -> Result<String> {
        let body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "Reply with exactly: ok"}],
            "stream": false,
            "max_tokens": 8,
        });
        let payload = self.request(
            HttpMethod::Post,
            "/chat/completions",
            Some(serde_json::to_vec(&body).map_err(OmniRouteError::ConfigEncode)?),
        )?;
        let value: Value = serde_json::from_slice(&payload).map_err(|_| {
            OmniRouteError::InvalidChatReply(sanitize_gateway_text(&truncate(
                String::from_utf8_lossy(&payload).trim(),
                200,
            )))
        })?;
        let content = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .and_then(|choice| choice.get("message"))
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str)
            .map(|content| content.trim().to_owned());
        Ok(sanitize_gateway_text(
            &content.unwrap_or_else(|| truncate(&value.to_string(), 200)),
        ))
    }

    /// Fetches, normalizes, deduplicates, and sorts the public model catalog.
    pub fn fetch_models(&self) -> Result<Vec<Model>> {
        let payload = self.request(HttpMethod::Get, "/models", None)?;
        parse_models_payload(&payload)
    }

    fn request(
        &self,
        method: HttpMethod,
        endpoint: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let url = format!("{}{}", self.config.api_base_url(), endpoint);
        let response = self.send(method, &url, body, None)?;
        if !(200..300).contains(&response.status) {
            return Err(status_error(&response));
        }
        Ok(response.body)
    }

    /// Sends one request with the key, when there is a real one, and bounds
    /// the reply; the status is left to the caller.
    fn send(
        &self,
        method: HttpMethod,
        url: &str,
        body: Option<Vec<u8>>,
        timeout: Option<Duration>,
    ) -> Result<HttpResponse> {
        let mut headers = BTreeMap::from([("Accept".to_owned(), "application/json".to_owned())]);
        if body.is_some() {
            headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        }
        let api_key = self.api_key.trim();
        if !api_key.is_empty() && api_key != PUBLIC_API_KEY {
            headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
        }

        let response = self
            .transport
            .execute(HttpRequest {
                method,
                url: url.to_owned(),
                headers,
                body,
                timeout,
            })
            .map_err(OmniRouteError::Transport)?;
        if response.body.len() > MAX_RESPONSE_BYTES {
            return Err(OmniRouteError::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            });
        }
        Ok(response)
    }
}

/// What a reachable gateway made of the key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Granted,
    /// 401 or 403: the gateway answered and refused the key.
    Rejected(u16),
}

/// Server errors and request timeouts may clear on a retry (a cold start);
/// other statuses are the gateway's answer.
fn is_retryable_status(status: u16) -> bool {
    status >= 500 || status == 408
}

fn status_error(response: &HttpResponse) -> OmniRouteError {
    // The body is gateway-controlled text that ends up on a terminal line,
    // so escape sequences and line breaks are neutralized here rather than
    // trusted by every renderer downstream.
    let body = sanitize_gateway_text(&String::from_utf8_lossy(&response.body));
    OmniRouteError::HttpStatus {
        status: response.status,
        body: truncate(body.trim(), 500),
    }
}

fn truncate(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_owned();
    }
    let mut boundary = limit;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!("{}...", &value[..boundary])
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HealthStatus {
    Healthy,
    /// Reachable, but the gateway refused the key with this status.
    KeyRejected(u16),
    Down(String),
}

impl fmt::Display for HealthStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Healthy => formatter.write_str("healthy"),
            Self::KeyRejected(status) => write!(
                formatter,
                "reachable, but it rejected the API key (HTTP {status}); run /omni setup or set OMNIROUTE_API_KEY"
            ),
            Self::Down(error) => write!(formatter, "DOWN ({error})"),
        }
    }
}

/// Where the effective server URL came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServerSource {
    /// `omniroute.json` named it.
    ConfigFile,
    /// `OMNIROUTE_URL` overrode (or replaced) the file.
    Environment,
}

impl ServerSource {
    fn describe(self) -> &'static str {
        match self {
            Self::ConfigFile => "omniroute.json",
            Self::Environment => ENV_SERVER_URL,
        }
    }
}

/// The data rendered by `/omni status`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusReport {
    pub configured: bool,
    pub health: Option<HealthStatus>,
    pub server_url: Option<String>,
    pub server_source: Option<ServerSource>,
    /// Models imported by the last sync, not counting the routing aliases.
    pub model_count: usize,
    pub dashboard_url: Option<String>,
}

impl StatusReport {
    pub fn render(&self) -> String {
        if !self.configured {
            return unconfigured_message();
        }
        let health = self
            .health
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "DOWN (health unavailable)".to_owned());
        let source = self
            .server_source
            .map(|source| format!(" (from {})", source.describe()))
            .unwrap_or_default();
        format!(
            "OmniRoute: {health}\nServer: {}{source}\nModels: {} synced, {} routing aliases\nDashboard: {}",
            self.server_url.as_deref().unwrap_or_default(),
            self.model_count,
            AUTO_MODELS.len(),
            self.dashboard_url.as_deref().unwrap_or_default(),
        )
    }
}

fn unconfigured_message() -> String {
    format!("OmniRoute is unconfigured. Run /omni setup or set {ENV_SERVER_URL}.")
}

/// Implements the non-fatal health behavior of `/omni status`.
pub fn status_command<T: HttpTransport + ?Sized>(
    config_path: impl AsRef<Path>,
    url_override: Option<&str>,
    api_key: &str,
    transport: &T,
) -> Result<StatusReport> {
    let config = match Config::load_effective(config_path, url_override) {
        Ok(config) => config,
        Err(error) if error.is_not_found() => {
            return Ok(StatusReport {
                configured: false,
                health: None,
                server_url: None,
                server_source: None,
                model_count: 0,
                dashboard_url: None,
            });
        }
        Err(error) => return Err(error),
    };
    let health = match Client::new(config.clone(), api_key, transport).health() {
        Ok(Access::Granted) => HealthStatus::Healthy,
        Ok(Access::Rejected(status)) => HealthStatus::KeyRejected(status),
        Err(error) => HealthStatus::Down(error.to_string()),
    };
    Ok(StatusReport {
        configured: true,
        health: Some(health),
        server_url: Some(config.server_url.clone()),
        server_source: Some(server_source(url_override)),
        model_count: config.models.len(),
        dashboard_url: Some(config.dashboard()),
    })
}

fn server_source(url_override: Option<&str>) -> ServerSource {
    if url_override.is_some_and(|url| !url.trim().is_empty()) {
        ServerSource::Environment
    } else {
        ServerSource::ConfigFile
    }
}

/// Implements `/omni dashboard` without opening a browser.
pub fn dashboard_command(
    config_path: impl AsRef<Path>,
    url_override: Option<&str>,
) -> Result<String> {
    let config = load_configured(config_path.as_ref(), url_override, "dashboard")?;
    Ok(format!(
        "OmniRoute Dashboard: {}\nOpen it to manage combos, providers, usage, and request logs.",
        config.dashboard()
    ))
}

/// Result of a successful `/omni sync`.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncOutcome {
    pub previous_model_count: usize,
    pub model_count: usize,
    pub config: Config,
    pub catalog: LiveCatalog,
}

impl SyncOutcome {
    pub fn render(&self) -> String {
        format!(
            "Synced {} OmniRoute models (was {}). They are available under /model immediately, alongside the {} routing aliases.",
            self.model_count,
            self.previous_model_count,
            AUTO_MODELS.len()
        )
    }

    pub fn publish_to<S: LiveCatalogSink>(&self, sink: &mut S) {
        sink.replace_omniroute_catalog(self.catalog.clone());
    }
}

/// Fetches a live gateway catalog, saves it, and returns its runtime
/// conversion. The config is unchanged if the request or payload fails. With
/// `OMNIROUTE_URL` active the models are fetched from the override but the
/// file keeps whatever server it named, so unsetting the variable restores
/// the stored setup untouched.
pub fn sync_command<T: HttpTransport + ?Sized>(
    config_path: impl AsRef<Path>,
    url_override: Option<&str>,
    api_key: &str,
    transport: &T,
    synced_at_millis: i64,
) -> Result<SyncOutcome> {
    let config_path = config_path.as_ref();
    let mut config = load_configured(config_path, url_override, "sync")?;
    let models = Client::new(config.clone(), api_key, transport).fetch_models()?;
    let previous_model_count = config.models.len();
    replace_models(&mut config, models);
    config.synced_at = Some(synced_at_millis);
    persist_synced(config_path, &config)?;
    let catalog = config.live_catalog();
    Ok(SyncOutcome {
        previous_model_count,
        model_count: config.models.len(),
        config,
        catalog,
    })
}

/// Replaces the synchronized list. Before `promptToolModels` existed, the
/// only way to opt a model into prompt-emulated tools was a hand-set
/// `toolCalling: false` on its entry, which this replacement would drop.
/// A `false` the new listing does not report was therefore set by hand, so
/// its id moves to `promptToolModels`, which no sync rewrites. That leaves the
/// new list without it, so the move happens once.
fn replace_models(config: &mut Config, models: Vec<Model>) {
    let hand_set: Vec<String> = config
        .models
        .iter()
        .filter(|old| old.tool_calling == Some(false))
        .filter(|old| {
            // One that is not listed at all says nothing about how its flag
            // came to be set.
            models
                .iter()
                .any(|model| model.id == old.id && model.tool_calling.is_none())
        })
        .map(|old| old.id.clone())
        .collect();
    for id in hand_set {
        if !config
            .prompt_tool_models
            .iter()
            .any(|pattern| glob_matches(pattern, &id))
        {
            config.prompt_tool_models.push(id);
        }
    }
    config.models = models;
}

fn persist_synced(config_path: &Path, config: &Config) -> Result<()> {
    match Config::load(config_path) {
        Ok(stored) if stored.server_url != config.server_url => Config {
            server_url: stored.server_url,
            dashboard_url: stored.dashboard_url,
            ..config.clone()
        }
        .save(config_path),
        _ => config.save(config_path),
    }
}

pub fn sync_command_now<T: HttpTransport + ?Sized>(
    config_path: impl AsRef<Path>,
    url_override: Option<&str>,
    api_key: &str,
    transport: &T,
) -> Result<SyncOutcome> {
    sync_command(
        config_path,
        url_override,
        api_key,
        transport,
        unix_millis_now()?,
    )
}

/// Inputs collected by a CLI or fullscreen setup wizard. The API key remains
/// separate from config and is returned only as `credential_to_store`.
#[derive(Clone, Eq, PartialEq)]
pub struct SetupRequest {
    pub server_url: String,
    /// The key the probe and import send, already resolved: never a
    /// `$VARIABLE` or `!command` reference, which upstream learned not to
    /// send as a bearer value (cd4136e).
    pub api_key: String,
    /// What to store for later: the key as the user entered it, references
    /// included, or `None` to leave the current credential alone.
    pub credential: Option<String>,
    pub allow_default: bool,
}

/// A completed setup. Store `credential_to_store`, when present, in the
/// application's credential store, never in `omniroute.json`.
#[derive(Clone, PartialEq)]
pub struct SetupOutcome {
    pub config: Config,
    pub credential_to_store: Option<String>,
    /// The model import that follows a successful setup, as in the upstream
    /// extension: `Ok` carries the count, `Err` the reason it was skipped.
    pub sync: std::result::Result<usize, String>,
}

impl SetupOutcome {
    pub fn render(&self) -> String {
        match &self.sync {
            Ok(count) => format!(
                "OmniRoute setup complete. Synced {count} model(s); they are available under /model."
            ),
            Err(error) => format!(
                "OmniRoute setup complete, but the model sync failed: {error}. Run /omni sync once the gateway is reachable."
            ),
        }
    }
}

/// Validates a setup against the live gateway before writing config, then
/// imports the model list. A caller owns durable credential storage and must
/// persist `credential_to_store` separately after this succeeds.
pub fn setup_command_at<T: HttpTransport + ?Sized>(
    config_path: impl AsRef<Path>,
    request: SetupRequest,
    transport: &T,
    synced_at_millis: i64,
) -> Result<SetupOutcome> {
    let config_path = config_path.as_ref();
    let requested_url = if request.server_url.trim().is_empty() && request.allow_default {
        DEFAULT_SERVER_URL
    } else {
        request.server_url.as_str()
    };
    let server_url = normalize_server_url(requested_url)?;
    let mut config = match Config::load(config_path) {
        // The same gateway again: everything stored still applies,
        // including a hand-set `dashboardUrl`.
        Ok(current) if current.server_url == server_url => current,
        // Another gateway: its models and dashboard are not this one's, but
        // the user's model globs still describe what they want to see.
        Ok(current) => Config {
            server_url,
            include_models: current.include_models,
            exclude_models: current.exclude_models,
            prompt_tool_models: current.prompt_tool_models,
            ..Config::default()
        },
        Err(_) => Config {
            server_url,
            ..Config::default()
        },
    };
    let client = Client::new(config.clone(), request.api_key.as_str(), transport);
    // Setup proves the endpoint it will import from, not just the ping.
    if let Access::Rejected(status) = client.probe_models()? {
        return Err(OmniRouteError::KeyRejected { status });
    }
    config.save(config_path)?;

    let sync = match client.fetch_models() {
        Ok(models) => {
            replace_models(&mut config, models);
            config.synced_at = Some(synced_at_millis);
            config
                .save(config_path)
                .map(|()| config.models.len())
                .map_err(|error| error.to_string())
        }
        Err(error) => Err(error.to_string()),
    };

    Ok(SetupOutcome {
        config,
        credential_to_store: request
            .credential
            .map(|credential| credential.trim().to_owned())
            .filter(|credential| !credential.is_empty()),
        sync,
    })
}

/// Where `/omni models` got its list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelsSource {
    /// Fetched from the gateway just now.
    Live,
    /// The gateway did not answer; the last synchronized list is shown.
    Cached { error: String },
}

/// The data rendered by `/omni models [search]`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelsReport {
    pub models: Vec<Model>,
    pub query: String,
    pub source: ModelsSource,
    /// Models the include/exclude globs keep out of the listing.
    pub hidden: usize,
}

/// Lines shown before the listing is cut off, as in the upstream extension.
const MODEL_LINE_LIMIT: usize = 80;

impl ModelsReport {
    pub fn render(&self) -> String {
        let query = self.query.to_lowercase();
        let mut filtered: Vec<&Model> = self
            .models
            .iter()
            .filter(|model| {
                query.is_empty()
                    || format!("{} {}", model.id, model.name)
                        .to_lowercase()
                        .contains(&query)
            })
            .collect();
        filtered.sort_by(|left, right| {
            model_sort_key(&left.id)
                .cmp(&model_sort_key(&right.id))
                .then_with(|| left.id.cmp(&right.id))
        });

        let mut lines = vec![if query.is_empty() {
            format!("OmniRoute models ({})", self.models.len())
        } else {
            format!(
                "OmniRoute models matching {:?} ({} of {})",
                self.query,
                filtered.len(),
                self.models.len()
            )
        }];
        if let ModelsSource::Cached { error } = &self.source {
            lines.push(format!(
                "(showing the last synchronized list; the gateway did not answer: {error})"
            ));
        }
        if self.hidden > 0 {
            lines.push(format!(
                "({} more hidden by includeModels/excludeModels)",
                self.hidden
            ));
        }
        lines.push(String::new());
        let mut shown = 0;
        'groups: for (group, models) in group_models(&filtered) {
            lines.push(format!("-- {group} ({}) --", models.len()));
            for model in models {
                let mut tags = Vec::new();
                if model.reasoning {
                    tags.push("reasoning");
                }
                if contains(&model.input, "image") {
                    tags.push("vision");
                }
                let tags = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" | {}", tags.join(", "))
                };
                lines.push(format!(
                    "  {} | {} ctx | {} out{tags}",
                    model.id,
                    positive_or_default(model.context_window, DEFAULT_CONTEXT_WINDOW),
                    positive_or_default(model.max_tokens, DEFAULT_MAX_TOKENS),
                ));
                shown += 1;
                if shown >= MODEL_LINE_LIMIT {
                    break 'groups;
                }
            }
        }
        if filtered.is_empty() {
            lines.push("No models matched.".to_owned());
        } else if filtered.len() > shown {
            lines.push(format!(
                "... {} total; refine with /omni models <search>",
                filtered.len()
            ));
        }
        lines.join("\n")
    }
}

/// Routing aliases sort first, in their documented order.
fn model_sort_key(id: &str) -> String {
    match AUTO_MODELS.iter().position(|auto| *auto == id) {
        Some(index) => format!("0:{index:03}"),
        None => format!("1:{id}"),
    }
}

/// Groups by the id's vendor prefix, with the aliases first and models
/// without a prefix under "direct".
fn group_models<'a>(models: &[&'a Model]) -> Vec<(String, Vec<&'a Model>)> {
    let mut groups: Vec<(String, Vec<&'a Model>)> = Vec::new();
    for model in models {
        let group = if is_auto_model(&model.id) {
            "auto".to_owned()
        } else {
            match model.id.split_once('/') {
                Some((vendor, _)) => vendor.to_owned(),
                None => "direct".to_owned(),
            }
        };
        match groups.iter_mut().find(|(name, _)| *name == group) {
            Some((_, members)) => members.push(model),
            None => groups.push((group, vec![model])),
        }
    }
    groups.sort_by(
        |(left, _), (right, _)| match (left.as_str(), right.as_str()) {
            ("auto", "auto") => std::cmp::Ordering::Equal,
            ("auto", _) => std::cmp::Ordering::Less,
            (_, "auto") => std::cmp::Ordering::Greater,
            _ => left.cmp(right),
        },
    );
    groups
}

/// Implements `/omni models [search]`: a live listing when the gateway
/// answers, otherwise the synchronized list with the failure noted. Like
/// upstream, the listing is what the picker would show after the filters.
pub fn models_command<T: HttpTransport + ?Sized>(
    config_path: impl AsRef<Path>,
    url_override: Option<&str>,
    filter_overrides: &FilterOverrides,
    api_key: &str,
    transport: &T,
    query: &str,
) -> Result<ModelsReport> {
    let config = load_configured(config_path.as_ref(), url_override, "models")?;
    let (synced, source) = match Client::new(config.clone(), api_key, transport).fetch_models() {
        Ok(models) => (models, ModelsSource::Live),
        Err(error) => (
            config.models.clone(),
            ModelsSource::Cached {
                error: error.to_string(),
            },
        ),
    };
    let mut models: Vec<Model> = auto_models()
        .into_iter()
        .filter(|auto| !synced.iter().any(|model| model.id == auto.id))
        .collect();
    models.extend(synced);
    let filter = ModelFilter::new(&config, filter_overrides);
    let listed = models.len();
    models.retain(|model| filter.allows(&model.id));
    Ok(ModelsReport {
        hidden: listed - models.len(),
        models,
        query: query.trim().to_owned(),
        source,
    })
}

/// Implements `/omni test <model>`.
pub fn test_command<T: HttpTransport + ?Sized>(
    config_path: impl AsRef<Path>,
    url_override: Option<&str>,
    api_key: &str,
    transport: &T,
    model: &str,
) -> Result<String> {
    let model = model.trim();
    if model.is_empty() {
        return Err(OmniRouteError::TestModelRequired);
    }
    let config = load_configured(config_path.as_ref(), url_override, "test")?;
    let reply = Client::new(config, api_key, transport).test_chat(model)?;
    Ok(format!("Test {model}: {reply}"))
}

/// Implements `/omni config`: paths and the effective settings, never the
/// key itself.
pub fn config_command(
    config_path: impl AsRef<Path>,
    url_override: Option<&str>,
    filter_overrides: &FilterOverrides,
    credential_source: &str,
) -> Result<String> {
    let config_path = config_path.as_ref();
    let stored = match Config::load(config_path) {
        Ok(config) => Some(config),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error),
    };
    let effective = match Config::load_effective(config_path, url_override) {
        Ok(config) => Some(config),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error),
    };
    let synced = match effective.as_ref().and_then(|config| config.synced_at) {
        Some(millis) => format!(
            "{} synced at Unix ms {millis}",
            effective.as_ref().map_or(0, |config| config.models.len())
        ),
        None => "never synced".to_owned(),
    };
    let globs = |patterns: &[String], from_environment: bool, variable: &str| {
        if patterns.is_empty() {
            "none".to_owned()
        } else if from_environment {
            format!("{} (from {variable})", patterns.join(", "))
        } else {
            patterns.join(", ")
        }
    };
    let filter = effective
        .as_ref()
        .map_or_else(ModelFilter::default, |config| {
            ModelFilter::new(config, filter_overrides)
        });
    let prompt_tools = effective
        .as_ref()
        .map(|config| config.prompt_tool_models.join(", "))
        .filter(|patterns| !patterns.is_empty())
        .unwrap_or_else(|| "none".to_owned());
    Ok(format!(
        "Config:     {} ({})\nServer:     {}{}\nProvider:   {OMNI_PROVIDER_ID}\nCredential: {}\nModels:     {synced}; {} routing aliases always available\nInclude:    {}\nExclude:    {}\nPrompt tools: {prompt_tools}",
        config_path.display(),
        if stored.is_some() {
            "present"
        } else {
            "absent"
        },
        effective
            .as_ref()
            .map_or_else(unconfigured_message, |config| config.server_url.clone()),
        effective
            .as_ref()
            .map(|_| format!(" (from {})", server_source(url_override).describe()))
            .unwrap_or_default(),
        if credential_source.is_empty() {
            "none (public gateway)"
        } else {
            credential_source
        },
        AUTO_MODELS.len(),
        globs(
            &filter.include,
            filter_overrides.include.is_some(),
            ENV_INCLUDE_MODELS
        ),
        globs(
            &filter.exclude,
            filter_overrides.exclude.is_some(),
            ENV_EXCLUDE_MODELS
        ),
    ))
}

/// The `/omni help` text.
pub fn help_text() -> String {
    format!(
        "OmniRoute commands\n\n/omni                  Status\n/omni setup [url]      Configure server URL and API key\n/omni sync             Sync models to the /model picker\n/omni models [search]  Browse models\n/omni test <model>     Smoke-test /v1/chat/completions\n/omni dashboard        Show the OmniRoute dashboard URL\n/omni config           Show config paths and current settings\n/omni help             Show this help\n\nEnvironment: {ENV_SERVER_URL} overrides the server, OMNIROUTE_API_KEY the key, {ENV_INCLUDE_MODELS} and {ENV_EXCLUDE_MODELS} the model globs."
    )
}

/// The command word parsed from `/omni [command]`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliCommand {
    Status,
    Dashboard,
    Sync,
    /// `setup [url]`; empty when the URL is to be prompted for.
    Setup(String),
    /// `models [search]`.
    Models(String),
    /// `test <model>`.
    Test(String),
    Config,
    Help,
}

impl CliCommand {
    /// Parses the argument list. Missing or blank commands default to status.
    pub fn parse<I, S>(arguments: I) -> Result<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut arguments = arguments.into_iter();
        let command = arguments
            .next()
            .map(|argument| argument.as_ref().trim().to_ascii_lowercase())
            .unwrap_or_else(|| "status".to_owned());
        let rest = || {
            arguments
                .map(|argument| argument.as_ref().trim().to_owned())
                .filter(|argument| !argument.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        };
        match command.as_str() {
            "" | "status" => Ok(Self::Status),
            "dashboard" | "dash" => Ok(Self::Dashboard),
            "sync" => Ok(Self::Sync),
            "setup" => Ok(Self::Setup(rest())),
            "models" => Ok(Self::Models(rest())),
            "test" => Ok(Self::Test(rest())),
            "config" => Ok(Self::Config),
            "help" => Ok(Self::Help),
            _ => Err(OmniRouteError::UnknownCommand(command)),
        }
    }

    /// The subcommand words, for completion.
    pub const WORDS: [&'static str; 8] = [
        "status",
        "setup",
        "sync",
        "models",
        "test",
        "dashboard",
        "config",
        "help",
    ];
}

/// A command invocation with setup inputs already gathered by the caller.
pub enum CommandInvocation {
    Status,
    Dashboard,
    Sync,
    Setup(SetupRequest),
    Models(String),
    Test(String),
    Config,
    Help,
}

impl From<CliCommand> for CommandInvocation {
    fn from(command: CliCommand) -> Self {
        match command {
            CliCommand::Status => Self::Status,
            CliCommand::Dashboard => Self::Dashboard,
            CliCommand::Sync => Self::Sync,
            CliCommand::Setup(server_url) => Self::Setup(SetupRequest {
                server_url,
                api_key: String::new(),
                credential: None,
                allow_default: false,
            }),
            CliCommand::Models(query) => Self::Models(query),
            CliCommand::Test(model) => Self::Test(model),
            CliCommand::Config => Self::Config,
            CliCommand::Help => Self::Help,
        }
    }
}

/// Dependencies supplied by a CLI frontend. They are explicit to keep clock,
/// transport, and credential acquisition outside this standalone module.
pub struct CommandContext<'a, T: HttpTransport + ?Sized> {
    pub config_path: &'a Path,
    /// `OMNIROUTE_URL`, when set.
    pub url_override: Option<&'a str>,
    /// `OMNIROUTE_INCLUDE_MODELS`/`OMNIROUTE_EXCLUDE_MODELS`, when set.
    pub filter_overrides: &'a FilterOverrides,
    pub api_key: &'a str,
    /// Where `api_key` came from, for `/omni config`; empty for none.
    pub credential_source: &'a str,
    pub transport: &'a T,
    pub synced_at_millis: i64,
}

/// Result of a CLI-oriented command without writing to stdout or stderr.
pub enum CommandOutput {
    Status(StatusReport),
    Dashboard(String),
    Sync(SyncOutcome),
    Setup(SetupOutcome),
    Models(ModelsReport),
    Test(String),
    Config(String),
    Help(String),
}

impl CommandOutput {
    pub fn render(&self) -> String {
        match self {
            Self::Status(status) => status.render(),
            Self::Dashboard(output) | Self::Test(output) | Self::Config(output) => output.clone(),
            Self::Help(output) => output.clone(),
            Self::Sync(outcome) => outcome.render(),
            Self::Setup(outcome) => outcome.render(),
            Self::Models(report) => report.render(),
        }
    }
}

/// Dispatches an already-parsed command. The caller supplies the real
/// transport and any setup input; this function performs no terminal I/O.
pub fn execute_command<T: HttpTransport + ?Sized>(
    context: CommandContext<'_, T>,
    invocation: CommandInvocation,
) -> Result<CommandOutput> {
    match invocation {
        CommandInvocation::Status => status_command(
            context.config_path,
            context.url_override,
            context.api_key,
            context.transport,
        )
        .map(CommandOutput::Status),
        CommandInvocation::Dashboard => {
            dashboard_command(context.config_path, context.url_override)
                .map(CommandOutput::Dashboard)
        }
        CommandInvocation::Sync => sync_command(
            context.config_path,
            context.url_override,
            context.api_key,
            context.transport,
            context.synced_at_millis,
        )
        .map(CommandOutput::Sync),
        CommandInvocation::Setup(request) => {
            if request.server_url.trim().is_empty() && !request.allow_default {
                return Err(OmniRouteError::SetupInputRequired);
            }
            setup_command_at(
                context.config_path,
                request,
                context.transport,
                context.synced_at_millis,
            )
            .map(CommandOutput::Setup)
        }
        CommandInvocation::Models(query) => models_command(
            context.config_path,
            context.url_override,
            context.filter_overrides,
            context.api_key,
            context.transport,
            &query,
        )
        .map(CommandOutput::Models),
        CommandInvocation::Test(model) => test_command(
            context.config_path,
            context.url_override,
            context.api_key,
            context.transport,
            &model,
        )
        .map(CommandOutput::Test),
        CommandInvocation::Config => config_command(
            context.config_path,
            context.url_override,
            context.filter_overrides,
            context.credential_source,
        )
        .map(CommandOutput::Config),
        CommandInvocation::Help => Ok(CommandOutput::Help(help_text())),
    }
}

/// Returns the current Unix timestamp in milliseconds for callers that do not
/// need deterministic timestamp injection.
pub fn unix_millis_now() -> Result<i64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| OmniRouteError::ClockBeforeUnixEpoch)?;
    i64::try_from(duration.as_millis()).map_err(|_| OmniRouteError::ClockOutOfRange)
}

fn load_configured(
    path: &Path,
    url_override: Option<&str>,
    command: &'static str,
) -> Result<Config> {
    match Config::load_effective(path, url_override) {
        Ok(config) => Ok(config),
        Err(error) if error.is_not_found() => Err(OmniRouteError::Unconfigured { command }),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn test_directory(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after Unix epoch")
            .as_nanos();
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "goshcoder-omniroute-{label}-{}-{nanos}-{sequence}",
            process::id()
        ));
        fs::create_dir_all(&path).expect("create test directory");
        path
    }

    struct StatusTransport(u16, &'static [u8]);

    impl HttpTransport for StatusTransport {
        fn execute(
            &self,
            _request: HttpRequest,
        ) -> std::result::Result<HttpResponse, HttpTransportError> {
            Ok(HttpResponse {
                status: self.0,
                body: self.1.to_vec(),
            })
        }
    }

    #[test]
    fn gateway_error_bodies_lose_control_characters_before_display() {
        let transport = StatusTransport(503, b"upstream \x1b[31mdown\r\n\x07retry later");
        let config = Config {
            server_url: "http://gw.example".to_owned(),
            ..Config::default()
        };
        let error = Client::new(config, "key", &transport)
            .health()
            .expect_err("a 503 must be reported");
        let rendered = error.to_string();
        assert!(
            !rendered.chars().any(char::is_control),
            "control characters must not reach the terminal: {rendered:?}"
        );
        assert!(
            rendered.starts_with("OmniRoute returned 503: upstream  [31mdown"),
            "unexpected rendering: {rendered:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn saving_through_a_symlink_updates_the_linked_file() {
        let root = test_directory("symlink");
        let real = root.join("dotfiles").join("omniroute.json");
        fs::create_dir_all(real.parent().expect("parent")).expect("create dotfiles directory");
        fs::write(&real, "{}").expect("seed linked config");
        let link = root.join("omniroute.json");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");

        let config = Config {
            server_url: "http://gw.example".to_owned(),
            ..Config::default()
        };
        config.save(&link).expect("save through link");

        assert!(
            fs::symlink_metadata(&link)
                .expect("link metadata")
                .file_type()
                .is_symlink(),
            "the atomic replace must keep the user's link in place"
        );
        let stored = fs::read_to_string(&real).expect("read linked file");
        assert!(
            stored.contains("gw.example"),
            "the linked file must hold the saved config: {stored}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn config_validation_normalizes_and_persists_atomically() {
        assert_eq!(
            normalize_server_url(" https://example.com/gateway/v1/?ignored=true#fragment ")
                .expect("normalize URL"),
            "https://example.com/gateway"
        );
        for invalid in [
            "",
            "gateway.example",
            "ftp://gateway.example",
            "https:///v1",
            "https://user:secret@gateway.example",
            "https://gateway.example:70000",
        ] {
            assert!(
                normalize_server_url(invalid).is_err(),
                "{invalid:?} should be rejected"
            );
        }

        let directory = test_directory("config");
        let path = directory.join("omniroute.json");
        let config = Config {
            server_url: "https://example.com/gateway/v1".to_owned(),
            models: vec![Model {
                id: "combo/code".to_owned(),
                input: vec!["text".to_owned()],
                ..Model::default()
            }],
            ..Config::default()
        };
        config.save(&path).expect("save config");
        Config {
            server_url: "https://example.com/replaced".to_owned(),
            ..config.clone()
        }
        .save(&path)
        .expect("atomically replace config");

        let loaded = Config::load(&path).expect("load config");
        assert_eq!(loaded.server_url, "https://example.com/replaced");
        assert_eq!(loaded.models.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            assert_eq!(
                fs::metadata(&path)
                    .expect("config metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn model_conversion_preserves_metadata_and_selects_prompt_tools() {
        let config = Config {
            server_url: "https://gateway.example".to_owned(),
            ..Config::default()
        };
        let model = Model {
            id: "vendor/chat-web".to_owned(),
            tool_calling: Some(false),
            reasoning: true,
            thinking_level_map: Some(BTreeMap::from([(
                "high".to_owned(),
                Some("extended".to_owned()),
            )])),
            cost: ModelCost {
                rates: ModelCostRates {
                    input: 1.5,
                    output: 2.5,
                    ..ModelCostRates::default()
                },
                ..ModelCost::default()
            },
            ..Model::default()
        };

        let live = model.live_model(&config);
        assert_eq!(live.id, "vendor/chat-web");
        assert_eq!(live.name, "Chat Web");
        assert_eq!(live.api, PROMPT_TOOLS_API);
        assert_eq!(live.provider, OMNI_PROVIDER_ID);
        assert_eq!(live.base_url, "https://gateway.example/v1");
        assert_eq!(live.input, vec!["text"]);
        assert_eq!(live.context_window, DEFAULT_CONTEXT_WINDOW);
        assert_eq!(live.max_tokens, DEFAULT_MAX_TOKENS);
        assert!(live.reasoning);
        assert_eq!(
            live.thinking_level_map.get("high"),
            Some(&Some("extended".to_owned()))
        );
        assert_eq!(live.cost.rates.input, 1.5);
    }

    #[test]
    fn payload_parsing_filters_merges_and_normalizes_models() {
        let models = parse_models_payload(
            br#"{
                "data": [
                    {
                        "id": "cgpt-web/code",
                        "name": "Code Web",
                        "owned_by": "web",
                        "input_modalities": ["TEXT", "IMAGE", "audio", "text"],
                        "context_length": 400000,
                        "capabilities": {"reasoning": true}
                    },
                    {
                        "id": "cgpt-web/code",
                        "owned_by": "web",
                        "max_output_tokens": 32000
                    },
                    {
                        "id": "image-only",
                        "type": "image",
                        "output_modalities": ["image"]
                    },
                    {
                        "id": "direct-no-tools",
                        "tool_calling": false,
                        "output_modalities": ["text"]
                    },
                    {
                        "id": "thinker",
                        "reasoning": true
                    },
                    "plain-model"
                ]
            }"#,
        )
        .expect("parse models payload");

        assert_eq!(models.len(), 4);
        assert!(
            models
                .iter()
                .find(|model| model.id == "thinker")
                .is_some_and(|model| model.reasoning),
            "a top-level reasoning flag is honoured"
        );
        let web = models
            .iter()
            .find(|model| model.id == "cgpt-web/code")
            .expect("merged web model");
        assert_eq!(web.context_window, 400_000);
        assert_eq!(web.max_tokens, 32_000);
        assert!(web.reasoning);
        assert_eq!(web.input, vec!["text", "image"]);
        assert_eq!(
            web.tool_calling, None,
            "a -web suffix no longer implies prompt-emulated tools"
        );
        assert_eq!(
            models
                .iter()
                .find(|model| model.id == "direct-no-tools")
                .and_then(|model| model.tool_calling),
            Some(false)
        );
        assert_eq!(
            models
                .iter()
                .find(|model| model.id == "plain-model")
                .map(|model| model.name.as_str()),
            Some("Plain Model")
        );
        assert_eq!(models[0].id, "cgpt-web/code");
    }

    /// Records every request and answers from a scripted queue.
    struct ScriptedTransport {
        responses: std::sync::Mutex<std::collections::VecDeque<Result<HttpResponse>>>,
        requests: std::sync::Mutex<Vec<HttpRequest>>,
    }

    impl ScriptedTransport {
        fn new(
            responses: impl IntoIterator<Item = std::result::Result<(u16, &'static str), &'static str>>,
        ) -> Self {
            Self {
                responses: std::sync::Mutex::new(
                    responses
                        .into_iter()
                        .map(|response| match response {
                            Ok((status, body)) => Ok(HttpResponse {
                                status,
                                body: body.as_bytes().to_vec(),
                            }),
                            Err(message) => {
                                Err(OmniRouteError::Transport(HttpTransportError::new(message)))
                            }
                        })
                        .collect(),
                ),
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().expect("requests lock").clone()
        }
    }

    impl HttpTransport for ScriptedTransport {
        fn execute(
            &self,
            request: HttpRequest,
        ) -> std::result::Result<HttpResponse, HttpTransportError> {
            self.requests.lock().expect("requests lock").push(request);
            let next = self
                .responses
                .lock()
                .expect("responses lock")
                .pop_front()
                .unwrap_or_else(|| {
                    Err(OmniRouteError::Transport(HttpTransportError::new(
                        "no scripted response left",
                    )))
                });
            match next {
                Ok(response) => Ok(response),
                Err(OmniRouteError::Transport(error)) => Err(error),
                Err(other) => Err(HttpTransportError::new(other.to_string())),
            }
        }
    }

    const MODELS_PAYLOAD: &str = r#"{"data": [
        {"id": "openai/gpt-x", "owned_by": "openai", "context_length": 200000, "max_output_tokens": 32000},
        {"id": "auto", "owned_by": "omniroute", "context_length": 1000000},
        {"id": "local-llm", "reasoning": true}
    ]}"#;

    fn models_transport() -> ScriptedTransport {
        ScriptedTransport::new([Ok((200, MODELS_PAYLOAD))])
    }

    #[test]
    fn a_chat_test_that_gets_no_json_reports_what_came_back() {
        let config = Config::new("http://gw.example").expect("config");
        let transport = ScriptedTransport::new([
            Ok((200, "data: {\"choices\":[]}\n\n")),
            Ok((200, r#"{"choices":[{"message":{"content":" ok "}}]}"#)),
        ]);
        let client = Client::new(config, "", &transport);
        let error = client.test_chat("m").expect_err("streamed reply");
        let message = error.to_string();
        assert!(message.contains("not a JSON chat completion"), "{message}");
        assert!(message.contains("data: "), "{message}");
        assert!(!message.contains("models"), "{message}");
        assert_eq!(client.test_chat("m").expect("json reply"), "ok");
    }

    #[test]
    fn routing_aliases_precede_synced_models_and_keep_gateway_metadata() {
        let mut config = Config::new("http://gw.example").expect("config");
        config.models = parse_models_payload(MODELS_PAYLOAD.as_bytes()).expect("payload");
        let catalog = config.live_catalog();
        let ids = catalog
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>();
        // "auto" was listed by the gateway, so it is not duplicated and keeps
        // the listed context window; the other aliases are still prepended.
        assert_eq!(
            ids,
            [
                "auto/coding",
                "auto/fast",
                "auto/cheap",
                "auto/offline",
                "auto/smart",
                "auto/lkgp",
                "auto/best-chat",
                "auto/best-coding",
                "auto/best-fast",
                "auto/best-vision",
                "auto/best-reasoning",
                "auto",
                "openai/gpt-x",
                "local-llm",
            ]
        );
        let auto = catalog
            .models
            .iter()
            .find(|model| model.id == "auto")
            .expect("auto");
        assert_eq!(auto.context_window, 1_000_000);
        let coding = catalog
            .models
            .iter()
            .find(|model| model.id == "auto/coding")
            .expect("auto/coding");
        assert!(coding.reasoning);
        assert_eq!(coding.input, ["text", "image"]);
        assert_eq!(coding.context_window, DEFAULT_CONTEXT_WINDOW);
        assert_eq!(coding.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(coding.api, OPENAI_COMPLETIONS_API);
        assert!(is_auto_model("auto/lkgp") && !is_auto_model("auto/x"));
    }

    #[test]
    fn health_retries_once_and_never_sends_the_public_placeholder() {
        // No ping route answers, the first models probe hits a cold start.
        let transport =
            ScriptedTransport::new([Err("connection failed"), Err("timeout"), Ok((200, "{}"))]);
        let config = Config::new("http://gw.example/v1/").expect("config");
        assert_eq!(
            Client::new(config.clone(), PUBLIC_API_KEY, &transport)
                .health()
                .expect("the retry succeeds"),
            Access::Granted
        );
        let requests = transport.requests();
        let urls = requests
            .iter()
            .map(|request| request.url.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            urls,
            [
                "http://gw.example/api/health/ping",
                "http://gw.example/v1/models",
                "http://gw.example/v1/models",
            ]
        );
        assert_eq!(
            requests[0].timeout,
            Some(Duration::from_secs(PING_TIMEOUT_SECS))
        );
        assert_eq!(requests[1].timeout, None, "models keep the full budget");
        assert!(
            requests
                .iter()
                .all(|request| !request.headers.contains_key("Authorization"))
        );

        let keyed = ScriptedTransport::new([Ok((200, "{}"))]);
        Client::new(config, "secret", &keyed)
            .health()
            .expect("healthy");
        assert_eq!(keyed.requests().len(), 1, "a served ping is enough");
        assert_eq!(
            keyed.requests()[0].headers.get("Authorization"),
            Some(&"Bearer secret".to_owned())
        );

        let down = ScriptedTransport::new([Err("timeout"), Err("timeout"), Err("timeout")]);
        let error = Client::new(Config::default(), "", &down)
            .health()
            .expect_err("every attempt failed");
        assert!(error.to_string().contains("timeout"));
        assert_eq!(down.requests().len(), 1 + HEALTH_ATTEMPTS);
    }

    #[test]
    fn health_tells_a_refused_key_from_an_outage() {
        let config = Config::new("http://gw.example").expect("config");
        let probe = |responses: Vec<std::result::Result<(u16, &'static str), &'static str>>| {
            let transport = ScriptedTransport::new(responses);
            let outcome = Client::new(config.clone(), "key", &transport).health();
            (outcome, transport.requests().len())
        };

        let (outcome, sent) = probe(vec![Ok((401, "no"))]);
        assert_eq!(outcome.expect("reachable"), Access::Rejected(401));
        assert_eq!(sent, 1);
        // Without a ping route, /v1/models decides, and a refusal is final.
        let (outcome, sent) = probe(vec![Ok((404, "")), Ok((403, "no"))]);
        assert_eq!(outcome.expect("reachable"), Access::Rejected(403));
        assert_eq!(sent, 2);
        let (outcome, sent) = probe(vec![Ok((404, "")), Ok((200, "{}"))]);
        assert_eq!(outcome.expect("reachable"), Access::Granted);
        assert_eq!(sent, 2);
        // A failing ping server is down without a second opinion.
        let (outcome, sent) = probe(vec![Ok((503, "busy"))]);
        assert!(outcome.expect_err("down").to_string().contains("503"));
        assert_eq!(sent, 1);
        // Something answering 404 everywhere is not a gateway; no retry.
        let (outcome, sent) = probe(vec![Ok((404, "")), Ok((404, "not found"))]);
        assert!(outcome.expect_err("down").to_string().contains("404"));
        assert_eq!(sent, 2);
        // A 5xx from /v1/models is retried like a transport failure.
        let (outcome, sent) = probe(vec![Err("refused"), Ok((502, "")), Ok((200, "{}"))]);
        assert_eq!(outcome.expect("recovered"), Access::Granted);
        assert_eq!(sent, 3);

        let directory = test_directory("status-rejected");
        let path = directory.join("omniroute.json");
        config.save(&path).expect("save");
        let rejected = ScriptedTransport::new([Ok((401, "bad key"))]);
        let report = status_command(&path, None, "wrong", &rejected).expect("status");
        assert_eq!(report.health, Some(HealthStatus::KeyRejected(401)));
        let rendered = report.render();
        assert!(
            rendered.contains("OmniRoute: reachable, but it rejected the API key (HTTP 401)"),
            "{rendered}"
        );
        assert!(!rendered.contains("DOWN"));
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn gateway_pricing_becomes_the_model_cost() {
        let models = parse_models_payload(
            br#"{"data": [
                {"id": "prov/full", "pricing": {"input": 3, "output": 15, "cached": 0.3, "cache_creation": 3.75}},
                {"id": "prov/partial", "pricing": {"input": 1}},
                {"id": "prov/odd", "pricing": {"input": "3", "output": -2, "cached": 0.5}, "context_length": 1000},
                {"id": "prov/free"},
                {"id": "prov/garbled", "pricing": "cheap"}
            ]}"#,
        )
        .expect("payload");
        let cost = |id: &str| {
            models
                .iter()
                .find(|model| model.id == id)
                .unwrap_or_else(|| panic!("{id} is kept"))
                .cost
                .rates
                .clone()
        };
        assert_eq!(
            cost("prov/full"),
            ModelCostRates {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
            }
        );
        assert_eq!(
            cost("prov/partial"),
            ModelCostRates {
                input: 1.0,
                ..ModelCostRates::default()
            }
        );
        assert_eq!(
            cost("prov/odd"),
            ModelCostRates {
                cache_read: 0.5,
                ..ModelCostRates::default()
            },
            "strings and negatives are zero, and the model survives them"
        );
        assert_eq!(cost("prov/free"), ModelCostRates::default());
        assert_eq!(cost("prov/garbled"), ModelCostRates::default());

        let mut config = Config::new("http://gw.example").expect("config");
        config.models = models;
        let live = config.live_catalog();
        let full = live
            .models
            .iter()
            .find(|model| model.id == "prov/full")
            .expect("live model");
        assert_eq!(full.cost.rates.output, 15.0);
    }

    #[test]
    fn globs_match_like_upstream() {
        for (pattern, id, expected) in [
            ("openai/*", "openai/gpt-5", true),
            ("openai/*", "openai/o/deep", true),
            ("openai/*", "xopenai/gpt", false),
            ("*/deprecated*", "openai/deprecated-old", true),
            ("*/deprecated*", "openai/old-deprecated", false),
            ("gpt-?", "gpt-5", true),
            ("gpt-?", "gpt-55", false),
            ("*", "", true),
            ("a*b*c", "abxbc", true),
            ("a*b*c", "abxbd", false),
            ("*x", "*ax", true),
            ("gpt.5", "gpt-5", false),
        ] {
            assert_eq!(
                glob_matches(pattern, id),
                expected,
                "{pattern:?} against {id:?}"
            );
        }
    }

    #[test]
    fn filters_shape_the_picker_but_never_the_stored_list() {
        let directory = test_directory("filters");
        let path = directory.join("omniroute.json");
        // The upstream config also accepts a comma-separated string.
        fs::write(
            &path,
            r#"{"serverUrl": "http://gw.example", "includeModels": "openai/*, anthropic/*", "excludeModels": ["*/deprecated*", "auto/best-*"]}"#,
        )
        .expect("seed config");
        let transport = ScriptedTransport::new([Ok((
            200,
            r#"{"data": ["openai/gpt-5", "anthropic/claude", "google/gemini", "openai/deprecated-old"]}"#,
        ))]);
        let outcome = sync_command(&path, None, "", &transport, 3).expect("sync");
        let stored = Config::load(&path).expect("stored");
        assert_eq!(stored.models.len(), 4, "the stored list stays complete");
        assert_eq!(stored.include_models, ["openai/*", "anthropic/*"]);

        let ids = |catalog: &LiveCatalog| {
            catalog
                .models
                .iter()
                .map(|model| model.id.clone())
                .collect::<Vec<_>>()
        };
        let expected_aliases = AUTO_MODELS
            .iter()
            .filter(|id| !id.starts_with("auto/best-"))
            .map(|id| (*id).to_owned());
        assert_eq!(
            ids(&outcome.catalog),
            expected_aliases
                .clone()
                .chain(["anthropic/claude".to_owned(), "openai/gpt-5".to_owned()])
                .collect::<Vec<_>>(),
            "aliases skip the include list but not the exclude list"
        );

        let overrides = FilterOverrides::from_lookup(|name| {
            (name == ENV_INCLUDE_MODELS).then(|| "google/*".to_owned())
        });
        assert_eq!(
            ids(&stored.live_catalog_with(&overrides)),
            expected_aliases
                .chain(["google/gemini".to_owned()])
                .collect::<Vec<_>>(),
            "the environment replaces the file's include list"
        );
        let report =
            models_command(&path, None, &overrides, "", &models_transport(), "").expect("listing");
        assert_eq!(
            report.hidden,
            2 + 5,
            "openai/gpt-x and local-llm miss the include list; the five best-* aliases are excluded"
        );
        assert!(
            report
                .render()
                .contains("(7 more hidden by includeModels/excludeModels)")
        );
        let shown = config_command(&path, None, &overrides, "").expect("config");
        assert!(shown.contains("Include:    google/* (from OMNIROUTE_INCLUDE_MODELS)"));
        assert!(shown.contains("Exclude:    */deprecated*, auto/best-*"));

        // Nothing above wrote the override into the file.
        let after = fs::read_to_string(&path).expect("read config");
        assert!(!after.contains("google/*"), "{after}");
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn prompt_tool_models_survive_a_sync_and_hand_set_flags_migrate_once() {
        let directory = test_directory("prompt-tools");
        let path = directory.join("omniroute.json");
        let model = |id: &str, tool_calling: Option<bool>| Model {
            id: id.to_owned(),
            tool_calling,
            ..Model::default()
        };
        Config {
            server_url: "http://gw.example".to_owned(),
            dashboard_url: "http://dash.example".to_owned(),
            models: vec![
                model("hand-set", Some(false)),
                model("reported", Some(false)),
                model("native", None),
            ],
            prompt_tool_models: vec!["vendor/*".to_owned()],
            ..Config::default()
        }
        .save(&path)
        .expect("seed config");
        let payload = r#"{"data": [
            {"id": "hand-set"},
            {"id": "reported", "tool_calling": false},
            {"id": "native"},
            {"id": "vendor/chat"}
        ]}"#;
        let api = |config: &Config, id: &str| {
            config
                .live_catalog()
                .models
                .into_iter()
                .find(|model| model.id == id)
                .map(|model| model.api)
                .unwrap_or_else(|| panic!("{id} is listed"))
        };

        for _ in 0..2 {
            let transport = ScriptedTransport::new([Ok((200, payload))]);
            sync_command(&path, None, "", &transport, 4).expect("sync");
            let stored = Config::load(&path).expect("stored");
            assert_eq!(
                stored.prompt_tool_models,
                ["vendor/*", "hand-set"],
                "the hand-set flag moved once; a reported one stays on its model"
            );
            assert_eq!(api(&stored, "hand-set"), PROMPT_TOOLS_API);
            assert_eq!(api(&stored, "reported"), PROMPT_TOOLS_API);
            assert_eq!(api(&stored, "vendor/chat"), PROMPT_TOOLS_API);
            assert_eq!(api(&stored, "native"), OPENAI_COMPLETIONS_API);
            assert_eq!(stored.dashboard_url, "http://dash.example");
        }

        // Setup against the same gateway starts from what is stored.
        let transport = ScriptedTransport::new([Ok((200, "{}")), Ok((200, payload))]);
        setup_command_at(
            &path,
            SetupRequest {
                server_url: "http://gw.example/v1".to_owned(),
                api_key: String::new(),
                credential: None,
                allow_default: true,
            },
            &transport,
            5,
        )
        .expect("setup");
        let stored = Config::load(&path).expect("stored");
        assert_eq!(stored.dashboard_url, "http://dash.example");
        assert_eq!(stored.prompt_tool_models, ["vendor/*", "hand-set"]);
        assert_eq!(api(&stored, "hand-set"), PROMPT_TOOLS_API);

        // Another gateway: its dashboard is gone, the user's globs stay.
        let transport = ScriptedTransport::new([Ok((200, "{}")), Ok((200, payload))]);
        setup_command_at(
            &path,
            SetupRequest {
                server_url: "http://other.example".to_owned(),
                api_key: String::new(),
                credential: None,
                allow_default: true,
            },
            &transport,
            6,
        )
        .expect("setup");
        let stored = Config::load(&path).expect("stored");
        assert_eq!(stored.dashboard_url, "");
        assert_eq!(stored.prompt_tool_models, ["vendor/*", "hand-set"]);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn environment_url_overrides_the_file_and_sync_keeps_the_stored_server() {
        let directory = test_directory("env-override");
        let path = directory.join("omniroute.json");

        let missing = Config::load_effective(&path, None).expect_err("no file");
        assert!(missing.is_not_found());
        let from_env = Config::load_effective(&path, Some(" http://env.example/v1 "))
            .expect("the override stands in for the file");
        assert_eq!(from_env.server_url, "http://env.example");
        assert!(from_env.models.is_empty());

        Config::new("http://file.example")
            .expect("config")
            .save(&path)
            .expect("save");
        let effective =
            Config::load_effective(&path, Some("http://env.example")).expect("override applies");
        assert_eq!(effective.server_url, "http://env.example");

        let transport = models_transport();
        let outcome =
            sync_command(&path, Some("http://env.example"), "", &transport, 7).expect("sync");
        assert_eq!(outcome.model_count, 3);
        assert_eq!(outcome.config.server_url, "http://env.example");
        assert_eq!(transport.requests()[0].url, "http://env.example/v1/models");
        let stored = Config::load(&path).expect("stored config");
        assert_eq!(
            stored.server_url, "http://file.example",
            "the override must not be written into the file"
        );
        assert_eq!(stored.models.len(), 3);
        assert_eq!(stored.synced_at, Some(7));
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn setup_imports_models_and_reports_a_failed_import_without_losing_the_config() {
        let directory = test_directory("setup-sync");
        let path = directory.join("omniroute.json");
        let transport = ScriptedTransport::new([Ok((200, "{}")), Ok((200, MODELS_PAYLOAD))]);
        let outcome = setup_command_at(
            &path,
            SetupRequest {
                server_url: "http://gw.example".to_owned(),
                api_key: String::new(),
                credential: None,
                allow_default: true,
            },
            &transport,
            9,
        )
        .expect("setup");
        assert_eq!(outcome.sync, Ok(3));
        assert_eq!(
            outcome.credential_to_store, None,
            "a kept key leaves auth.json alone"
        );
        assert!(outcome.render().contains("Synced 3 model(s)"));
        let stored = Config::load(&path).expect("stored");
        assert_eq!(stored.models.len(), 3);
        assert_eq!(stored.synced_at, Some(9));

        let failing = ScriptedTransport::new([Ok((200, "{}")), Err("connection failed")]);
        let outcome = setup_command_at(
            &path,
            SetupRequest {
                server_url: "http://other.example".to_owned(),
                api_key: "k".to_owned(),
                credential: Some(" k ".to_owned()),
                allow_default: true,
            },
            &failing,
            10,
        )
        .expect("setup still succeeds");
        assert!(outcome.sync.is_err());
        assert!(outcome.render().contains("Run /omni sync"));
        assert_eq!(outcome.credential_to_store.as_deref(), Some("k"));
        assert_eq!(
            Config::load(&path).expect("stored").server_url,
            "http://other.example"
        );

        let unreachable = ScriptedTransport::new([Err("down"), Err("down")]);
        assert!(
            setup_command_at(
                &path,
                SetupRequest {
                    server_url: "http://dead.example".to_owned(),
                    api_key: String::new(),
                    credential: None,
                    allow_default: true,
                },
                &unreachable,
                11,
            )
            .is_err(),
            "an unreachable gateway is not saved"
        );
        assert_eq!(
            Config::load(&path).expect("stored").server_url,
            "http://other.example"
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn models_command_lists_live_models_grouped_and_falls_back_to_the_cache() {
        let directory = test_directory("models");
        let path = directory.join("omniroute.json");
        let mut config = Config::new("http://gw.example").expect("config");
        config.models = vec![Model {
            id: "cached/only".to_owned(),
            ..Model::default()
        }];
        config.save(&path).expect("save");

        let none = FilterOverrides::default();
        let report =
            models_command(&path, None, &none, "", &models_transport(), "").expect("listing");
        assert_eq!(report.source, ModelsSource::Live);
        assert_eq!(report.hidden, 0);
        let rendered = report.render();
        assert!(
            rendered.starts_with(
                "OmniRoute models (14)\n\n-- auto (12) --\n  auto | 1000000 ctx | 16384 out\n  auto/coding | 128000 ctx | 16384 out | reasoning, vision"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("hidden"));
        assert!(
            rendered.contains("-- direct (1) --\n  local-llm | 128000 ctx | 16384 out | reasoning")
        );
        assert!(rendered.contains("-- openai (1) --\n  openai/gpt-x | 200000 ctx | 32000 out"));
        let direct_index = rendered.find("-- direct").expect("direct group");
        let openai_index = rendered.find("-- openai").expect("openai group");
        assert!(
            direct_index < openai_index,
            "groups after auto sort by name"
        );

        let filtered = models_command(&path, None, &none, "", &models_transport(), "GPT")
            .expect("filtered listing")
            .render();
        assert!(filtered.contains("openai/gpt-x") && !filtered.contains("local-llm"));
        assert!(
            filtered.starts_with("OmniRoute models matching \"GPT\" (1 of 14)"),
            "the count describes what is listed: {filtered}"
        );
        assert!(
            models_command(
                &path,
                None,
                &none,
                "",
                &models_transport(),
                "nothing-matches"
            )
            .expect("listing")
            .render()
            .contains("No models matched.")
        );

        let down = ScriptedTransport::new([Err("connection failed")]);
        let cached = models_command(&path, None, &none, "", &down, "").expect("cached listing");
        assert!(matches!(cached.source, ModelsSource::Cached { .. }));
        let rendered = cached.render();
        assert!(rendered.contains("last synchronized list"));
        assert!(rendered.contains("cached/only"));
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn test_command_posts_a_completion_and_returns_the_reply() {
        let directory = test_directory("test-chat");
        let path = directory.join("omniroute.json");
        Config::new("http://gw.example")
            .expect("config")
            .save(&path)
            .expect("save");
        let transport = ScriptedTransport::new([Ok((
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":" ok\u001b[0m "}}]}"#,
        ))]);
        let output = test_command(&path, None, "secret", &transport, "auto/fast").expect("test");
        assert_eq!(output, "Test auto/fast: ok [0m");
        let request = &transport.requests()[0];
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.url, "http://gw.example/v1/chat/completions");
        assert_eq!(
            request.headers.get("Content-Type").map(String::as_str),
            Some("application/json")
        );
        let body: Value =
            serde_json::from_slice(request.body.as_deref().expect("body")).expect("json body");
        assert_eq!(body["model"], "auto/fast");
        assert_eq!(body["stream"], false);
        assert_eq!(body["max_tokens"], 8);
        assert_eq!(body["messages"][0]["content"], "Reply with exactly: ok");

        assert!(matches!(
            test_command(&path, None, "", &transport, "  "),
            Err(OmniRouteError::TestModelRequired)
        ));
        let odd = ScriptedTransport::new([Ok((200, r#"{"error":"no choices"}"#))]);
        assert_eq!(
            test_command(&path, None, "", &odd, "m").expect("test"),
            r#"Test m: {"error":"no choices"}"#
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn cli_commands_parse_their_arguments_and_status_reports_the_setup() {
        assert_eq!(
            CliCommand::parse(Vec::<String>::new()).expect("status"),
            CliCommand::Status
        );
        assert_eq!(
            CliCommand::parse([" Dash "]).expect("dashboard"),
            CliCommand::Dashboard
        );
        assert_eq!(
            CliCommand::parse(["models", "gpt", "", "4"]).expect("models"),
            CliCommand::Models("gpt 4".to_owned())
        );
        assert_eq!(
            CliCommand::parse(["test", "auto/fast"]).expect("test"),
            CliCommand::Test("auto/fast".to_owned())
        );
        assert_eq!(
            CliCommand::parse(["config"]).expect("config"),
            CliCommand::Config
        );
        assert_eq!(CliCommand::parse(["help"]).expect("help"), CliCommand::Help);
        assert_eq!(
            CliCommand::parse(["setup"]).expect("setup"),
            CliCommand::Setup(String::new())
        );
        assert_eq!(
            CliCommand::parse(["setup", "http://gw.example:20128"]).expect("setup with a URL"),
            CliCommand::Setup("http://gw.example:20128".to_owned())
        );
        let error = CliCommand::parse(["log"]).expect_err("log is not ported");
        assert!(error.to_string().contains("models"));
        for word in CliCommand::WORDS {
            assert!(CliCommand::parse([word]).is_ok(), "{word} must parse");
        }
        assert!(help_text().contains("/omni test <model>"));

        let directory = test_directory("status");
        let path = directory.join("omniroute.json");
        let transport = ScriptedTransport::new([]);
        let report = status_command(&path, None, "", &transport).expect("status");
        assert!(!report.configured);
        assert!(report.render().contains("/omni setup"));
        assert!(transport.requests().is_empty(), "nothing to probe yet");
        let none = FilterOverrides::default();
        assert!(
            config_command(&path, None, &none, "")
                .expect("config")
                .contains("(absent)")
        );

        let mut config = Config::new("http://gw.example").expect("config");
        config.models = vec![Model {
            id: "m".to_owned(),
            ..Model::default()
        }];
        config.synced_at = Some(5);
        config.save(&path).expect("save");
        let healthy = ScriptedTransport::new([Ok((200, "{}"))]);
        let report = status_command(&path, None, PUBLIC_API_KEY, &healthy).expect("status");
        assert_eq!(report.health, Some(HealthStatus::Healthy));
        assert_eq!(report.server_source, Some(ServerSource::ConfigFile));
        let rendered = report.render();
        assert!(rendered.contains("OmniRoute: healthy"));
        assert!(rendered.contains("Server: http://gw.example (from omniroute.json)"));
        assert!(rendered.contains("Models: 1 synced, 12 routing aliases"));

        let down = ScriptedTransport::new([]);
        let report = status_command(&path, Some("http://env.example"), "", &down).expect("status");
        assert!(matches!(report.health, Some(HealthStatus::Down(_))));
        assert_eq!(report.server_source, Some(ServerSource::Environment));
        assert!(report.render().contains("(from OMNIROUTE_URL)"));

        let shown = config_command(
            &path,
            Some("http://env.example"),
            &none,
            "OMNIROUTE_API_KEY",
        )
        .expect("config");
        assert!(shown.contains("(present)"));
        assert!(shown.contains("Server:     http://env.example (from OMNIROUTE_URL)"));
        assert!(shown.contains("Credential: OMNIROUTE_API_KEY"));
        assert!(shown.contains("1 synced at Unix ms 5"));
        assert!(shown.contains("Include:    none"));
        assert!(shown.contains("Prompt tools: none"));
        assert!(!shown.contains("secret"));
        fs::remove_dir_all(directory).ok();
    }
}
