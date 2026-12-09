//! The one sign-in GoshCoder performs, and what a stored login is worth.
//!
//! GoshCoder reaches models with an API key, or runs a coding agent the user
//! has installed and signed in to. It does not sign in to a vendor's
//! subscription as that vendor's own program. What is left here is
//! OpenRouter's flow for third-party applications (PKCE in the browser, with
//! a loopback callback), which registers no client and mints an API key the
//! user can see and revoke in their OpenRouter account; requests name
//! GoshCoder as their user agent.
//!
//! The module has no dependency on the terminal UI: callers supply an
//! [`OAuthInteraction`] (the CLI's terminal prompts, or the fullscreen
//! interface's composer). `auth login` and `/login` go through
//! [`OAuthClient::login_and_persist`].
//!
//! How the catalog uses it: a login stored in `auth.json` owns its provider,
//! so it is looked at before any environment key and one that cannot be used
//! never falls back to one. [`stored_login_key`] says whether it can be:
//! nothing is renewed, here or anywhere else in GoshCoder.

use std::{
    collections::BTreeMap,
    env,
    error::Error,
    fmt,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TryRecvError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{
    Method,
    blocking::Client,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::catalog::{CatalogError, Credential, CredentialStore};

/// The exchange of a code for a key is bounded independently from a model
/// request.
pub const DEFAULT_TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The maximum response body of that exchange retained in memory.
pub const MAX_TOKEN_RESPONSE_BYTES: usize = 1024 * 1024;

/// The user agent of every request GoshCoder makes, a sign-in's and a
/// model's alike, so a provider sees that it is GoshCoder asking.
pub const OAUTH_USER_AGENT: &str = concat!("goshcoder/", env!("CARGO_PKG_VERSION"));

/// Result type used by this module.
pub type Result<T> = std::result::Result<T, OAuthError>;

/// Errors intentionally avoid including credential values.
#[derive(Debug)]
pub enum OAuthError {
    Cancelled,
    UnsupportedFlow {
        provider: String,
    },
    InvalidConfiguration(String),
    InvalidUrl(String),
    Transport(String),
    /// The provider refused to exchange the authorization code for a key.
    ExchangeFailed {
        provider: &'static str,
        status: u16,
        detail: String,
    },
    /// The provider answered the exchange with something that holds no key.
    InvalidExchangeResponse {
        provider: &'static str,
    },
    InvalidAuthorizationInput,
    Callback(String),
    Storage(CatalogError),
}

impl fmt::Display for OAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("OAuth login was cancelled"),
            Self::UnsupportedFlow { provider } => {
                write!(
                    formatter,
                    "no OAuth login flow is available for {provider:?}"
                )
            }
            Self::InvalidConfiguration(message) => formatter.write_str(message),
            Self::InvalidUrl(message) => write!(formatter, "invalid OAuth URL: {message}"),
            Self::Transport(message) => {
                write!(formatter, "OAuth network request failed: {message}")
            }
            Self::ExchangeFailed {
                provider,
                status,
                detail,
            } => write!(
                formatter,
                "{provider} did not exchange the authorization code for a key (status {status}): {detail}; start the login again"
            ),
            Self::InvalidExchangeResponse { provider } => write!(
                formatter,
                "{provider} answered the authorization code with an incomplete or invalid response"
            ),
            Self::InvalidAuthorizationInput => {
                formatter.write_str("no authorization code was provided")
            }
            Self::Callback(message) => {
                write!(formatter, "OAuth loopback callback failed: {message}")
            }
            Self::Storage(error) => write!(formatter, "OAuth credential storage failed: {error}"),
        }
    }
}

impl Error for OAuthError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

/// Cooperative cancellation for prompts and loopback waiting.
#[derive(Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(OAuthError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Environment lookup used for the callback host override.
pub trait OAuthEnvironment: Send + Sync {
    fn value(&self, name: &str) -> Option<String>;
}

impl OAuthEnvironment for BTreeMap<String, String> {
    fn value(&self, name: &str) -> Option<String> {
        self.get(name).filter(|value| !value.is_empty()).cloned()
    }
}

/// Process-backed environment lookup for command-line use.
#[derive(Default)]
pub struct ProcessEnvironment;

impl OAuthEnvironment for ProcessEnvironment {
    fn value(&self, name: &str) -> Option<String> {
        env::var(name).ok().filter(|value| !value.is_empty())
    }
}

/// The providers a login may be stored for in `auth.json` that GoshCoder
/// uses: the one it signs in to, and one another tool does.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum OAuthProviderId {
    OpenRouter,
    Radius,
}

impl OAuthProviderId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::Radius => "radius",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "openrouter" => Some(Self::OpenRouter),
            "radius" => Some(Self::Radius),
            _ => None,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::OpenRouter => "OpenRouter",
            Self::Radius => "Radius",
        }
    }
}

/// Whether GoshCoder implements a login flow for the provider, or only knows its name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OAuthFlowSupport {
    Implemented,
    MetadataOnly,
}

/// Static provider metadata for login selectors and status views.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderMetadata {
    pub id: OAuthProviderId,
    pub display_name: &'static str,
    pub flow_support: OAuthFlowSupport,
}

const PROVIDER_METADATA: &[ProviderMetadata] = &[
    // pi's `auth/oauth/openrouter.ts`: a PKCE browser flow that mints a
    // permanent, user-controlled API key rather than a refreshable token.
    ProviderMetadata {
        id: OAuthProviderId::OpenRouter,
        display_name: "OpenRouter",
        flow_support: OAuthFlowSupport::Implemented,
    },
    // Also `oauth: true` in Go provider metadata, with no flow to port.
    ProviderMetadata {
        id: OAuthProviderId::Radius,
        display_name: "Radius",
        flow_support: OAuthFlowSupport::MetadataOnly,
    },
];

/// Returns every OAuth-marked Go provider, including metadata-only entries.
pub fn provider_metadata() -> &'static [ProviderMetadata] {
    PROVIDER_METADATA
}

/// Looks up OAuth metadata by provider ID.
pub fn metadata_for(provider: OAuthProviderId) -> &'static ProviderMetadata {
    PROVIDER_METADATA
        .iter()
        .find(|metadata| metadata.id == provider)
        .expect("every OAuthProviderId has static metadata")
}

/// Returns the providers GoshCoder has a sign-in for.
pub fn implemented_provider_ids() -> Vec<&'static str> {
    PROVIDER_METADATA
        .iter()
        .filter(|metadata| metadata.flow_support == OAuthFlowSupport::Implemented)
        .map(|metadata| metadata.id.as_str())
        .collect()
}

/// The provider GoshCoder can sign in to under this id, if there is one.
pub fn login_flow(provider_id: &str) -> Option<OAuthProviderId> {
    OAuthProviderId::parse(provider_id)
        .filter(|provider| metadata_for(*provider).flow_support == OAuthFlowSupport::Implemented)
}

/// The key a stored login authenticates requests with, or `None` when the
/// login can no longer be used.
///
/// OpenRouter's is the API key its sign-in minted, which does not expire
/// (pi returns it unchanged where it would refresh a token). Radius's is an
/// access token another tool signed in for and renews; GoshCoder has no flow
/// that could, so the token serves until its expiry and not after.
pub fn stored_login_key(
    provider: OAuthProviderId,
    credential: &Credential,
    now: SystemTime,
) -> Option<&str> {
    let access = credential.access();
    if access.is_empty() {
        return None;
    }
    match provider {
        OAuthProviderId::OpenRouter => Some(access),
        OAuthProviderId::Radius => {
            (unix_millis(now) < credential.expires_at_ms()).then_some(access)
        }
    }
}

fn unix_millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

/// A PKCE verifier and its RFC 7636 S256 challenge.
///
/// The verifier is secret enough to authorize a code exchange and is therefore
/// intentionally not `Debug`.
#[derive(Clone, Eq, PartialEq)]
pub struct PkcePair {
    verifier: String,
    challenge: String,
}

impl PkcePair {
    pub fn verifier(&self) -> &str {
        &self.verifier
    }

    pub fn challenge(&self) -> &str {
        &self.challenge
    }
}

/// Generates a 32-byte PKCE verifier and the corresponding S256 challenge.
///
/// `uuid` is already a direct dependency with its `v7` feature enabled.
/// Eight v7 UUID samples are hashed to retain at least 256 bits of fresh
/// native CSPRNG material while avoiding a new random-number dependency.
pub fn generate_pkce() -> PkcePair {
    let verifier = URL_SAFE_NO_PAD.encode(random_material(b"goshcoder/oauth/pkce"));
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    PkcePair {
        verifier,
        challenge,
    }
}

/// Generates an opaque value nobody can guess: a callback path, or a token.
pub fn random_state() -> String {
    URL_SAFE_NO_PAD.encode(random_material(b"goshcoder/oauth/state"))
}

fn random_material(domain: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(domain);
    for _ in 0..8 {
        digest.update(Uuid::now_v7().as_bytes());
    }
    digest.finalize().into()
}

/// Finds the authorization code in what was pasted by hand: a complete
/// redirect URI, its query string, or the bare code.
pub fn parse_authorization_input(input: &str) -> Option<String> {
    let value = input.trim();
    if value.is_empty() {
        return None;
    }

    if let Ok(url) = Url::parse(value)
        && !url.scheme().is_empty()
        && url.host_str().is_some()
    {
        return Some(query_value(&url, "code")).filter(|code| !code.is_empty());
    }

    if value.contains("code=") {
        return url::form_urlencoded::parse(value.as_bytes())
            .find(|(name, _)| name == "code")
            .map(|(_, code)| code.into_owned())
            .filter(|code| !code.is_empty());
    }

    Some(value.to_owned())
}

/// The provider's reason when a pasted redirect URL carries `error=` rather
/// than a code.
fn redirect_error(input: &str) -> Option<String> {
    let url = Url::parse(input.trim()).ok()?;
    let error = query_value(&url, "error");
    if error.is_empty() {
        return None;
    }
    let description = query_value(&url, "error_description");
    Some(if description.is_empty() {
        error
    } else {
        description
    })
}

/// The question a sign-in asks while it waits for the browser: for the
/// redirect URL or the code, pasted by hand. `cancellation` is cancelled once
/// the answer is no longer wanted, and a blocking UI must observe it.
#[derive(Clone)]
pub struct OAuthPrompt {
    pub message: String,
    /// An example of what to paste (the redirect URL), not a label.
    pub placeholder: String,
    pub cancellation: CancellationToken,
}

/// Progress data a terminal UI must display without blocking the flow.
///
/// It intentionally does not implement `Debug`: an authorization URL carries
/// the address the code is sent back to.
#[derive(Clone)]
pub struct OAuthEvent {
    pub kind: OAuthEventKind,
    pub message: String,
    pub authorization_url: Option<String>,
    pub instructions: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OAuthEventKind {
    Info,
    AuthorizationUrl,
    Progress,
}

impl OAuthEvent {
    fn info(message: impl Into<String>) -> Self {
        Self {
            kind: OAuthEventKind::Info,
            message: message.into(),
            authorization_url: None,
            instructions: String::new(),
        }
    }

    fn authorization_url(url: &Url) -> Self {
        Self {
            kind: OAuthEventKind::AuthorizationUrl,
            message: String::new(),
            authorization_url: Some(url.as_str().to_owned()),
            instructions: "Complete login in your browser. If the browser is on another machine, paste the final redirect URL here.".to_owned(),
        }
    }

    fn progress(message: impl Into<String>) -> Self {
        Self {
            kind: OAuthEventKind::Progress,
            message: message.into(),
            authorization_url: None,
            instructions: String::new(),
        }
    }
}

/// Abstraction used by OAuth flows to interact with Ratatui, a CLI, or tests.
///
/// `prompt` must return promptly after `prompt.cancellation` is cancelled.
/// That lets a loopback callback win its race with a manual paste prompt.
pub trait OAuthInteraction: Send + Sync {
    fn prompt(&self, prompt: OAuthPrompt) -> Result<String>;
    fn notify(&self, event: OAuthEvent);
}

/// Browser launcher abstraction. Browser launch failure is intentionally
/// non-fatal because the URL is always shown and may be opened elsewhere.
pub trait BrowserOpener: Send + Sync {
    fn open(&self, url: &Url) -> Result<()>;
}

/// Production browser opener using the platform's URL launcher.
#[derive(Default)]
pub struct SystemBrowser;

impl BrowserOpener for SystemBrowser {
    fn open(&self, url: &Url) -> Result<()> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(OAuthError::InvalidUrl(
                "refusing to open a non-HTTP authorization URL".to_owned(),
            ));
        }

        #[cfg(target_os = "windows")]
        let result = Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url.as_str()])
            .spawn();
        #[cfg(target_os = "macos")]
        let result = Command::new("open").arg(url.as_str()).spawn();
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        let result = Command::new("xdg-open").arg(url.as_str()).spawn();

        result
            .map(|_| ())
            .map_err(|error| OAuthError::Transport(format!("could not open browser: {error}")))
    }
}

/// Browser opener suitable for headless use and unit tests.
#[derive(Default)]
pub struct NoopBrowser;

impl BrowserOpener for NoopBrowser {
    fn open(&self, _: &Url) -> Result<()> {
        Ok(())
    }
}

/// A single callback connection may take this long to deliver its request
/// line. Browsers redirect in milliseconds; only a stuck or hostile client
/// needs more.
const CALLBACK_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CALLBACK_REQUEST_LIMIT: usize = 16 * 1024;

/// A validated loopback callback listener. It accepts only the expected
/// path, and returns an escaped, no-store browser response.
///
/// OpenRouter sends no `state` with its redirect, so the path is what a
/// request has to know: the sign-in makes it up at random, and a stray
/// request to the port cannot complete a login.
///
/// Anything one connection does wrong (a malformed or oversized request, a
/// reset socket, a client that never finishes) is answered or dropped and
/// then forgotten: the login keeps waiting for the browser's real callback or
/// the manual paste. Only cancellation ends the wait from here.
pub struct LoopbackCallbackServer {
    listener: TcpListener,
    expected_path: String,
    request_timeout: Duration,
}

impl LoopbackCallbackServer {
    /// Binds a loopback-only callback listener. `localhost` and literal
    /// loopback IPs are accepted; wildcard and remote interfaces are refused.
    pub fn bind(host: &str, port: u16, path: &str) -> Result<Self> {
        if !is_loopback_host(host) {
            return Err(OAuthError::Callback(format!(
                "callback host must be loopback, got {host:?}"
            )));
        }
        if !path.starts_with('/') {
            return Err(OAuthError::Callback(
                "callback path must begin with '/'".to_owned(),
            ));
        }
        let listener = TcpListener::bind((host, port)).map_err(|error| {
            OAuthError::Callback(format!("cannot listen on {host}:{port}: {error}"))
        })?;
        if !listener
            .local_addr()
            .map(|address| address.ip().is_loopback())
            .unwrap_or(false)
        {
            return Err(OAuthError::Callback(
                "callback listener did not bind to loopback".to_owned(),
            ));
        }
        listener.set_nonblocking(true).map_err(|error| {
            OAuthError::Callback(format!("cannot configure callback listener: {error}"))
        })?;
        Ok(Self {
            listener,
            expected_path: path.to_owned(),
            request_timeout: CALLBACK_REQUEST_TIMEOUT,
        })
    }

    /// Bounds how long one connection may take to send its request line.
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener.local_addr().map_err(|error| {
            OAuthError::Callback(format!("cannot inspect callback address: {error}"))
        })
    }

    /// Accepts and validates at most one pending callback.
    pub fn try_accept(&self, cancellation: &CancellationToken) -> Result<Option<CallbackOutcome>> {
        let (stream, _) = match self.listener.accept() {
            Ok(pair) => pair,
            // A peer that vanished between connect and accept, or a passing
            // resource shortage, is not a reason to abandon the login.
            Err(_) => return Ok(None),
        };
        self.handle_connection(stream, cancellation)
    }

    fn handle_connection(
        &self,
        mut stream: TcpStream,
        cancellation: &CancellationToken,
    ) -> Result<Option<CallbackOutcome>> {
        // macOS and Windows hand out the accepted socket in the listener's
        // non-blocking mode, which would turn the timed reads below into a
        // busy loop and could drop the confirmation page on a full buffer.
        let _ = stream.set_nonblocking(false);
        let request = match read_callback_request(&mut stream, self.request_timeout, cancellation)?
        {
            CallbackRead::Request { line, host } => {
                // A page on another site can reach a loopback port through
                // DNS rebinding; its requests then carry that site's name.
                if host
                    .as_deref()
                    .is_some_and(|host| !is_loopback_authority(host))
                {
                    let _ = write_callback_page(&mut stream, 400, "Unexpected Host header.");
                    return Ok(None);
                }
                line
            }
            CallbackRead::Reject { status, message } => {
                let _ = write_callback_page(&mut stream, status, message);
                return Ok(None);
            }
        };
        let mut fields = request.split_whitespace();
        let method = fields.next().unwrap_or_default();
        let target = fields.next().unwrap_or_default();
        if method != "GET" {
            let _ = write_callback_page(&mut stream, 405, "Only GET callbacks are supported.");
            return Ok(None);
        }

        let Ok(parsed) = Url::parse(&format!("http://localhost{target}")) else {
            let _ = write_callback_page(&mut stream, 400, "Callback request target is invalid.");
            return Ok(None);
        };
        if parsed.path() != self.expected_path {
            let _ = write_callback_page(&mut stream, 404, "Callback route not found.");
            return Ok(None);
        }
        let error = query_value(&parsed, "error");
        if !error.is_empty() {
            let description = query_value(&parsed, "error_description");
            let reason = if description.is_empty() {
                error
            } else {
                description
            };
            let _ = write_callback_page(
                &mut stream,
                400,
                &format!("Sign-in did not complete: {reason}"),
            );
            return Ok(Some(CallbackOutcome::Denied(reason)));
        }
        let code = query_value(&parsed, "code");
        if code.is_empty() {
            let _ = write_callback_page(&mut stream, 400, "Missing authorization code.");
            return Ok(None);
        }
        // The browser waits on this connection while the code is exchanged,
        // so its page reports how the sign-in actually ended.
        Ok(Some(CallbackOutcome::Authorized(PendingCallback {
            code,
            stream,
        })))
    }
}

/// What one valid callback request carried.
pub enum CallbackOutcome {
    /// The provider redirected with a code; the browser is still waiting for
    /// its page.
    Authorized(PendingCallback),
    /// The provider redirected with an error, already shown in the browser.
    Denied(String),
}

/// An authorization code whose browser connection has not been answered yet.
/// Dropping it closes the connection without a page.
///
/// This intentionally avoids `Debug` because `code` is exchangeable for a
/// key.
pub struct PendingCallback {
    pub code: String,
    stream: TcpStream,
}

impl PendingCallback {
    /// Answers the browser with the outcome of the code exchange.
    pub fn finish<T>(mut self, provider: &str, outcome: &Result<T>) {
        let _ = match outcome {
            Ok(_) => write_callback_page(
                &mut self.stream,
                200,
                &format!(
                    "Signed in to {provider}. You can close this window and return to GoshCoder."
                ),
            ),
            // Every error already names its provider.
            Err(error) => write_callback_page(&mut self.stream, 502, &error.to_string()),
        };
    }
}

/// Whether a `Host` header value names this machine, with or without a port.
fn is_loopback_authority(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    is_loopback_host(host)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

/// Outcome of reading one callback connection's request line. A rejection
/// carries the response the caller sends, so exactly one response is written
/// per connection.
enum CallbackRead {
    Request {
        line: String,
        /// The `Host` header, checked against DNS rebinding.
        host: Option<String>,
    },
    Reject {
        status: u16,
        message: &'static str,
    },
}

fn read_callback_request(
    stream: &mut TcpStream,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<CallbackRead> {
    if stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .is_err()
    {
        return Ok(CallbackRead::Reject {
            status: 500,
            message: "Callback socket could not be configured.",
        });
    }
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(Instant::now);
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        cancellation.check()?;
        // Checked on every pass, not only on idle reads: a client trickling a
        // byte at a time would otherwise keep the login's accept loop busy for
        // as long as it liked.
        if Instant::now() >= deadline {
            return Ok(CallbackRead::Reject {
                status: 408,
                message: "Callback request timed out.",
            });
        }
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                bytes.extend_from_slice(&buffer[..read]);
                if bytes.len() > CALLBACK_REQUEST_LIMIT {
                    return Ok(CallbackRead::Reject {
                        status: 431,
                        message: "Callback request headers are too large.",
                    });
                }
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => {
                return Ok(CallbackRead::Reject {
                    status: 400,
                    message: "Callback request could not be read.",
                });
            }
        }
    }
    let Ok(request) = String::from_utf8(bytes) else {
        return Ok(CallbackRead::Reject {
            status: 400,
            message: "Callback request was not UTF-8.",
        });
    };
    match request
        .lines()
        .next()
        .filter(|line| !line.trim().is_empty())
    {
        Some(line) => Ok(CallbackRead::Request {
            line: line.to_owned(),
            host: request.lines().skip(1).find_map(|header| {
                let (name, value) = header.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("host")
                    .then(|| value.trim().to_owned())
            }),
        }),
        None => Ok(CallbackRead::Reject {
            status: 400,
            message: "Callback request was empty.",
        }),
    }
}

fn write_callback_page(stream: &mut TcpStream, status: u16, message: &str) -> io::Result<()> {
    let escaped = escape_html(message);
    let (heading, accent) = if status < 400 {
        ("You're signed in", "#16a34a")
    } else {
        ("Sign-in did not finish", "#dc2626")
    };
    let body = format!(
        "<!doctype html><html lang=en><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>GoshCoder sign-in</title><style>\
         :root{{color-scheme:light dark;--bg:#f6f7f9;--card:#fff;--fg:#1f2328;--muted:#59636e}}\
         @media (prefers-color-scheme:dark){{:root{{--bg:#0d1117;--card:#161b22;--fg:#e6edf3;--muted:#9198a1}}}}\
         body{{margin:0;min-height:100vh;display:grid;place-items:center;background:var(--bg);\
         color:var(--fg);font:16px/1.5 system-ui,-apple-system,Segoe UI,sans-serif}}\
         main{{max-width:30rem;margin:1rem;padding:2rem 2.25rem;background:var(--card);\
         border-radius:12px;border-top:4px solid {accent};box-shadow:0 1px 3px #0002}}\
         .brand{{font-size:.75rem;letter-spacing:.12em;font-weight:700;color:var(--muted)}}\
         h1{{font-size:1.35rem;margin:.4rem 0 .6rem}}p{{margin:0;color:var(--muted);overflow-wrap:anywhere}}\
         </style><main><div class=brand>GOSHCODER</div><h1>{heading}</h1><p>{escaped}</p></main></html>"
    );
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        status if status >= 500 => "Internal Server Error",
        _ => "Bad Request",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Cache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn escape_html(value: &str) -> String {
    value
        .chars()
        .flat_map(|character| match character {
            '&' => "&amp;".chars().collect::<Vec<_>>(),
            '<' => "&lt;".chars().collect::<Vec<_>>(),
            '>' => "&gt;".chars().collect::<Vec<_>>(),
            '"' => "&quot;".chars().collect::<Vec<_>>(),
            '\'' => "&#39;".chars().collect::<Vec<_>>(),
            character => vec![character],
        })
        .collect()
}

fn query_value(url: &Url, name: &str) -> String {
    url.query_pairs()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// What a browser sign-in shows and waits on.
///
/// This intentionally does not implement `Debug`: the authorization URL
/// carries the address the code is sent back to.
pub struct LoopbackLoginRequest {
    /// Names the provider on the browser page and in errors.
    pub provider_name: &'static str,
    pub authorization_url: Url,
    pub redirect_uri: String,
}

fn spawn_manual_prompt(
    interaction: &Arc<dyn OAuthInteraction>,
    prompt: OAuthPrompt,
) -> Result<mpsc::Receiver<Result<String>>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let prompter = interaction.clone();
    thread::Builder::new()
        .name("oauth-manual-code".to_owned())
        .spawn(move || {
            let result = prompter.prompt(prompt);
            let _ = sender.send(result);
        })
        .map_err(|error| {
            OAuthError::Callback(format!("cannot start manual-code prompt: {error}"))
        })?;
    Ok(receiver)
}

/// Runs a browser authorization flow, racing the loopback callback `server`
/// receives against a cancellable manual-paste prompt, and finishes it with
/// `complete`, which exchanges the code. As in pi's callback server, the
/// browser is answered only after the exchange, so its page reports failures
/// too.
pub fn run_loopback_login<T>(
    interaction: Arc<dyn OAuthInteraction>,
    browser: Arc<dyn BrowserOpener>,
    cancellation: &CancellationToken,
    request: LoopbackLoginRequest,
    server: LoopbackCallbackServer,
    complete: impl FnOnce(String) -> Result<T>,
) -> Result<T> {
    interaction.notify(OAuthEvent::authorization_url(&request.authorization_url));
    let _ = browser.open(&request.authorization_url);

    let manual_cancellation = CancellationToken::new();
    let _cancel_manual = CancelOnDrop(manual_cancellation.clone());
    let prompt = OAuthPrompt {
        message: "Waiting for the browser. Or paste the redirect URL / authorization code:"
            .to_owned(),
        placeholder: request.redirect_uri,
        cancellation: manual_cancellation,
    };
    // `None` once the prompt has answered with nothing usable: it is asked
    // once, and the browser callback keeps the login alive.
    let mut manual_receiver = Some(spawn_manual_prompt(&interaction, prompt)?);

    let code = loop {
        cancellation.check()?;
        match server.try_accept(cancellation)? {
            Some(CallbackOutcome::Authorized(pending)) => {
                // The manual prompt is pointless now; stop it before the
                // exchange prints its progress over it.
                drop(_cancel_manual);
                interaction.notify(OAuthEvent::progress(
                    "Browser sign-in received; exchanging the authorization code...",
                ));
                let outcome = complete(pending.code.clone());
                pending.finish(request.provider_name, &outcome);
                return outcome;
            }
            Some(CallbackOutcome::Denied(reason)) => {
                return Err(OAuthError::Callback(format!(
                    "{} sign-in was not authorized in the browser: {reason}",
                    request.provider_name
                )));
            }
            None => {}
        }
        let manual = match manual_receiver.as_ref().map(mpsc::Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => None,
            Some(Ok(result)) => Some(result?),
            Some(Err(TryRecvError::Disconnected)) => {
                manual_receiver = None;
                None
            }
        };
        let Some(input) = manual else {
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        // An empty line, or a stdin that is not a terminal, must not abandon
        // a browser sign-in that is still on its way back.
        if input.trim().is_empty() {
            manual_receiver = None;
            interaction.notify(OAuthEvent::info(
                "Still waiting for the browser sign-in; press Ctrl-C to cancel.",
            ));
            continue;
        }
        if let Some(reason) = redirect_error(&input) {
            return Err(OAuthError::Callback(format!(
                "{} sign-in was not authorized in the browser: {reason}",
                request.provider_name
            )));
        }
        break parse_authorization_input(&input).ok_or(OAuthError::InvalidAuthorizationInput)?;
    };
    interaction.notify(OAuthEvent::progress(
        "Exchanging the authorization code for a key...",
    ));
    complete(code)
}

/// A request the OAuth transport receives. It deliberately has no `Debug`
/// implementation because its body carries an authorization code.
#[derive(Clone)]
pub struct OAuthRequest {
    method: Method,
    url: Url,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
    timeout: Duration,
}

impl OAuthRequest {
    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// A bounded OAuth HTTP response.
pub struct OAuthResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Injectable transport for the code exchange.
///
/// A runtime that has an async executor may implement this trait with true
/// in-flight cancellation. The included blocking reqwest transport checks
/// cancellation before and after a request and bounds every request by its
/// configured timeout.
pub trait OAuthTransport: Send + Sync {
    fn execute(
        &self,
        request: OAuthRequest,
        cancellation: &CancellationToken,
    ) -> Result<OAuthResponse>;
}

/// Production transport using the existing blocking `reqwest` dependency.
#[derive(Clone)]
pub struct ReqwestOAuthTransport {
    client: Client,
}

impl ReqwestOAuthTransport {
    pub fn new() -> Result<Self> {
        Client::builder()
            .user_agent(OAUTH_USER_AGENT)
            .build()
            .map(|client| Self { client })
            .map_err(|error| {
                OAuthError::Transport(format!("cannot build OAuth HTTP client: {error}"))
            })
    }

    pub fn with_client(client: Client) -> Self {
        Self { client }
    }
}

impl OAuthTransport for ReqwestOAuthTransport {
    fn execute(
        &self,
        request: OAuthRequest,
        cancellation: &CancellationToken,
    ) -> Result<OAuthResponse> {
        cancellation.check()?;
        let mut headers = HeaderMap::new();
        for (name, value) in &request.headers {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                OAuthError::InvalidConfiguration(format!("invalid OAuth request header {name:?}"))
            })?;
            let value = HeaderValue::from_str(value).map_err(|_| {
                OAuthError::InvalidConfiguration(format!(
                    "invalid OAuth request value for header {:?}",
                    name.as_str()
                ))
            })?;
            headers.insert(name, value);
        }
        let mut response = self
            .client
            .request(request.method, request.url)
            .headers(headers)
            .body(request.body)
            .timeout(request.timeout)
            .send()
            .map_err(|error| OAuthError::Transport(error.to_string()))?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        response
            .by_ref()
            .take((MAX_TOKEN_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut body)
            .map_err(|error| {
                OAuthError::Transport(format!("cannot read OAuth response: {error}"))
            })?;
        body.truncate(MAX_TOKEN_RESPONSE_BYTES);
        cancellation.check()?;
        Ok(OAuthResponse { status, body })
    }
}

/// The human-readable part of an error body. Providers disagree on the
/// shape (`error_description`, `{"error":{"message"}}`, `message`, a bare
/// `error` string), so they are tried in the order pi's `errorDetail` uses,
/// and anything else falls back to the raw text.
fn error_detail(body: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<Value>(body).ok()?;
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    text(value.get("error_description"))
        .or_else(|| text(value.get("error").and_then(|error| error.get("message"))))
        .or_else(|| text(value.get("message")))
        .or_else(|| text(value.get("error")))
}

fn truncate_response(body: &[u8], limit: usize) -> String {
    let detail = error_detail(body);
    let body = match &detail {
        Some(detail) => detail.clone(),
        None => String::from_utf8_lossy(body).into_owned(),
    };
    // A multi-line HTML or JSON dump reads as noise on one terminal line.
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text = body.trim().chars();
    let truncated: String = text.by_ref().take(limit).collect();
    if text.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn append_query(url: &Url, fields: &[(&str, &str)]) -> Url {
    let mut url = url.clone();
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        for (name, value) in fields {
            query.append_pair(name, value);
        }
    }
    url
}

/// URLs used by the sign-in.
///
/// Every field is public so integration tests can point a flow at a local
/// fake server without changing global process state.
#[derive(Clone)]
pub struct OAuthEndpoints {
    pub openrouter_authorize_url: Url,
    pub openrouter_key_url: Url,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            openrouter_authorize_url: fixed_url("https://openrouter.ai/auth"),
            openrouter_key_url: fixed_url("https://openrouter.ai/api/v1/auth/keys"),
        }
    }
}

fn fixed_url(value: &str) -> Url {
    Url::parse(value).expect("compiled OAuth endpoint must be a valid URL")
}

/// Reusable blocking sign-in client.
///
/// It has no global mutable endpoint state: tests can create a separate
/// instance with a fake transport and endpoint configuration.
pub struct OAuthClient {
    transport: Arc<dyn OAuthTransport>,
    browser: Arc<dyn BrowserOpener>,
    endpoints: OAuthEndpoints,
}

impl OAuthClient {
    pub fn new(
        transport: Arc<dyn OAuthTransport>,
        browser: Arc<dyn BrowserOpener>,
        endpoints: OAuthEndpoints,
    ) -> Self {
        Self {
            transport,
            browser,
            endpoints,
        }
    }

    /// Builds the production client using only existing dependencies.
    pub fn system() -> Result<Self> {
        Ok(Self::new(
            Arc::new(ReqwestOAuthTransport::new()?),
            Arc::new(SystemBrowser),
            OAuthEndpoints::default(),
        ))
    }

    /// Starts a provider login but leaves persistence under caller control.
    pub fn login(
        &self,
        provider: OAuthProviderId,
        interaction: Arc<dyn OAuthInteraction>,
        environment: &dyn OAuthEnvironment,
        cancellation: &CancellationToken,
    ) -> Result<Credential> {
        cancellation.check()?;
        match provider {
            OAuthProviderId::OpenRouter => {
                self.login_openrouter(interaction, environment, cancellation)
            }
            OAuthProviderId::Radius => Err(OAuthError::UnsupportedFlow {
                provider: provider.as_str().to_owned(),
            }),
        }
    }

    /// Runs login and persists the exact `auth.json` credential shape through
    /// the existing store.
    pub fn login_and_persist(
        &self,
        provider: OAuthProviderId,
        store: &CredentialStore,
        interaction: Arc<dyn OAuthInteraction>,
        environment: &dyn OAuthEnvironment,
        cancellation: &CancellationToken,
    ) -> Result<Credential> {
        let credential = self.login(provider, interaction, environment, cancellation)?;
        store
            .put(provider.as_str(), credential)
            .map_err(OAuthError::Storage)
    }

    fn post_json(
        &self,
        url: &Url,
        payload: Value,
        cancellation: &CancellationToken,
    ) -> Result<OAuthResponse> {
        let body = serde_json::to_vec(&payload).map_err(|_| {
            OAuthError::InvalidConfiguration("could not encode OAuth JSON request".to_owned())
        })?;
        self.transport.execute(
            OAuthRequest {
                method: Method::POST,
                url: url.clone(),
                headers: BTreeMap::from([
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("Accept".to_owned(), "application/json".to_owned()),
                    ("User-Agent".to_owned(), OAUTH_USER_AGENT.to_owned()),
                ]),
                body,
                timeout: DEFAULT_TOKEN_REQUEST_TIMEOUT,
            },
            cancellation,
        )
    }
}

fn callback_host(environment: &dyn OAuthEnvironment) -> String {
    environment
        .value("GOSHCODER_OAUTH_CALLBACK_HOST")
        .or_else(|| environment.value("PI_OAUTH_CALLBACK_HOST"))
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// pi stores OpenRouter's permanent key with `Number.MAX_SAFE_INTEGER` as its
/// expiry; the same value keeps `auth.json` interchangeable.
const OPENROUTER_KEY_EXPIRES_MS: i64 = 9_007_199_254_740_991;

impl OAuthClient {
    fn login_openrouter(
        &self,
        interaction: Arc<dyn OAuthInteraction>,
        environment: &dyn OAuthEnvironment,
        cancellation: &CancellationToken,
    ) -> Result<Credential> {
        let pkce = generate_pkce();
        // OpenRouter sends no `state`; the random path keeps stray requests
        // from completing the sign-in, and the port is whatever is free.
        let path = format!("/oauth/callback/{}", random_state());
        let host = callback_host(environment);
        let server = LoopbackCallbackServer::bind(&host, 0, &path)?;
        let port = server.local_addr()?.port();
        let redirect_host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        let redirect_uri = format!("http://{redirect_host}:{port}{path}");
        let authorization_url = append_query(
            &self.endpoints.openrouter_authorize_url,
            &[
                ("callback_url", redirect_uri.as_str()),
                ("code_challenge", pkce.challenge()),
                ("code_challenge_method", "S256"),
            ],
        );
        run_loopback_login(
            interaction,
            self.browser.clone(),
            cancellation,
            LoopbackLoginRequest {
                provider_name: OAuthProviderId::OpenRouter.display_name(),
                authorization_url,
                redirect_uri,
            },
            server,
            |code| self.exchange_openrouter_code(&code, pkce.verifier(), cancellation),
        )
    }

    fn exchange_openrouter_code(
        &self,
        code: &str,
        verifier: &str,
        cancellation: &CancellationToken,
    ) -> Result<Credential> {
        let provider = OAuthProviderId::OpenRouter.display_name();
        let response = self.post_json(
            &self.endpoints.openrouter_key_url,
            json!({
                "code": code,
                "code_verifier": verifier,
                "code_challenge_method": "S256",
            }),
            cancellation,
        )?;
        if !(200..300).contains(&response.status) {
            return Err(OAuthError::ExchangeFailed {
                provider,
                status: response.status,
                detail: truncate_response(&response.body, 300),
            });
        }
        let key = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|body| body.get("key").and_then(Value::as_str).map(str::to_owned))
            .filter(|key| !key.is_empty())
            .ok_or(OAuthError::InvalidExchangeResponse { provider })?;
        Ok(Credential::oauth(key, "", OPENROUTER_KEY_EXPIRES_MS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::VecDeque,
        net::{Shutdown, TcpStream},
        sync::Mutex,
    };

    fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct FakeTransport {
        requests: Mutex<Vec<OAuthRequest>>,
        responses: Mutex<VecDeque<Result<OAuthResponse>>>,
    }

    impl FakeTransport {
        fn with_responses(responses: impl IntoIterator<Item = OAuthResponse>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into_iter().map(Ok).collect()),
            }
        }

        fn requests(&self) -> Vec<OAuthRequest> {
            lock_unpoisoned(&self.requests).clone()
        }
    }

    impl OAuthTransport for FakeTransport {
        fn execute(
            &self,
            request: OAuthRequest,
            cancellation: &CancellationToken,
        ) -> Result<OAuthResponse> {
            cancellation.check()?;
            lock_unpoisoned(&self.requests).push(request);
            lock_unpoisoned(&self.responses)
                .pop_front()
                .unwrap_or_else(|| {
                    Err(OAuthError::Transport(
                        "test transport received an unexpected request".to_owned(),
                    ))
                })
        }
    }

    fn response(status: u16, body: impl Into<Vec<u8>>) -> OAuthResponse {
        OAuthResponse {
            status,
            body: body.into(),
        }
    }

    #[test]
    fn pkce_challenge_matches_verifier() {
        let pair = generate_pkce();
        let raw = URL_SAFE_NO_PAD
            .decode(pair.verifier())
            .expect("verifier is URL-safe base64");
        assert_eq!(raw.len(), 32);
        assert_eq!(
            pair.challenge(),
            URL_SAFE_NO_PAD.encode(Sha256::digest(pair.verifier().as_bytes()))
        );
        assert_ne!(random_state(), random_state());
    }

    #[test]
    fn parses_manual_authorization_inputs() {
        let cases = [
            (
                "http://127.0.0.1:53692/oauth/callback/path?code=url-code",
                "url-code",
            ),
            ("code=query-code&other=value", "query-code"),
            ("  bare-code ", "bare-code"),
        ];
        for (input, code) in cases {
            assert_eq!(
                parse_authorization_input(input).as_deref(),
                Some(code),
                "{input}"
            );
        }
        assert!(parse_authorization_input("  ").is_none());
        // A redirect URL that carries no code is not taken for one.
        assert!(parse_authorization_input("http://127.0.0.1:53692/oauth/callback/path").is_none());
    }

    /// The only sign-in GoshCoder performs is OpenRouter's. Every provider it
    /// signed in to as the vendor's own program has no flow here, and no
    /// place a login stored for it could be used from.
    #[test]
    fn openrouter_is_the_only_sign_in() {
        assert_eq!(implemented_provider_ids(), vec!["openrouter"]);
        let openrouter = metadata_for(OAuthProviderId::OpenRouter);
        assert_eq!(openrouter.flow_support, OAuthFlowSupport::Implemented);
        assert_eq!(login_flow("openrouter"), Some(OAuthProviderId::OpenRouter));
        // Radius is known as a provider a login may be stored for, by pi.
        let radius = metadata_for(OAuthProviderId::Radius);
        assert_eq!(radius.flow_support, OAuthFlowSupport::MetadataOnly);
        assert_eq!(login_flow("radius"), None);
        assert_eq!(
            provider_metadata()
                .iter()
                .map(|metadata| metadata.id.as_str())
                .collect::<Vec<_>>(),
            ["openrouter", "radius"]
        );
        for removed in [
            "anthropic",
            "meta",
            "meta-muse",
            "grok-cli",
            "openai-codex",
            "github-copilot",
            "xai",
            "kimi-coding",
        ] {
            assert_eq!(OAuthProviderId::parse(removed), None, "{removed}");
            assert_eq!(login_flow(removed), None, "{removed}");
        }
    }

    #[test]
    fn login_credentials_keep_auth_json_shape_and_provider_extras() {
        let mut credential = Credential::oauth("access", "refresh", 123_456);
        credential
            .set_extra("accountId", Value::String("acct-1".to_owned()))
            .expect("set extra");
        let value = serde_json::to_value(&credential).expect("serialize credential");
        assert_eq!(value["type"], "oauth");
        assert_eq!(value["access"], "access");
        assert_eq!(value["refresh"], "refresh");
        assert_eq!(value["expires"], 123_456);
        assert_eq!(value["accountId"], "acct-1");
    }

    /// OpenRouter's stored login is a key that does not expire. Radius's is
    /// a token another tool renews: used until its expiry, never after, and
    /// never renewed from here.
    #[test]
    fn a_stored_login_is_used_as_it_is_or_not_at_all() {
        let now = UNIX_EPOCH + Duration::from_millis(1_000_000);
        let lapsed = Credential::oauth("key", "", 1);
        assert_eq!(
            stored_login_key(OAuthProviderId::OpenRouter, &lapsed, now),
            Some("key")
        );
        assert_eq!(
            stored_login_key(OAuthProviderId::Radius, &lapsed, now),
            None
        );
        let current = Credential::oauth("token", "refresh", 1_000_001);
        assert_eq!(
            stored_login_key(OAuthProviderId::Radius, &current, now),
            Some("token")
        );
        let at_expiry = Credential::oauth("token", "refresh", 1_000_000);
        assert_eq!(
            stored_login_key(OAuthProviderId::Radius, &at_expiry, now),
            None
        );
        // A login without a token is no credential for either.
        let empty = Credential::oauth("", "refresh", i64::MAX);
        for provider in [OAuthProviderId::OpenRouter, OAuthProviderId::Radius] {
            assert_eq!(stored_login_key(provider, &empty, now), None);
        }
    }

    #[test]
    fn loopback_server_rejects_remote_hosts_and_escapes_messages() {
        assert!(LoopbackCallbackServer::bind("0.0.0.0", 0, "/callback").is_err());
        assert!(LoopbackCallbackServer::bind("127.0.0.1", 0, "callback").is_err());
        assert_eq!(
            escape_html("<script>alert('x')</script>"),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"
        );
    }

    struct CallbackInteraction {
        port: u16,
        /// The query the fake browser sends to the callback.
        query: String,
        events: Mutex<Vec<OAuthEvent>>,
        /// The page the fake browser received.
        page: Arc<Mutex<String>>,
    }

    impl CallbackInteraction {
        fn new(port: u16, query: &str) -> Arc<Self> {
            Arc::new(Self {
                port,
                query: query.to_owned(),
                events: Mutex::new(Vec::new()),
                page: Arc::new(Mutex::new(String::new())),
            })
        }
    }

    impl OAuthInteraction for CallbackInteraction {
        fn prompt(&self, prompt: OAuthPrompt) -> Result<String> {
            while !prompt.cancellation.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            Err(OAuthError::Cancelled)
        }

        fn notify(&self, event: OAuthEvent) {
            if event.kind == OAuthEventKind::AuthorizationUrl {
                let port = self.port;
                let query = self.query.clone();
                let page = self.page.clone();
                thread::spawn(move || {
                    let mut stream =
                        TcpStream::connect(("127.0.0.1", port)).expect("connect callback listener");
                    write!(
                        stream,
                        "GET /callback?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n"
                    )
                    .expect("write callback");
                    let mut body = String::new();
                    let _ = stream.read_to_string(&mut body);
                    *lock_unpoisoned(&page) = body;
                });
            }
            lock_unpoisoned(&self.events).push(event);
        }
    }

    /// A listener on a free port, with the request a login would show.
    fn test_loopback() -> (LoopbackCallbackServer, u16, LoopbackLoginRequest) {
        let server =
            LoopbackCallbackServer::bind("127.0.0.1", 0, "/callback").expect("bind listener");
        let port = server.local_addr().expect("address").port();
        let request = LoopbackLoginRequest {
            provider_name: "Example",
            authorization_url: fixed_url("https://example.test/authorize"),
            redirect_uri: "http://localhost/callback".to_owned(),
        };
        (server, port, request)
    }

    /// Waits for the fake browser thread to store the page it was sent.
    fn received_page(interaction: &CallbackInteraction) -> String {
        let started = Instant::now();
        loop {
            let page = lock_unpoisoned(&interaction.page).clone();
            if !page.is_empty() || started.elapsed() > Duration::from_secs(5) {
                return page;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn loopback_login_answers_the_browser_only_after_the_exchange() {
        let (server, port, request) = test_loopback();
        let interaction = CallbackInteraction::new(port, "code=callback-code");
        let exchanged = Arc::new(Mutex::new(false));
        let result = run_loopback_login(
            interaction.clone(),
            Arc::new(NoopBrowser),
            &CancellationToken::new(),
            request,
            server,
            |code| {
                // The browser has no page yet while the exchange runs.
                assert!(lock_unpoisoned(&interaction.page).is_empty());
                *lock_unpoisoned(&exchanged) = true;
                Ok(format!("exchanged {code}"))
            },
        )
        .expect("callback completes login");
        assert_eq!(result, "exchanged callback-code");
        assert!(*lock_unpoisoned(&exchanged));
        let page = received_page(&interaction);
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(page.contains("Signed in to Example"), "{page}");
        assert!(
            lock_unpoisoned(&interaction.events)
                .iter()
                .any(|event| event.kind == OAuthEventKind::AuthorizationUrl)
        );
    }

    /// A paste answers the login when the browser is on another machine, and
    /// an empty line does not abandon a browser that is still on its way.
    #[test]
    fn a_pasted_redirect_completes_the_login_without_the_browser() {
        struct Pasting(Mutex<VecDeque<&'static str>>);
        impl OAuthInteraction for Pasting {
            fn prompt(&self, _: OAuthPrompt) -> Result<String> {
                lock_unpoisoned(&self.0)
                    .pop_front()
                    .map(str::to_owned)
                    .ok_or(OAuthError::Cancelled)
            }

            fn notify(&self, _: OAuthEvent) {}
        }

        let (server, _, request) = test_loopback();
        let pasted = Arc::new(Pasting(Mutex::new(VecDeque::from([
            "http://127.0.0.1:1/callback?code=pasted-code",
        ]))));
        let code = run_loopback_login(
            pasted,
            Arc::new(NoopBrowser),
            &CancellationToken::new(),
            request,
            server,
            Ok,
        )
        .expect("a pasted redirect completes the login");
        assert_eq!(code, "pasted-code");

        // A redirect that carries the provider's refusal ends the login.
        let (server, _, request) = test_loopback();
        let refused = Arc::new(Pasting(Mutex::new(VecDeque::from([
            "http://127.0.0.1:1/callback?error=access_denied&error_description=No+thanks",
        ]))));
        let error = run_loopback_login(
            refused,
            Arc::new(NoopBrowser),
            &CancellationToken::new(),
            request,
            server,
            |_| -> Result<()> { panic!("a refused login has no code to exchange") },
        )
        .expect_err("refused");
        assert!(error.to_string().contains("No thanks"), "{error}");
    }

    /// Leaves the manual-paste prompt open until the login cancels it.
    struct WaitingInteraction;

    impl OAuthInteraction for WaitingInteraction {
        fn prompt(&self, prompt: OAuthPrompt) -> Result<String> {
            while !prompt.cancellation.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            Err(OAuthError::Cancelled)
        }

        fn notify(&self, _: OAuthEvent) {}
    }

    /// A browser that follows OpenRouter's authorize URL straight back to its
    /// `callback_url`, as a user who approves the request would.
    struct ApprovingOpenRouterBrowser {
        opened: Arc<Mutex<Option<Url>>>,
        page: Arc<Mutex<String>>,
    }

    impl BrowserOpener for ApprovingOpenRouterBrowser {
        fn open(&self, url: &Url) -> Result<()> {
            *lock_unpoisoned(&self.opened) = Some(url.clone());
            let callback = Url::parse(&query_value(url, "callback_url")).expect("callback URL");
            let page = self.page.clone();
            thread::spawn(move || {
                let port = callback.port().expect("callback port");
                let mut stream =
                    TcpStream::connect(("127.0.0.1", port)).expect("connect callback listener");
                write!(
                    stream,
                    "GET {}?code=granted HTTP/1.1\r\nHost: localhost\r\n\r\n",
                    callback.path()
                )
                .expect("write callback");
                let mut body = String::new();
                let _ = stream.read_to_string(&mut body);
                *lock_unpoisoned(&page) = body;
            });
            Ok(())
        }
    }

    /// OpenRouter's sign-in for third-party applications: nothing in it
    /// names a client of anyone's. The browser is sent a callback address
    /// and a PKCE challenge, the exchange sends the code and its verifier,
    /// and the request says it is GoshCoder asking.
    #[test]
    fn openrouter_login_mints_a_permanent_key_through_an_ephemeral_callback() {
        let transport = Arc::new(FakeTransport::with_responses([response(
            200,
            br#"{"key":"sk-or-v1-minted"}"#.to_vec(),
        )]));
        let opened = Arc::new(Mutex::new(None));
        let page = Arc::new(Mutex::new(String::new()));
        let client = OAuthClient::new(
            transport.clone(),
            Arc::new(ApprovingOpenRouterBrowser {
                opened: opened.clone(),
                page: page.clone(),
            }),
            OAuthEndpoints::default(),
        );
        let interaction: Arc<dyn OAuthInteraction> = Arc::new(WaitingInteraction);
        let credential = client
            .login(
                OAuthProviderId::OpenRouter,
                interaction,
                &BTreeMap::new(),
                &CancellationToken::new(),
            )
            .expect("OpenRouter login");
        assert_eq!(credential.access(), "sk-or-v1-minted");
        assert_eq!(credential.refresh(), "");
        assert_eq!(credential.expires_at_ms(), OPENROUTER_KEY_EXPIRES_MS);
        assert_eq!(
            stored_login_key(OAuthProviderId::OpenRouter, &credential, SystemTime::now()),
            Some("sk-or-v1-minted")
        );

        let authorize = lock_unpoisoned(&opened).clone().expect("browser opened");
        assert!(
            authorize
                .as_str()
                .starts_with("https://openrouter.ai/auth?")
        );
        let mut sent = authorize
            .query_pairs()
            .map(|(name, _)| name.into_owned())
            .collect::<Vec<_>>();
        sent.sort();
        assert_eq!(
            sent,
            ["callback_url", "code_challenge", "code_challenge_method"]
        );
        assert!(query_value(&authorize, "callback_url").starts_with("http://127.0.0.1:"));

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url().as_str(),
            "https://openrouter.ai/api/v1/auth/keys"
        );
        assert_eq!(
            requests[0]
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Accept", "application/json"),
                ("Content-Type", "application/json"),
                ("User-Agent", OAUTH_USER_AGENT),
            ]
        );
        assert!(OAUTH_USER_AGENT.starts_with("goshcoder/"));
        let body: Value = serde_json::from_slice(requests[0].body()).expect("JSON body");
        let mut fields = body
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        fields.sort_unstable();
        assert_eq!(fields, ["code", "code_challenge_method", "code_verifier"]);
        assert_eq!(body["code"], "granted");
        assert_eq!(body["code_challenge_method"], "S256");
        assert!(
            body["code_verifier"]
                .as_str()
                .is_some_and(|verifier| verifier.len() >= 43)
        );

        let started = Instant::now();
        while lock_unpoisoned(&page).is_empty() && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lock_unpoisoned(&page).contains("Signed in to OpenRouter"));

        // There is no sign-in for a provider that is only known by name.
        let interaction: Arc<dyn OAuthInteraction> = Arc::new(WaitingInteraction);
        assert!(matches!(
            client.login(
                OAuthProviderId::Radius,
                interaction,
                &BTreeMap::new(),
                &CancellationToken::new(),
            ),
            Err(OAuthError::UnsupportedFlow { .. })
        ));
    }

    #[test]
    fn callback_host_header_must_name_this_machine() {
        assert!(is_loopback_authority("localhost:53692"));
        assert!(is_loopback_authority("127.0.0.1:1455"));
        assert!(is_loopback_authority("[::1]:1455"));
        assert!(is_loopback_authority("localhost"));
        assert!(!is_loopback_authority("evil.example:53692"));
        assert!(!is_loopback_authority("127.0.0.1.evil.example"));

        let server = LoopbackCallbackServer::bind("127.0.0.1", 0, "/callback")
            .expect("bind callback listener");
        let port = server.local_addr().expect("address").port();
        let rebound = callback_client(port, |stream| {
            let _ =
                stream.write_all(b"GET /callback?code=x HTTP/1.1\r\nHost: evil.example\r\n\r\n");
        });
        let (accepted, response) = serve_until_done(&server, rebound);
        assert!(accepted.is_none());
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    }

    #[test]
    fn error_bodies_are_reduced_to_their_message() {
        let nested = br#"{
  "error": {
    "message": "Could not validate your code.",
    "type": "invalid_request_error",
    "code": "invalid_code"
  }
}"#;
        assert_eq!(
            truncate_response(nested, 500),
            "Could not validate your code."
        );
        assert_eq!(
            truncate_response(
                br#"{"error":"invalid_grant","error_description":"Bad code"}"#,
                500
            ),
            "Bad code"
        );
        assert_eq!(
            truncate_response(b"<html>\n  <b>oops</b>\n</html>", 500),
            "<html> <b>oops</b> </html>"
        );
        assert_eq!(truncate_response(b"abcdef", 3), "abc...");
    }

    #[test]
    fn loopback_login_shows_a_failed_exchange_in_the_browser() {
        let (server, port, request) = test_loopback();
        let interaction = CallbackInteraction::new(port, "code=callback-code");
        let error = run_loopback_login(
            interaction.clone(),
            Arc::new(NoopBrowser),
            &CancellationToken::new(),
            request,
            server,
            |_| -> Result<()> {
                Err(OAuthError::ExchangeFailed {
                    provider: "Example",
                    status: 400,
                    detail: "Invalid 'code' in request.".to_owned(),
                })
            },
        )
        .expect_err("a rejected code fails the login");
        assert!(error.to_string().contains("Invalid 'code'"), "{error}");
        assert!(
            error.to_string().contains("start the login again"),
            "{error}"
        );
        let page = received_page(&interaction);
        assert!(page.starts_with("HTTP/1.1 502"), "{page}");
        assert!(page.contains("Sign-in did not finish"), "{page}");
        assert!(page.contains("Invalid &#39;code&#39;"), "{page}");
        assert!(!page.contains("Signed in"), "{page}");
    }

    #[test]
    fn loopback_login_ends_when_the_provider_redirects_with_an_error() {
        let (server, port, request) = test_loopback();
        let interaction =
            CallbackInteraction::new(port, "error=access_denied&error_description=User+declined");
        let error = run_loopback_login(
            interaction.clone(),
            Arc::new(NoopBrowser),
            &CancellationToken::new(),
            request,
            server,
            |_| -> Result<()> { panic!("a denied login has no code to exchange") },
        )
        .expect_err("a denied login fails instead of waiting forever");
        assert!(error.to_string().contains("User declined"), "{error}");
        assert!(received_page(&interaction).contains("User declined"));
    }

    /// The path is all a callback has to know, and all that lets one in.
    #[test]
    fn loopback_server_accepts_a_callback_on_its_path_and_no_other() {
        let server = LoopbackCallbackServer::bind("127.0.0.1", 0, "/callback/secret")
            .expect("bind callback listener");
        let port = server.local_addr().expect("address").port();
        let stray = callback_client(port, |stream| {
            let _ = stream.write_all(b"GET /callback?code=abc HTTP/1.1\r\nHost: localhost\r\n\r\n");
        });
        let (accepted, response) = serve_until_done(&server, stray);
        assert!(accepted.is_none());
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");

        let client = callback_client(port, |stream| {
            let _ = stream
                .write_all(b"GET /callback/secret?code=abc HTTP/1.1\r\nHost: localhost\r\n\r\n");
        });
        let (accepted, response) = serve_until_done(&server, client);
        assert_eq!(accepted.as_deref(), Some("abc"));
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    /// Connects to the callback listener, runs `send`, and returns whatever
    /// the server answered.
    fn callback_client(
        port: u16,
        send: impl FnOnce(&mut TcpStream) + Send + 'static,
    ) -> thread::JoinHandle<String> {
        thread::spawn(move || {
            let mut stream =
                TcpStream::connect(("127.0.0.1", port)).expect("connect callback listener");
            send(&mut stream);
            let mut response = Vec::new();
            let _ = stream.read_to_end(&mut response);
            String::from_utf8_lossy(&response).into_owned()
        })
    }

    /// Drives the non-blocking listener until the client has its answer, and
    /// returns the code it delivered, if it delivered one.
    fn serve_until_done(
        server: &LoopbackCallbackServer,
        client: thread::JoinHandle<String>,
    ) -> (Option<String>, String) {
        let cancellation = CancellationToken::new();
        let started = Instant::now();
        let mut accepted = None;
        while !client.is_finished() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "callback client never finished"
            );
            match server
                .try_accept(&cancellation)
                .expect("a misbehaving connection is not a login failure")
            {
                Some(CallbackOutcome::Authorized(pending)) => {
                    accepted = Some(pending.code.clone());
                    pending.finish("Example", &Ok(()));
                }
                Some(CallbackOutcome::Denied(_)) | None => {}
            }
            thread::sleep(Duration::from_millis(5));
        }
        (accepted, client.join().expect("client thread"))
    }

    #[test]
    fn loopback_server_survives_bad_connections_and_answers_each_once() {
        let server = LoopbackCallbackServer::bind("127.0.0.1", 0, "/callback")
            .expect("bind callback listener")
            .with_request_timeout(Duration::from_millis(200));
        let port = server.local_addr().expect("address").port();

        let garbage = callback_client(port, |stream| {
            let _ = stream.write_all(b"\xff\xfe\x00 GARBAGE\r\n\r\n");
        });
        let (accepted, response) = serve_until_done(&server, garbage);
        assert!(accepted.is_none());
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        assert_eq!(response.matches("HTTP/1.1").count(), 1);

        let silent = callback_client(port, |stream| {
            let _ = stream.shutdown(Shutdown::Write);
        });
        let (accepted, response) = serve_until_done(&server, silent);
        assert!(accepted.is_none());
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");

        // Exactly the read that tips over the limit consumes the last byte
        // sent, so the reply is not lost to a reset.
        let oversized = callback_client(port, |stream| {
            let _ = stream.write_all(&vec![b'a'; 17 * 1024]);
        });
        let (accepted, response) = serve_until_done(&server, oversized);
        assert!(accepted.is_none());
        assert!(response.starts_with("HTTP/1.1 431"), "{response}");
        assert_eq!(
            response.matches("HTTP/1.1").count(),
            1,
            "an oversized request gets one response, not a 431 and a 408"
        );

        // A client trickling one byte per read never idles long enough to hit
        // the socket timeout; only the per-connection deadline stops it.
        let slow = thread::spawn(move || {
            let mut stream =
                TcpStream::connect(("127.0.0.1", port)).expect("connect callback listener");
            stream
                .set_read_timeout(Some(Duration::from_millis(30)))
                .expect("client read timeout");
            let mut response = Vec::new();
            let mut buffer = [0_u8; 1024];
            let mut bytes = b"GET /callback?code=x HTTP/1.1".iter().cycle().take(200);
            let mut idle_reads = 0;
            loop {
                // Once the reply starts, stop trickling: on Windows a write
                // after the server's close fails at once and would cut the
                // read short, whereas Linux buffers it.
                if response.is_empty() {
                    match bytes.next() {
                        Some(byte) if stream.write_all(&[*byte]).is_ok() => {}
                        _ => break,
                    }
                }
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => response.extend_from_slice(&buffer[..read]),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        idle_reads += 1;
                        if idle_reads > 100 {
                            break;
                        }
                    }
                    Err(_) => break,
                }
                if response.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            String::from_utf8_lossy(&response).into_owned()
        });
        let started = Instant::now();
        let (accepted, response) = serve_until_done(&server, slow);
        assert!(accepted.is_none());
        assert!(response.starts_with("HTTP/1.1 408"), "{response}");
        assert!(started.elapsed() < Duration::from_secs(3));

        let genuine = callback_client(port, |stream| {
            let _ = stream
                .write_all(b"GET /callback?code=callback-code HTTP/1.1\r\nHost: localhost\r\n\r\n");
        });
        let (accepted, response) = serve_until_done(&server, genuine);
        assert_eq!(
            accepted.as_deref(),
            Some("callback-code"),
            "the listener still serves the real callback afterwards"
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }

    #[test]
    fn a_cancelled_login_stops_before_asking_anything() {
        let cancellation = CancellationToken::new();
        assert!(cancellation.check().is_ok());
        cancellation.clone().cancel();
        assert!(cancellation.is_cancelled());
        assert!(matches!(cancellation.check(), Err(OAuthError::Cancelled)));

        let transport = Arc::new(FakeTransport::with_responses([]));
        let client = OAuthClient::new(
            transport.clone(),
            Arc::new(NoopBrowser),
            OAuthEndpoints::default(),
        );
        let interaction: Arc<dyn OAuthInteraction> = Arc::new(WaitingInteraction);
        assert!(matches!(
            client.login(
                OAuthProviderId::OpenRouter,
                interaction,
                &BTreeMap::new(),
                &cancellation,
            ),
            Err(OAuthError::Cancelled)
        ));
        assert!(transport.requests().is_empty());
    }
}
