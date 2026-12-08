//! Blocking Streamable HTTP MCP support for Tailscale Aperture connectors.
//!
//! The Aperture configuration module deliberately only models connector
//! metadata. This module owns the live `/v1/mcp` JSON-RPC session used to
//! discover and invoke connector tools. It mirrors the Go implementation's
//! deadlines, bounded response handling, SSE compatibility, and best-effort
//! `notifications/initialized` behavior without requiring a runtime
//! integration point. Upstream replaced its own client with pi's built-in MCP
//! support in 0.17.0; GoshCoder keeps this client and adopts that runtime's
//! recovery rules instead: an expired session is re-established, read-only
//! requests survive one transient failure, and newer protocol revisions and
//! stateless servers are accepted.
//!
//! `reqwest::blocking` cannot interrupt a socket read from another thread.
//! Cancellation is therefore checked before dispatch, after headers arrive,
//! between response-body reads, and before decoding. The per-request timeout
//! remains the hard upper bound while a read is blocked in the transport.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error as StdError,
    fmt,
    io::{self, Read},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use reqwest::{
    blocking::{Client, Response},
    header::{ACCEPT, CONTENT_TYPE},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use crate::agent;

/// The Streamable HTTP MCP protocol version requested from Aperture, the one
/// its `/v1/mcp` handshake is known to accept.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
/// Protocol versions accepted in the `initialize` reply. The gateway may
/// negotiate a newer revision than requested; these are the revisions pi's
/// own MCP client accepts (`packages/mcp/src/protocol/types.ts`), and this
/// client's request/reply handling is compatible with each of them.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    MCP_PROTOCOL_VERSION,
];
/// Pause before the single retry of a read-only request after a transient
/// failure; pi's MCP runtime uses the same first delay.
pub const MCP_TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(250);
/// Maximum time allotted to the `initialize` request.
pub const MCP_INITIALIZATION_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time allotted to ordinary MCP requests.
pub const MCP_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum time spent on the best-effort initialized notification.
pub const MCP_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum accepted JSON-RPC response size, matching Aperture's Go client.
pub const MAX_RESPONSE_BYTES: usize = 16 << 20;
/// Maximum encoded JSON-RPC request size accepted from an agent tool call.
pub const MAX_REQUEST_BYTES: usize = 8 << 20;
/// Maximum connector output included directly in an agent tool result, and
/// the largest page `aperture_connector_output` returns.
pub const MAX_CONNECTOR_OUTPUT_BYTES: usize = 50 << 10;
/// Total bytes of oversized connector results kept for paging per session.
pub const MAX_RETAINED_OUTPUT_BYTES: usize = 8 << 20;
/// Number of oversized connector results kept for paging per session.
pub const MAX_RETAINED_OUTPUTS: usize = 8;
/// Maximum accepted connector tool-name size. Together with the
/// `[A-Za-z0-9_-]` charset this is the grammar every provider accepts; a
/// longer or stranger name would be rejected on each later model request.
pub const MAX_TOOL_NAME_BYTES: usize = 64;
/// Maximum encoded input schema forwarded to a model; anything larger is not
/// worth the context it would cost and is rejected like a bad name.
pub const MAX_INPUT_SCHEMA_BYTES: usize = 64 << 10;
/// Maximum accepted resource URI size.
pub const MAX_RESOURCE_URI_BYTES: usize = 8 << 10;
/// Maximum accepted session-id header size.
pub const MAX_SESSION_ID_BYTES: usize = 4 << 10;

const CLIENT_NAME: &str = "goshcoder-aperture";
const CLIENT_VERSION: &str = "1";
const MAX_JSON_DIAGNOSTIC_BYTES: usize = 4 << 10;
const MAX_INVALID_JSON_PREVIEW_BYTES: usize = 200;

/// The state-only gateway tool representation shared with `crate::aperture`.
///
/// Using this type directly means output from [`McpSession::list_tools`] can
/// be passed into `aperture::build_connector_tool_set` without translation.
pub use crate::aperture::GatewayTool;

/// Go-compatible name for a tool returned by MCP `tools/list`.
pub type McpTool = GatewayTool;

/// One content item returned by MCP `tools/call`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct McpContentItem {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

/// The useful subset of an MCP `tools/call` response.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct McpCallResult {
    #[serde(default, deserialize_with = "null_to_default")]
    pub content: Vec<McpContentItem>,
    #[serde(rename = "isError")]
    pub is_error: bool,
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

/// One entry from MCP `resources/list`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(rename = "mimeType", skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
}

/// One entry from MCP `resources/templates/list`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct McpResourceTemplate {
    #[serde(rename = "uriTemplate")]
    pub uri_template: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(rename = "mimeType", skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
}

/// One item returned by MCP `resources/read`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct McpResourceContent {
    pub uri: String,
    #[serde(rename = "mimeType", skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub blob: String,
}

/// Explicit request time bounds for an MCP client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct McpTimeouts {
    pub initialization: Duration,
    pub call: Duration,
    pub initialized_notification: Duration,
    /// Pause before retrying a read-only request after a transient failure.
    pub transient_retry_delay: Duration,
}

impl Default for McpTimeouts {
    fn default() -> Self {
        Self {
            initialization: MCP_INITIALIZATION_TIMEOUT,
            call: MCP_CALL_TIMEOUT,
            initialized_notification: MCP_NOTIFICATION_TIMEOUT,
            transient_retry_delay: MCP_TRANSIENT_RETRY_DELAY,
        }
    }
}

impl McpTimeouts {
    fn validate(self) -> Result<()> {
        for (name, value) in [
            ("initialization", self.initialization),
            ("call", self.call),
            ("initialized notification", self.initialized_notification),
        ] {
            if value.is_zero() {
                return Err(McpError::InvalidInput(format!(
                    "MCP {name} timeout must be greater than zero"
                )));
            }
        }
        Ok(())
    }
}

/// Errors returned by the Aperture MCP transport or adapter.
#[derive(Debug)]
pub enum McpError {
    /// A caller supplied an invalid endpoint, tool name, URI, or arguments.
    InvalidInput(String),
    /// The cooperative cancellation token was observed.
    Cancelled,
    /// Creating the blocking HTTP client failed.
    HttpClient(reqwest::Error),
    /// Sending an HTTP request failed.
    Request(reqwest::Error),
    /// Reading a successful HTTP response failed.
    ResponseRead(io::Error),
    /// A successful response exceeded the fixed response cap.
    ResponseTooLarge { limit: usize },
    /// The gateway replied with a non-success HTTP status.
    HttpStatus { status: u16, reason: String },
    /// A JSON-RPC envelope or decoded MCP result was invalid.
    Protocol(String),
    /// The gateway returned a JSON-RPC error object.
    Rpc { code: i64, message: String },
}

impl fmt::Display for McpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(message) | Self::Protocol(message) => formatter.write_str(message),
            Self::Cancelled => formatter.write_str("MCP request was cancelled"),
            Self::HttpClient(source) => {
                write!(formatter, "failed to create MCP HTTP client: {source}")
            }
            Self::Request(source) => source.fmt(formatter),
            Self::ResponseRead(source) => source.fmt(formatter),
            Self::ResponseTooLarge { limit } => {
                write!(formatter, "MCP response exceeds {limit} bytes")
            }
            Self::HttpStatus { status, reason } => {
                write!(formatter, "MCP request failed: HTTP {status} {reason}")
            }
            Self::Rpc { code, message } => write!(formatter, "MCP error: {message} (code {code})"),
        }
    }
}

impl StdError for McpError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::HttpClient(source) | Self::Request(source) => Some(source),
            Self::ResponseRead(source) => Some(source),
            Self::InvalidInput(_)
            | Self::Cancelled
            | Self::ResponseTooLarge { .. }
            | Self::HttpStatus { .. }
            | Self::Protocol(_)
            | Self::Rpc { .. } => None,
        }
    }
}

/// Result type used by the Aperture MCP transport.
pub type Result<T> = std::result::Result<T, McpError>;

/// Cooperative cancellation abstraction for callers outside the agent loop.
pub trait Cancellation: Send + Sync {
    fn is_cancelled(&self) -> bool;
}

impl Cancellation for agent::CancellationToken {
    fn is_cancelled(&self) -> bool {
        agent::CancellationToken::is_cancelled(self)
    }
}

/// A cancellation implementation for direct, non-cancellable calls.
#[derive(Debug, Default)]
pub struct NeverCancelled;

impl Cancellation for NeverCancelled {
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// A prepared Aperture Streamable HTTP client.
///
/// Constructing this type performs endpoint validation but does not contact
/// the gateway. Call [`McpClient::initialize`] to obtain a live session.
#[derive(Clone)]
pub struct McpClient {
    endpoint: Url,
    client: Client,
    timeouts: McpTimeouts,
}

impl fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("endpoint", &self.endpoint)
            .field("timeouts", &self.timeouts)
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// Builds a client for `base_url`, whose MCP endpoint is `/v1/mcp`.
    pub fn new(base_url: impl AsRef<str>) -> Result<Self> {
        // Following a redirect would replay the Mcp-Session-Id header to
        // whatever host the gateway named, so a redirect is treated as an
        // error status instead.
        let client = Client::builder()
            .timeout(MCP_CALL_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(McpError::HttpClient)?;
        Self::with_client(base_url, client)
    }

    /// Builds a client around an injected HTTP transport, useful for embedding
    /// applications and controlled tests.
    pub fn with_client(base_url: impl AsRef<str>, client: Client) -> Result<Self> {
        Ok(Self {
            endpoint: mcp_endpoint(base_url.as_ref())?,
            client,
            timeouts: McpTimeouts::default(),
        })
    }

    /// Replaces the request time bounds.
    pub fn with_timeouts(mut self, timeouts: McpTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// The normalized `/v1/mcp` endpoint.
    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// Initializes a session without caller-provided cancellation.
    pub fn initialize(&self) -> Result<McpSession> {
        self.initialize_with(&NeverCancelled)
    }

    /// Initializes a session and sends the best-effort initialized notification.
    pub fn initialize_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
    ) -> Result<McpSession> {
        let state = self.open_session(cancellation)?;
        Ok(McpSession {
            client: self.clone(),
            state: Arc::new(RwLock::new(state)),
            // The initialize request used id 1. The Go client stores 1 and
            // uses atomic Add for later calls, so the first normal call is 2.
            next_id: Arc::new(AtomicU64::new(1)),
        })
    }

    /// Runs the `initialize` handshake and returns the negotiated state.
    ///
    /// A server that issues no `Mcp-Session-Id` runs stateless and is used
    /// without one, and any protocol revision in
    /// [`SUPPORTED_PROTOCOL_VERSIONS`] is accepted, as pi's own MCP client
    /// does; a gateway upgrade then does not take every connector down.
    fn open_session<C: Cancellation + ?Sized>(&self, cancellation: &C) -> Result<SessionState> {
        self.timeouts.validate()?;
        ensure_not_cancelled(cancellation)?;

        let reply = self.post_json_rpc(
            cancellation,
            JsonRpcRequest::request(
                1,
                "initialize",
                Some(json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": CLIENT_NAME,
                        "version": CLIENT_VERSION,
                    },
                })),
            ),
            None,
            self.timeouts.initialization,
        )?;

        if let Some(session_id) = &reply.session_id {
            validate_session_id(session_id)?;
        }
        let protocol_version = reply
            .result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
            .ok_or_else(|| {
                McpError::Protocol(format!(
                    "MCP initialize returned unexpected result: {}",
                    json_diagnostic(&reply.result)
                ))
            })?;
        let state = SessionState {
            id: reply.session_id,
            protocol_version: protocol_version.to_owned(),
        };

        // The notification is intentionally fire-and-forget: a gateway that
        // accepts initialization remains usable if it declines or times out
        // while receiving this optional notification.
        self.send_initialized_notification(cancellation, &state);
        Ok(state)
    }

    fn post_json_rpc<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        body: JsonRpcRequest,
        session: Option<&SessionState>,
        timeout: Duration,
    ) -> Result<JsonRpcReply> {
        ensure_not_cancelled(cancellation)?;
        if timeout.is_zero() {
            return Err(McpError::InvalidInput(
                "MCP request timeout must be greater than zero".to_owned(),
            ));
        }

        let encoded = serde_json::to_vec(&body).map_err(|error| {
            McpError::Protocol(format!("failed to serialize MCP request: {error}"))
        })?;
        if encoded.len() > MAX_REQUEST_BYTES {
            return Err(McpError::InvalidInput(format!(
                "MCP request exceeds {MAX_REQUEST_BYTES} bytes"
            )));
        }

        let mut request = self
            .client
            .post(self.endpoint.clone())
            .timeout(timeout)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(encoded);
        if let Some(session) = session {
            request = session.apply_headers(request);
        }

        let mut response = match request.send() {
            Ok(response) => response,
            Err(_error) if cancellation.is_cancelled() => return Err(McpError::Cancelled),
            Err(error) => return Err(McpError::Request(error)),
        };
        ensure_not_cancelled(cancellation)?;

        if !response.status().is_success() {
            let status = response.status();
            return Err(McpError::HttpStatus {
                status: status.as_u16(),
                reason: status.canonical_reason().unwrap_or_default().to_owned(),
            });
        }

        let response_session_id = response
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        let payload = read_response_body(&mut response, cancellation)?;
        ensure_not_cancelled(cancellation)?;

        Ok(JsonRpcReply {
            result: decode_json_rpc_response(&payload, body.id)?,
            session_id: response_session_id,
        })
    }

    fn send_initialized_notification<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        session: &SessionState,
    ) {
        if cancellation.is_cancelled() {
            return;
        }
        let body = JsonRpcRequest::notification("notifications/initialized");
        let encoded = match serde_json::to_vec(&body) {
            Ok(encoded) if encoded.len() <= MAX_REQUEST_BYTES => encoded,
            _ => return,
        };
        let request = self
            .client
            .post(self.endpoint.clone())
            .timeout(self.timeouts.initialized_notification)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(encoded);
        let Ok(mut response) = session.apply_headers(request).send() else {
            return;
        };

        // Match the Go client's bounded drain and intentionally ignore every
        // HTTP/read error from this best-effort notification.
        let mut limited = (&mut response).take(1 << 20);
        let mut buffer = [0_u8; 8 << 10];
        while limited.read(&mut buffer).is_ok_and(|read| read > 0) {}
    }
}

/// What the `initialize` handshake negotiated. It is replaced as a whole
/// when an expired session is re-established.
#[derive(Clone, Debug, Eq, PartialEq)]
struct SessionState {
    /// `None` for a stateless server, which issues no session id.
    id: Option<String>,
    protocol_version: String,
}

impl SessionState {
    /// Every request after `initialize` names the session and, as the
    /// Streamable HTTP transport requires from revision 2025-06-18 on, the
    /// negotiated protocol version.
    fn apply_headers(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        let request = request.header("MCP-Protocol-Version", &self.protocol_version);
        match &self.id {
            Some(id) => request.header("Mcp-Session-Id", id),
            None => request,
        }
    }
}

/// An initialized, cloneable Aperture MCP session.
///
/// Clones share the session state and the monotonically increasing JSON-RPC
/// request-id counter, so a session re-established by one clone after the
/// gateway restarted is the session every other clone uses next. They may
/// issue independent blocking HTTP requests concurrently.
#[derive(Clone)]
pub struct McpSession {
    client: McpClient,
    state: Arc<RwLock<SessionState>>,
    next_id: Arc<AtomicU64>,
}

impl fmt::Debug for McpSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpSession")
            .field("endpoint", self.client.endpoint())
            .field("session_id_present", &self.current_state().id.is_some())
            .finish_non_exhaustive()
    }
}

impl McpSession {
    /// Builds a client and initializes an MCP session in one operation.
    pub fn new(base_url: impl AsRef<str>) -> Result<Self> {
        McpClient::new(base_url)?.initialize()
    }

    /// An uninitialized session for tests of code that never reaches the
    /// gateway; every request through it fails at the socket.
    #[cfg(test)]
    pub(crate) fn from_parts_for_tests(base_url: &str) -> Self {
        Self {
            client: McpClient::new(base_url).expect("valid test endpoint"),
            state: Arc::new(RwLock::new(SessionState {
                id: Some("test-session".to_owned()),
                protocol_version: MCP_PROTOCOL_VERSION.to_owned(),
            })),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Alias for [`McpSession::new`] that emphasizes the network operation.
    pub fn connect(base_url: impl AsRef<str>) -> Result<Self> {
        Self::new(base_url)
    }

    /// Initializes a session using an injected blocking HTTP client.
    pub fn with_client(base_url: impl AsRef<str>, client: Client) -> Result<Self> {
        McpClient::with_client(base_url, client)?.initialize()
    }

    /// Initializes a session using an injected client and cancellation token.
    pub fn connect_with<C: Cancellation + ?Sized>(
        base_url: impl AsRef<str>,
        cancellation: &C,
    ) -> Result<Self> {
        McpClient::new(base_url)?.initialize_with(cancellation)
    }

    /// Returns the normalized gateway MCP endpoint.
    pub fn endpoint(&self) -> &Url {
        self.client.endpoint()
    }

    /// Returns the opaque session ID the gateway issued, or `None` for a
    /// stateless server.
    pub fn session_id(&self) -> Option<String> {
        self.current_state().id
    }

    /// Returns the negotiated protocol revision.
    pub fn protocol_version(&self) -> String {
        self.current_state().protocol_version
    }

    /// Lists connector tools without caller-provided cancellation.
    pub fn list_tools(&self) -> Result<Vec<GatewayTool>> {
        self.list_tools_with(&NeverCancelled)
    }

    /// Lists connector tools, checking cancellation while the response is read.
    ///
    /// Tools whose names fall outside the provider grammar are omitted rather
    /// than failing the listing: neither a model request nor
    /// [`McpSession::call_tool`] could ever use them, and one odd upstream
    /// tool must not take every other connector down with it.
    pub fn list_tools_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
    ) -> Result<Vec<GatewayTool>> {
        let result = self.call_with(cancellation, "tools/list", None, true)?;
        let decoded: ToolsListResponse = serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("decode MCP tools/list: {error}")))?;
        Ok(decoded
            .tools
            .unwrap_or_default()
            .into_iter()
            .filter(|tool| validate_gateway_tool(tool).is_ok())
            .collect())
    }

    /// Calls a connector tool with a JSON object of arguments.
    pub fn call_tool(&self, name: &str, arguments: Map<String, Value>) -> Result<McpCallResult> {
        self.call_tool_with(&NeverCancelled, name, arguments)
    }

    /// Calls a connector tool, checking cancellation while the response is read.
    pub fn call_tool_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<McpCallResult> {
        validate_tool_name(name)?;
        let result = self.call_with(
            cancellation,
            "tools/call",
            Some(json!({"name": name, "arguments": arguments})),
            false,
        )?;
        if result.is_null() {
            return Err(McpError::Protocol(format!(
                "MCP tools/call returned empty result for {name}"
            )));
        }
        serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("decode MCP tools/call: {error}")))
    }

    /// Calls a connector tool from the current agent runtime's argument map.
    pub fn call_tool_from_agent_arguments(
        &self,
        name: &str,
        arguments: BTreeMap<String, Value>,
    ) -> Result<McpCallResult> {
        self.call_tool(name, arguments.into_iter().collect::<Map<String, Value>>())
    }

    /// Strictly validates an arbitrary JSON arguments value before calling a
    /// connector tool. Only JSON objects are valid MCP `arguments` values.
    pub fn call_tool_value(&self, name: &str, arguments: &Value) -> Result<McpCallResult> {
        self.call_tool_value_with(&NeverCancelled, name, arguments)
    }

    /// Cancellation-aware form of [`McpSession::call_tool_value`].
    pub fn call_tool_value_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        name: &str,
        arguments: &Value,
    ) -> Result<McpCallResult> {
        let arguments = arguments.as_object().ok_or_else(|| {
            McpError::InvalidInput("MCP tool arguments must be a JSON object".to_owned())
        })?;
        self.call_tool_with(cancellation, name, arguments.clone())
    }

    /// Lists gateway resources without caller-provided cancellation.
    pub fn list_resources(&self) -> Result<Vec<McpResource>> {
        self.list_resources_with(&NeverCancelled)
    }

    /// Lists gateway resources with cooperative cancellation.
    pub fn list_resources_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
    ) -> Result<Vec<McpResource>> {
        let result = self.call_with(cancellation, "resources/list", None, true)?;
        let decoded: ResourcesListResponse = serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("decode MCP resources/list: {error}")))?;
        Ok(decoded.resources.unwrap_or_default())
    }

    /// Lists gateway resource templates without caller-provided cancellation.
    pub fn list_resource_templates(&self) -> Result<Vec<McpResourceTemplate>> {
        self.list_resource_templates_with(&NeverCancelled)
    }

    /// Lists gateway resource templates with cooperative cancellation.
    pub fn list_resource_templates_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
    ) -> Result<Vec<McpResourceTemplate>> {
        let result = self.call_with(cancellation, "resources/templates/list", None, true)?;
        let decoded: ResourceTemplatesListResponse =
            serde_json::from_value(result).map_err(|error| {
                McpError::Protocol(format!("decode MCP resources/templates/list: {error}"))
            })?;
        Ok(decoded.resource_templates.unwrap_or_default())
    }

    /// Reads one gateway resource without caller-provided cancellation.
    pub fn read_resource(&self, uri: &str) -> Result<Vec<McpResourceContent>> {
        self.read_resource_with(&NeverCancelled, uri)
    }

    /// Reads one gateway resource with cooperative cancellation.
    pub fn read_resource_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        uri: &str,
    ) -> Result<Vec<McpResourceContent>> {
        validate_resource_uri(uri)?;
        let result = self.call_with(
            cancellation,
            "resources/read",
            Some(json!({"uri": uri})),
            true,
        )?;
        if result.is_null() {
            return Err(McpError::Protocol(format!(
                "MCP resources/read returned empty result for {uri}"
            )));
        }
        let decoded: ResourcesReadResponse = serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("decode MCP resources/read: {error}")))?;
        Ok(decoded.contents.unwrap_or_default())
    }

    /// Sends one request, recovering the way pi's MCP runtime does
    /// (`packages/coding-agent/src/extensions/mcp/runtime.ts` `withClient`):
    ///
    /// - A 404 for a request that named a session means the gateway no longer
    ///   knows it (a restart or deploy), so it did not run the request. The
    ///   session is re-established once and the request, tool calls
    ///   included, is sent again.
    /// - A `read_only` request is retried once after a transient failure.
    ///   A tool call is not, because it may already have run.
    fn call_with<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        method: &'static str,
        params: Option<Value>,
        read_only: bool,
    ) -> Result<Value> {
        let mut reinitialized = false;
        let mut retried = false;
        loop {
            ensure_not_cancelled(cancellation)?;
            let state = self.current_state();
            let id = self.next_request_id()?;
            match self.client.post_json_rpc(
                cancellation,
                JsonRpcRequest::request(id, method, params.clone()),
                Some(&state),
                self.client.timeouts.call,
            ) {
                Err(McpError::HttpStatus { status: 404, .. })
                    if state.id.is_some() && !reinitialized =>
                {
                    reinitialized = true;
                    self.reinitialize(cancellation, &state)?;
                }
                Err(error) if read_only && !retried && is_transient_error(&error) => {
                    retried = true;
                    sleep_unless_cancelled(
                        self.client.timeouts.transient_retry_delay,
                        cancellation,
                    )?;
                }
                outcome => return outcome.map(|reply| reply.result),
            }
        }
    }

    fn current_state(&self) -> SessionState {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replaces an expired session. When another clone already replaced the
    /// one `stale` names, its fresh session is reused instead of opening a
    /// second one.
    fn reinitialize<C: Cancellation + ?Sized>(
        &self,
        cancellation: &C,
        stale: &SessionState,
    ) -> Result<()> {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        if *state != *stale {
            return Ok(());
        }
        *state = self.client.open_session(cancellation)?;
        Ok(())
    }

    fn next_request_id(&self) -> Result<u64> {
        self.next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map(|previous| previous + 1)
            .map_err(|_| McpError::Protocol("MCP JSON-RPC request id overflowed".to_owned()))
    }
}

/// Overloaded, restarting, or unreachable servers are worth one more attempt
/// (pi's `isTransientError`): 408, 429 and 5xx except 501, or no connection.
fn is_transient_error(error: &McpError) -> bool {
    match error {
        McpError::HttpStatus { status, .. } => {
            matches!(*status, 408 | 429) || (*status >= 500 && *status != 501)
        }
        McpError::Request(error) => error.is_connect(),
        _ => false,
    }
}

fn sleep_unless_cancelled<C: Cancellation + ?Sized>(
    duration: Duration,
    cancellation: &C,
) -> Result<()> {
    let deadline = Instant::now() + duration;
    loop {
        ensure_not_cancelled(cancellation)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// Validates and turns one gateway tool into an executable current
/// [`agent::Tool`]. Unknown or malformed input schemas become an empty object
/// schema, matching the original connector adapter's safe fallback. An
/// oversized result is kept in `outputs` for paging.
pub fn gateway_tool_to_agent_tool(
    session: McpSession,
    tool: GatewayTool,
    outputs: ConnectorOutputs,
) -> Result<agent::Tool> {
    validate_gateway_tool(&tool)?;
    let schema_bytes = serde_json::to_vec(&tool.input_schema)
        .map(|encoded| encoded.len())
        .unwrap_or(usize::MAX);
    if schema_bytes > MAX_INPUT_SCHEMA_BYTES {
        return Err(McpError::InvalidInput(format!(
            "MCP tool {} input schema exceeds {MAX_INPUT_SCHEMA_BYTES} bytes",
            tool.name
        )));
    }
    let tool_name = tool.name;
    let description = {
        let description = tool.description.trim();
        if description.is_empty() {
            format!("Aperture connector tool: {tool_name}")
        } else {
            description.to_owned()
        }
    };
    let parameters = coerce_input_schema(&tool.input_schema);
    let session_for_execute = session;
    let execute_name = tool_name.clone();

    Ok(agent::Tool::new(
        tool_name.clone(),
        tool_name,
        description,
        parameters,
        move |cancellation, _tool_call_id, arguments, on_update| {
            if cancellation.is_cancelled() {
                return Err(McpError::Cancelled.to_string());
            }
            on_update(agent::ToolResult::text(format!(
                "Calling {execute_name}..."
            )));
            let arguments = arguments.into_iter().collect::<Map<String, Value>>();
            let result = session_for_execute
                .call_tool_with(&cancellation, &execute_name, arguments)
                .map_err(|error| error.to_string())?;
            call_result_to_agent_result(&execute_name, result, &outputs)
                .map_err(|error| error.to_string())
        },
    ))
}

/// Converts a gateway tool list to first-class agent tools sharing one
/// output store.
///
/// Duplicate names are discarded after their first occurrence, preserving
/// gateway order like the Go connector registration path.
pub fn gateway_tools_to_agent_tools<I>(
    session: McpSession,
    tools: I,
    outputs: &ConnectorOutputs,
) -> Result<Vec<agent::Tool>>
where
    I: IntoIterator<Item = GatewayTool>,
{
    let mut names = BTreeSet::new();
    let mut agent_tools = Vec::new();
    for tool in tools {
        validate_gateway_tool(&tool)?;
        if names.insert(tool.name.clone()) {
            agent_tools.push(gateway_tool_to_agent_tool(
                session.clone(),
                tool,
                outputs.clone(),
            )?);
        }
    }
    Ok(agent_tools)
}

/// Converts a tool call result to the current agent result shape.
///
/// The text is capped at [`MAX_CONNECTOR_OUTPUT_BYTES`]. A longer result is
/// kept in `outputs` and the model is told how to page through it with
/// [`OUTPUT_TOOL_NAME`]. The original writes the full text to a temp file
/// instead, which the workspace-confined `read` tool cannot open.
pub fn call_result_to_agent_result(
    tool_name: &str,
    result: McpCallResult,
    outputs: &ConnectorOutputs,
) -> Result<agent::ToolResult> {
    validate_tool_name(tool_name)?;
    let full_text = result
        .content
        .iter()
        .filter_map(|item| (!item.text.is_empty()).then_some(item.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut output = outputs.first_page(&full_text);
    if output.is_empty() {
        output = "(no text output)".to_owned();
    }
    if result.is_error {
        return Err(McpError::Protocol(output));
    }
    Ok(agent::ToolResult {
        content: vec![crate::llm::ContentBlock::text(output)],
        details: Some(json!({"toolName": tool_name})),
        ..agent::ToolResult::default()
    })
}

/// The tool that pages through an oversized connector result.
pub const OUTPUT_TOOL_NAME: &str = "aperture_connector_output";

/// Oversized connector results kept in memory for one session so the model
/// can page through them with [`OUTPUT_TOOL_NAME`].
///
/// Bounded to [`MAX_RETAINED_OUTPUTS`] results and
/// [`MAX_RETAINED_OUTPUT_BYTES`] in total; the oldest result goes first, and
/// a single result larger than the whole budget keeps only its head.
#[derive(Clone, Default)]
pub struct ConnectorOutputs {
    inner: Arc<Mutex<RetainedOutputs>>,
}

#[derive(Default)]
struct RetainedOutputs {
    next_id: u64,
    entries: VecDeque<RetainedOutput>,
    bytes: usize,
}

struct RetainedOutput {
    id: String,
    text: String,
    original_len: usize,
}

/// One page of a retained connector result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputPage {
    pub text: String,
    /// Byte offset of the page within the retained text.
    pub start: usize,
    /// Byte offset just past the page; the next page starts here.
    pub end: usize,
    /// Retained bytes, which is less than `original_len` only when the
    /// result alone exceeded the retention budget.
    pub retained_len: usize,
    pub original_len: usize,
}

impl fmt::Debug for ConnectorOutputs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.lock();
        formatter
            .debug_struct("ConnectorOutputs")
            .field("retained", &inner.entries.len())
            .field("bytes", &inner.bytes)
            .finish()
    }
}

impl ConnectorOutputs {
    fn lock(&self) -> std::sync::MutexGuard<'_, RetainedOutputs> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns `full_text` when it fits in one result; otherwise keeps it and
    /// returns its first page plus the paging instructions.
    pub fn first_page(&self, full_text: &str) -> String {
        if full_text.len() <= MAX_CONNECTOR_OUTPUT_BYTES {
            return full_text.to_owned();
        }
        let id = self.retain(full_text);
        let page = self
            .page(&id, 0, MAX_CONNECTOR_OUTPUT_BYTES)
            .expect("a just-retained output is present");
        format!("{}{}", page.text, page_footer(&id, &page))
    }

    /// Keeps a result and returns its id, evicting the oldest results past
    /// the count or byte budget.
    pub fn retain(&self, full_text: &str) -> String {
        let kept = clip_utf8(full_text, MAX_RETAINED_OUTPUT_BYTES).to_owned();
        let mut inner = self.lock();
        inner.next_id += 1;
        let id = format!("out-{}", inner.next_id);
        while !inner.entries.is_empty()
            && (inner.entries.len() >= MAX_RETAINED_OUTPUTS
                || inner.bytes + kept.len() > MAX_RETAINED_OUTPUT_BYTES)
        {
            if let Some(evicted) = inner.entries.pop_front() {
                inner.bytes -= evicted.text.len();
            }
        }
        inner.bytes += kept.len();
        inner.entries.push_back(RetainedOutput {
            id: id.clone(),
            text: kept,
            original_len: full_text.len(),
        });
        id
    }

    /// Returns up to `limit` bytes of a retained result from byte `offset`,
    /// both moved back to a UTF-8 boundary, or `None` once the result has
    /// been evicted. A limit too small for one character still returns it.
    pub fn page(&self, id: &str, offset: usize, limit: usize) -> Option<OutputPage> {
        let inner = self.lock();
        let entry = inner.entries.iter().find(|entry| entry.id == id)?;
        let text = entry.text.as_str();
        let start = floor_char_boundary(text, offset.min(text.len()));
        let limit = limit.clamp(1, MAX_CONNECTOR_OUTPUT_BYTES);
        let mut end = floor_char_boundary(text, start.saturating_add(limit).min(text.len()));
        if end == start && start < text.len() {
            end = start + text[start..].chars().next().map_or(0, char::len_utf8);
        }
        Some(OutputPage {
            text: text[start..end].to_owned(),
            start,
            end,
            retained_len: text.len(),
            original_len: entry.original_len,
        })
    }
}

/// The note appended to a page saying where it sits and how to continue.
pub fn page_footer(id: &str, page: &OutputPage) -> String {
    let mut note = format!(
        "\n\n[Showing bytes {}-{} of {}",
        page.start, page.end, page.original_len
    );
    if page.retained_len < page.original_len {
        note.push_str(&format!(
            "; only the first {} bytes are kept",
            page.retained_len
        ));
    }
    if page.end < page.retained_len {
        note.push_str(&format!(
            ". Read more with {OUTPUT_TOOL_NAME} {{\"id\": \"{id}\", \"offset\": {}}}",
            page.end
        ));
    } else {
        note.push_str(". End of output");
    }
    note.push(']');
    note
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Retains only recognizable JSON object schemas for model-facing tools.
pub fn coerce_input_schema(schema: &Value) -> Value {
    if schema
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "object")
        && schema.is_object()
    {
        return schema.clone();
    }
    json!({"type": "object", "properties": {}})
}

/// Validates the base URL and derives its `/v1/mcp` endpoint.
pub fn mcp_endpoint(base_url: &str) -> Result<Url> {
    let base_url = base_url.trim();
    if base_url.is_empty() {
        return Err(McpError::InvalidInput(
            "Aperture MCP base URL cannot be empty".to_owned(),
        ));
    }
    if base_url.len() > MAX_RESOURCE_URI_BYTES {
        return Err(McpError::InvalidInput(format!(
            "Aperture MCP base URL exceeds {MAX_RESOURCE_URI_BYTES} bytes"
        )));
    }

    let base = Url::parse(base_url).map_err(|error| {
        McpError::InvalidInput(format!("invalid Aperture MCP base URL: {error}"))
    })?;
    if !matches!(base.scheme(), "http" | "https") {
        return Err(McpError::InvalidInput(
            "Aperture MCP base URL must use http or https".to_owned(),
        ));
    }
    if base.host_str().is_none() {
        return Err(McpError::InvalidInput(
            "Aperture MCP base URL must include a host".to_owned(),
        ));
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(McpError::InvalidInput(
            "Aperture MCP base URL must not include credentials".to_owned(),
        ));
    }
    if base.query().is_some() || base.fragment().is_some() {
        return Err(McpError::InvalidInput(
            "Aperture MCP base URL must not include a query or fragment".to_owned(),
        ));
    }

    // Append textually instead of Url::join so a gateway installed below a
    // path prefix behaves like the Go strings.TrimRight(...)+"/v1/mcp" code.
    let endpoint = format!("{}/v1/mcp", base.as_str().trim_end_matches('/'));
    Url::parse(&endpoint)
        .map_err(|error| McpError::InvalidInput(format!("invalid Aperture MCP endpoint: {error}")))
}

fn ensure_not_cancelled<C: Cancellation + ?Sized>(cancellation: &C) -> Result<()> {
    if cancellation.is_cancelled() {
        Err(McpError::Cancelled)
    } else {
        Ok(())
    }
}

fn validate_gateway_tool(tool: &GatewayTool) -> Result<()> {
    validate_tool_name(&tool.name)
}

fn validate_tool_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(McpError::InvalidInput(
            "MCP tool name cannot be empty".to_owned(),
        ));
    }
    if name != name.trim() {
        return Err(McpError::InvalidInput(
            "MCP tool name must not have leading or trailing whitespace".to_owned(),
        ));
    }
    if name.len() > MAX_TOOL_NAME_BYTES {
        return Err(McpError::InvalidInput(format!(
            "MCP tool name exceeds {MAX_TOOL_NAME_BYTES} bytes"
        )));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(McpError::InvalidInput(
            "MCP tool name must contain only ASCII letters, digits, '_' and '-'".to_owned(),
        ));
    }
    Ok(())
}

fn validate_resource_uri(uri: &str) -> Result<()> {
    if uri.trim().is_empty() {
        return Err(McpError::InvalidInput(
            "MCP resource URI cannot be empty".to_owned(),
        ));
    }
    if uri.len() > MAX_RESOURCE_URI_BYTES {
        return Err(McpError::InvalidInput(format!(
            "MCP resource URI exceeds {MAX_RESOURCE_URI_BYTES} bytes"
        )));
    }
    if uri.chars().any(char::is_control) {
        return Err(McpError::InvalidInput(
            "MCP resource URI must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_session_id(session_id: &str) -> Result<()> {
    if session_id.trim().is_empty() {
        return Err(McpError::Protocol(
            "MCP initialize response missing Mcp-Session-Id header".to_owned(),
        ));
    }
    if session_id.len() > MAX_SESSION_ID_BYTES {
        return Err(McpError::Protocol(format!(
            "MCP initialize response Mcp-Session-Id exceeds {MAX_SESSION_ID_BYTES} bytes"
        )));
    }
    if session_id.chars().any(char::is_control) {
        return Err(McpError::Protocol(
            "MCP initialize response has an invalid Mcp-Session-Id header".to_owned(),
        ));
    }
    Ok(())
}

fn read_response_body<C: Cancellation + ?Sized>(
    response: &mut Response,
    cancellation: &C,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(McpError::ResponseTooLarge {
            limit: MAX_RESPONSE_BYTES,
        });
    }
    read_limited(response, MAX_RESPONSE_BYTES, cancellation)
}

fn read_limited<R: Read, C: Cancellation + ?Sized>(
    reader: &mut R,
    limit: usize,
    cancellation: &C,
) -> Result<Vec<u8>> {
    let maximum = limit.checked_add(1).ok_or_else(|| {
        McpError::InvalidInput("MCP response limit cannot be represented".to_owned())
    })?;
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8 << 10];

    while bytes.len() < maximum {
        ensure_not_cancelled(cancellation)?;
        let remaining = maximum - bytes.len();
        let chunk_len = remaining.min(buffer.len());
        let read = match reader.read(&mut buffer[..chunk_len]) {
            Ok(read) => read,
            Err(_error) if cancellation.is_cancelled() => return Err(McpError::Cancelled),
            Err(error) => return Err(McpError::ResponseRead(error)),
        };
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    ensure_not_cancelled(cancellation)?;

    if bytes.len() > limit {
        return Err(McpError::ResponseTooLarge { limit });
    }
    Ok(bytes)
}

fn json_diagnostic(value: &Value) -> String {
    let encoded = value.to_string();
    clip_utf8(&encoded, MAX_JSON_DIAGNOSTIC_BYTES).to_owned()
}

fn invalid_json_error(payload: &[u8]) -> McpError {
    let preview = String::from_utf8_lossy(payload);
    let preview = preview.trim();
    McpError::Protocol(format!(
        "MCP response is not valid JSON: {}",
        clip_utf8(preview, MAX_INVALID_JSON_PREVIEW_BYTES)
    ))
}

fn clip_utf8(value: &str, limit: usize) -> &str {
    if value.len() <= limit {
        return value;
    }
    let mut end = limit;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn decode_json_rpc_response(payload: &[u8], expected_id: Option<u64>) -> Result<Value> {
    if let Ok(decoded) = serde_json::from_slice::<Value>(payload) {
        return decode_json_rpc_message(&decoded, payload, expected_id);
    }

    let events = extract_sse_data(payload);
    if events.is_empty() {
        return Err(invalid_json_error(payload));
    }
    // A Streamable HTTP server may put its own notifications or requests on
    // the response stream ahead of the reply, so the reply is whichever event
    // carries this request's id rather than the first one.
    for event in &events {
        let decoded =
            serde_json::from_slice::<Value>(event).map_err(|_| invalid_json_error(event))?;
        let is_reply = match expected_id {
            Some(expected_id) => decoded.get("id").and_then(Value::as_u64) == Some(expected_id),
            None => true,
        };
        if is_reply {
            return decode_json_rpc_message(&decoded, event, expected_id);
        }
    }
    Err(McpError::Protocol(match expected_id {
        Some(expected_id) => format!("MCP response id did not match request id {expected_id}"),
        None => "MCP response had no JSON-RPC message".to_owned(),
    }))
}

fn decode_json_rpc_message(
    decoded: &Value,
    diagnostic_payload: &[u8],
    expected_id: Option<u64>,
) -> Result<Value> {
    let object = decoded
        .as_object()
        .ok_or_else(|| invalid_json_error(diagnostic_payload))?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpError::Protocol(
            "MCP response did not declare JSON-RPC 2.0".to_owned(),
        ));
    }
    if let Some(expected_id) = expected_id
        && object.get("id").and_then(Value::as_u64) != Some(expected_id)
    {
        return Err(McpError::Protocol(format!(
            "MCP response id did not match request id {expected_id}"
        )));
    }
    if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
        let error = error
            .as_object()
            .ok_or_else(|| McpError::Protocol("MCP response error was not an object".to_owned()))?;
        let code = error.get("code").and_then(Value::as_i64).ok_or_else(|| {
            McpError::Protocol("MCP response error had no numeric code".to_owned())
        })?;
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                McpError::Protocol("MCP response error had no string message".to_owned())
            })?;
        return Err(McpError::Rpc {
            code,
            message: clip_utf8(message, MAX_JSON_DIAGNOSTIC_BYTES).to_owned(),
        });
    }
    object
        .get("result")
        .cloned()
        .ok_or_else(|| McpError::Protocol("MCP response had neither result nor error".to_owned()))
}

/// Extracts the data payload of every SSE event in stream order, accepting
/// standard multi-line `data:` framing as well as the Go client's usual
/// single line. Events without data (comments, bare `event:` lines) are
/// skipped.
fn extract_sse_data(payload: &[u8]) -> Vec<Vec<u8>> {
    let Ok(text) = std::str::from_utf8(payload) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    let mut saw_data = false;
    let mut finish_event = |lines: &mut Vec<&str>, saw_data: &mut bool| {
        if *saw_data {
            events.push(lines.join("\n").into_bytes());
        }
        lines.clear();
        *saw_data = false;
    };
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            finish_event(&mut lines, &mut saw_data);
            continue;
        }
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        saw_data = true;
        lines.push(data.strip_prefix(' ').unwrap_or(data));
    }
    finish_event(&mut lines, &mut saw_data);
    events
}

#[derive(Serialize)]
struct JsonRpcRequest {
    jsonrpc: &'static str,
    method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
}

impl JsonRpcRequest {
    fn request(id: u64, method: &'static str, params: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0",
            method,
            params,
            id: Some(id),
        }
    }

    fn notification(method: &'static str) -> Self {
        Self {
            jsonrpc: "2.0",
            method,
            params: None,
            id: None,
        }
    }
}

struct JsonRpcReply {
    result: Value,
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct ToolsListResponse {
    #[serde(default)]
    tools: Option<Vec<GatewayTool>>,
}

#[derive(Deserialize)]
struct ResourcesListResponse {
    #[serde(default)]
    resources: Option<Vec<McpResource>>,
}

#[derive(Deserialize)]
struct ResourceTemplatesListResponse {
    #[serde(rename = "resourceTemplates", default)]
    resource_templates: Option<Vec<McpResourceTemplate>>,
}

#[derive(Deserialize)]
struct ResourcesReadResponse {
    #[serde(default)]
    contents: Option<Vec<McpResourceContent>>,
}

fn null_to_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(|value| value.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc::{self, Receiver},
        thread::{self, JoinHandle},
    };

    use super::*;

    #[derive(Debug)]
    struct CapturedRequest {
        target: String,
        headers: BTreeMap<String, String>,
        body: Value,
    }

    fn read_request(stream: &mut TcpStream) -> CapturedRequest {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut request_line = String::new();
        reader
            .read_line(&mut request_line)
            .expect("read request line");
        let target = request_line
            .split_whitespace()
            .nth(1)
            .expect("request target")
            .to_owned();
        let mut headers = BTreeMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read request header");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').expect("header separator");
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let content_length = headers
            .get("content-length")
            .expect("content length")
            .parse::<usize>()
            .expect("numeric content length");
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).expect("read request body");
        CapturedRequest {
            target,
            headers,
            body: serde_json::from_slice(&body).expect("JSON-RPC request"),
        }
    }

    fn response(status: u16, body: &str, headers: &[(&str, &str)]) -> Vec<u8> {
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            _ => "Test Response",
        };
        let mut output = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (name, value) in headers {
            output.push_str(name);
            output.push_str(": ");
            output.push_str(value);
            output.push_str("\r\n");
        }
        output.push_str("\r\n");
        let mut output = output.into_bytes();
        output.extend_from_slice(body.as_bytes());
        output
    }

    fn rpc_response(id: u64, result: Value, sse: bool, session_id: Option<&str>) -> Vec<u8> {
        let body = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
        let body = if sse {
            format!("event: message\ndata: {body}\n\n")
        } else {
            body
        };
        let mut headers = Vec::new();
        if let Some(session_id) = session_id {
            headers.push(("Mcp-Session-Id", session_id));
        }
        response(200, &body, &headers)
    }

    fn test_server(responses: Vec<Vec<u8>>) -> (String, Receiver<CapturedRequest>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test address");
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept request");
                let request = read_request(&mut stream);
                sender.send(request).expect("send request");
                stream.write_all(&response).expect("write response");
                stream.flush().expect("flush response");
            }
        });
        (format!("http://{address}"), receiver, worker)
    }

    #[test]
    fn initializes_lists_and_calls_with_plain_or_sse_responses() {
        for sse in [false, true] {
            let (base_url, requests, worker) = test_server(vec![
                rpc_response(
                    1,
                    json!({"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {}}),
                    sse,
                    Some("session-123"),
                ),
                response(202, "", &[]),
                rpc_response(
                    2,
                    json!({"tools": [{
                        "name": "github_list_repos",
                        "description": "List repositories",
                        "inputSchema": {"type": "object", "properties": {"org": {"type": "string"}}}
                    }]}),
                    sse,
                    None,
                ),
                rpc_response(
                    3,
                    json!({"content": [{"type": "text", "text": "ok:github_list_repos"}]}),
                    sse,
                    None,
                ),
            ]);

            let session = McpSession::new(&base_url).expect("initialize session");
            assert_eq!(session.endpoint().path(), "/v1/mcp");
            assert_eq!(session.session_id().as_deref(), Some("session-123"));
            let tools = session.list_tools().expect("list tools");
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].name, "github_list_repos");
            let result = session
                .call_tool(
                    "github_list_repos",
                    Map::from_iter([("org".to_owned(), Value::String("acme".to_owned()))]),
                )
                .expect("call tool");
            assert_eq!(result.content[0].text, "ok:github_list_repos");

            let captured = (0..4)
                .map(|_| requests.recv().expect("captured request"))
                .collect::<Vec<_>>();
            worker.join().expect("server worker");
            assert!(captured.iter().all(|request| request.target == "/v1/mcp"));
            assert_eq!(captured[0].body["method"], "initialize");
            assert_eq!(captured[0].body["id"], 1);
            assert_eq!(
                captured[0].body["params"]["protocolVersion"],
                MCP_PROTOCOL_VERSION
            );
            assert_eq!(captured[1].body["method"], "notifications/initialized");
            assert!(captured[1].body.get("id").is_none());
            assert_eq!(captured[2].body["id"], 2);
            assert_eq!(captured[3].body["id"], 3);
            assert_eq!(
                captured[2].headers.get("mcp-session-id"),
                Some(&"session-123".to_owned())
            );
            assert!(
                !captured[0].headers.contains_key("mcp-protocol-version"),
                "initialize precedes any negotiated version"
            );
            for request in &captured[1..] {
                assert_eq!(
                    request.headers.get("mcp-protocol-version"),
                    Some(&MCP_PROTOCOL_VERSION.to_owned()),
                    "every request after initialize names the negotiated version"
                );
            }
            assert_eq!(
                captured[3].body["params"]["arguments"]["org"],
                Value::String("acme".to_owned())
            );
        }
    }

    #[test]
    fn a_stateless_server_on_a_newer_revision_is_used_without_a_session_id() {
        let (base_url, requests, worker) = test_server(vec![
            rpc_response(1, json!({"protocolVersion": "2025-06-18"}), false, None),
            response(202, "", &[]),
            rpc_response(2, json!({"tools": []}), false, None),
        ]);
        let session = McpSession::new(&base_url).expect("stateless initialize");
        assert_eq!(session.session_id(), None);
        assert_eq!(session.protocol_version(), "2025-06-18");
        session.list_tools().expect("list tools");
        let captured = (0..3)
            .map(|_| requests.recv().expect("captured request"))
            .collect::<Vec<_>>();
        worker.join().expect("server worker");
        assert!(
            captured
                .iter()
                .all(|request| !request.headers.contains_key("mcp-session-id")),
            "a stateless server is never sent a session id"
        );
        assert_eq!(
            captured[2].headers.get("mcp-protocol-version"),
            Some(&"2025-06-18".to_owned())
        );

        // Negative control: a revision this client does not speak is refused.
        let (base_url, requests, worker) = test_server(vec![rpc_response(
            1,
            json!({"protocolVersion": "1999-01-01"}),
            false,
            Some("session-old"),
        )]);
        let error = McpSession::new(&base_url).expect_err("unknown revision");
        assert!(
            error.to_string().contains("unexpected result"),
            "unexpected error: {error}"
        );
        requests.recv().expect("initialize request");
        worker.join().expect("server worker");
    }

    #[test]
    fn an_expired_session_is_reinitialized_once_and_the_call_resent() {
        let (base_url, requests, worker) = test_server(vec![
            rpc_response(
                1,
                json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
                false,
                Some("session-a"),
            ),
            response(202, "", &[]),
            // The gateway restarted and forgot session A.
            response(404, "unknown session", &[]),
            rpc_response(
                1,
                json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
                false,
                Some("session-b"),
            ),
            response(202, "", &[]),
            rpc_response(
                3,
                json!({"content": [{"type": "text", "text": "created"}]}),
                false,
                None,
            ),
        ]);
        let session = McpSession::new(&base_url).expect("initialize session");
        let clone = session.clone();
        let result = session
            .call_tool("github_create_issue", Map::new())
            .expect("the call succeeds on the new session");
        assert_eq!(result.content[0].text, "created");
        assert_eq!(
            clone.session_id().as_deref(),
            Some("session-b"),
            "clones share the re-established session"
        );
        let captured = (0..6)
            .map(|_| requests.recv().expect("captured request"))
            .collect::<Vec<_>>();
        worker.join().expect("server worker");
        assert_eq!(captured[2].body["method"], "tools/call");
        assert_eq!(
            captured[2].headers.get("mcp-session-id"),
            Some(&"session-a".to_owned())
        );
        assert_eq!(captured[3].body["method"], "initialize");
        assert!(!captured[3].headers.contains_key("mcp-session-id"));
        assert_eq!(captured[5].body["method"], "tools/call");
        assert_eq!(
            captured[5].headers.get("mcp-session-id"),
            Some(&"session-b".to_owned())
        );

        // Negative control: a second 404 on the fresh session is reported,
        // not retried forever.
        let (base_url, requests, worker) = test_server(vec![
            rpc_response(
                1,
                json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
                false,
                Some("session-a"),
            ),
            response(202, "", &[]),
            response(404, "", &[]),
            rpc_response(
                1,
                json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
                false,
                Some("session-b"),
            ),
            response(202, "", &[]),
            response(404, "", &[]),
        ]);
        let session = McpSession::new(&base_url).expect("initialize session");
        let error = session
            .call_tool("github_create_issue", Map::new())
            .expect_err("a persistent 404 surfaces");
        assert!(matches!(error, McpError::HttpStatus { status: 404, .. }));
        for _ in 0..6 {
            requests.recv().expect("captured request");
        }
        worker.join().expect("server worker");
    }

    #[test]
    fn only_read_only_requests_are_retried_after_a_transient_failure() {
        let timeouts = McpTimeouts {
            transient_retry_delay: Duration::from_millis(1),
            ..McpTimeouts::default()
        };
        let (base_url, requests, worker) = test_server(vec![
            rpc_response(
                1,
                json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
                false,
                Some("session-r"),
            ),
            response(202, "", &[]),
            response(503, "restarting", &[]),
            rpc_response(
                3,
                json!({"tools": [{"name": "github_list_repos"}]}),
                false,
                None,
            ),
            response(503, "restarting", &[]),
        ]);
        let session = McpClient::new(&base_url)
            .expect("client")
            .with_timeouts(timeouts)
            .initialize()
            .expect("initialize session");
        let tools = session.list_tools().expect("tools/list is retried once");
        assert_eq!(tools.len(), 1);
        let error = session
            .call_tool("github_create_issue", Map::new())
            .expect_err("a tool call may have run, so it is not retried");
        assert!(matches!(error, McpError::HttpStatus { status: 503, .. }));
        let captured = (0..5)
            .map(|_| requests.recv().expect("captured request"))
            .collect::<Vec<_>>();
        worker.join().expect("server worker");
        assert_eq!(captured[2].body["method"], "tools/list");
        assert_eq!(captured[3].body["method"], "tools/list");
        assert_eq!(captured[4].body["method"], "tools/call");
    }

    #[test]
    fn validates_inputs_and_enforces_response_bound() {
        assert!(matches!(
            validate_tool_name(""),
            Err(McpError::InvalidInput(message)) if message.contains("cannot be empty")
        ));
        assert!(matches!(
            validate_tool_name(" bad"),
            Err(McpError::InvalidInput(message)) if message.contains("whitespace")
        ));
        assert!(matches!(
            mcp_endpoint("ftp://gateway.example"),
            Err(McpError::InvalidInput(message)) if message.contains("http or https")
        ));

        let mut bytes = io::repeat(b'x').take((MAX_RESPONSE_BYTES + 1) as u64);
        assert!(matches!(
            read_limited(&mut bytes, MAX_RESPONSE_BYTES, &NeverCancelled),
            Err(McpError::ResponseTooLarge { limit }) if limit == MAX_RESPONSE_BYTES
        ));
    }

    #[test]
    fn preserves_rpc_diagnostics_and_observes_cancellation_before_dispatch() {
        let rpc_error = decode_json_rpc_response(
            br#"{"jsonrpc":"2.0","id":2,"error":{"code":-32001,"message":"connector unavailable"}}"#,
            Some(2),
        )
        .expect_err("JSON-RPC error must be returned");
        assert_eq!(
            rpc_error.to_string(),
            "MCP error: connector unavailable (code -32001)"
        );
        let invalid = decode_json_rpc_response(b"not JSON", Some(2))
            .expect_err("invalid JSON must be returned");
        assert_eq!(
            invalid.to_string(),
            "MCP response is not valid JSON: not JSON"
        );

        struct Cancelled;
        impl Cancellation for Cancelled {
            fn is_cancelled(&self) -> bool {
                true
            }
        }
        let client = McpClient::new("http://127.0.0.1:1").expect("build client");
        assert!(matches!(
            client.initialize_with(&Cancelled),
            Err(McpError::Cancelled)
        ));
    }

    #[test]
    fn an_oversized_result_is_paged_from_memory_without_temp_files() {
        let outputs = ConnectorOutputs::default();
        let complete = "é".repeat(MAX_CONNECTOR_OUTPUT_BYTES);
        let result = call_result_to_agent_result(
            "github_large",
            McpCallResult {
                content: vec![McpContentItem {
                    kind: "text".to_owned(),
                    text: complete.clone(),
                }],
                ..McpCallResult::default()
            },
            &outputs,
        )
        .expect("convert result");
        let text = result.content[0].plain_text().expect("text result");
        assert!(text.len() <= MAX_CONNECTOR_OUTPUT_BYTES + 256);
        assert!(
            text.contains(&format!(
                "Read more with {OUTPUT_TOOL_NAME} {{\"id\": \"out-1\", \"offset\": {MAX_CONNECTOR_OUTPUT_BYTES}}}"
            )),
            "{}",
            &text[text.len() - 200..]
        );
        assert!(!text.contains("Full output: /"), "no temp file path");

        // Paging from an odd offset lands on a character boundary and the
        // pages reassemble the complete text.
        let mut rebuilt = String::new();
        let mut offset = 0;
        while let Some(page) = outputs.page("out-1", offset, MAX_CONNECTOR_OUTPUT_BYTES - 1) {
            assert!(page.start <= offset);
            rebuilt.push_str(&page.text);
            if page.end >= page.retained_len {
                break;
            }
            offset = page.end;
        }
        assert_eq!(rebuilt, complete);
        let odd = outputs.page("out-1", 1, 1).expect("page");
        assert_eq!(odd.text, "é", "a mid-character offset moves back");

        // A small result is returned as is and nothing is retained.
        let small = outputs.first_page("short");
        assert_eq!(small, "short");
        assert!(outputs.page("out-2", 0, 10).is_none());
    }

    #[test]
    fn retained_outputs_are_bounded_by_count_and_bytes() {
        let outputs = ConnectorOutputs::default();
        let first = outputs.retain("first");
        for _ in 0..MAX_RETAINED_OUTPUTS {
            outputs.retain("more");
        }
        assert!(
            outputs.page(&first, 0, 10).is_none(),
            "the oldest result goes first"
        );

        let huge = "x".repeat(MAX_RETAINED_OUTPUT_BYTES + 10);
        let id = outputs.retain(&huge);
        let page = outputs.page(&id, 0, 10).expect("head is kept");
        assert_eq!(page.retained_len, MAX_RETAINED_OUTPUT_BYTES);
        assert_eq!(page.original_len, huge.len());
        assert!(page_footer(&id, &page).contains("only the first"));
        assert!(
            format!("{outputs:?}").contains("retained: 1"),
            "everything else was evicted to fit the budget"
        );
    }

    #[test]
    fn gateway_tool_becomes_an_executable_agent_tool() {
        let (base_url, requests, worker) = test_server(vec![
            rpc_response(
                1,
                json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
                false,
                Some("session-456"),
            ),
            response(202, "", &[]),
            rpc_response(
                2,
                json!({"content": [{"type": "text", "text": "created"}]}),
                false,
                None,
            ),
        ]);
        let session = McpSession::new(&base_url).expect("initialize session");
        let tool = gateway_tool_to_agent_tool(
            session,
            GatewayTool {
                name: "github_create_issue".to_owned(),
                description: String::new(),
                input_schema: json!({"type": "array"}),
            },
            ConnectorOutputs::default(),
        )
        .expect("create agent tool");
        assert_eq!(
            tool.description,
            "Aperture connector tool: github_create_issue"
        );
        assert_eq!(tool.parameters, json!({"type": "object", "properties": {}}));

        let updates = Arc::new(std::sync::Mutex::new(Vec::new()));
        let updates_for_callback = Arc::clone(&updates);
        let on_update: agent::ToolUpdate = Arc::new(move |update| {
            updates_for_callback
                .lock()
                .expect("updates lock")
                .push(update);
        });
        let result = (tool.execute)(
            agent::CancellationToken::default(),
            "tool-call-1".to_owned(),
            BTreeMap::from([("title".to_owned(), Value::String("Issue".to_owned()))]),
            on_update,
        )
        .expect("execute agent tool");
        assert_eq!(result.content[0].plain_text(), Some("created"));
        assert_eq!(updates.lock().expect("updates lock").len(), 1);

        let captured = (0..3)
            .map(|_| requests.recv().expect("captured request"))
            .collect::<Vec<_>>();
        worker.join().expect("server worker");
        assert_eq!(captured[2].body["method"], "tools/call");
        assert_eq!(
            captured[2].body["params"]["name"],
            Value::String("github_create_issue".to_owned())
        );
        assert_eq!(
            captured[2].body["params"]["arguments"]["title"],
            Value::String("Issue".to_owned())
        );
    }

    #[test]
    fn gateway_tool_adapter_coerces_untrusted_schema() {
        assert_eq!(
            coerce_input_schema(&json!({"type": "array"})),
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            coerce_input_schema(
                &json!({"type": "object", "properties": {"x": {"type": "string"}}})
            ),
            json!({"type": "object", "properties": {"x": {"type": "string"}}})
        );
    }

    #[test]
    fn sse_reply_may_follow_server_notifications() {
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info"}});
        let reply = json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}});
        let stream = format!(
            ": keepalive\nevent: message\ndata: {notification}\n\nevent: message\ndata: {reply}\n\n"
        );
        assert_eq!(
            decode_json_rpc_response(stream.as_bytes(), Some(7)).expect("reply after notification"),
            json!({"ok": true})
        );

        let only_notification = format!("event: message\ndata: {notification}\n\n");
        let error = decode_json_rpc_response(only_notification.as_bytes(), Some(7))
            .expect_err("a stream without the reply must not be mistaken for it");
        assert!(
            error.to_string().contains("did not match request id 7"),
            "unexpected error: {error}"
        );

        // The same shape end to end: the gateway answers initialize with a
        // notification event ahead of the actual reply.
        let init_reply = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"protocolVersion": MCP_PROTOCOL_VERSION}
        });
        let body = format!(
            "event: message\ndata: {notification}\n\nevent: message\ndata: {init_reply}\n\n"
        );
        let (base_url, requests, worker) = test_server(vec![
            response(200, &body, &[("Mcp-Session-Id", "session-sse")]),
            response(202, "", &[]),
        ]);
        let session = McpSession::new(&base_url).expect("initialize through a noisy stream");
        assert_eq!(session.session_id().as_deref(), Some("session-sse"));
        for _ in 0..2 {
            requests.recv().expect("captured request");
        }
        worker.join().expect("server worker");
    }

    #[test]
    fn redirects_are_reported_not_followed() {
        let victim = TcpListener::bind("127.0.0.1:0").expect("bind victim listener");
        victim
            .set_nonblocking(true)
            .expect("nonblocking victim listener");
        let victim_url = format!(
            "http://{}/v1/mcp",
            victim.local_addr().expect("victim address")
        );
        let (base_url, requests, worker) =
            test_server(vec![response(307, "", &[("Location", &victim_url)])]);

        let error = McpSession::new(&base_url).expect_err("redirect must not be followed");
        assert!(
            matches!(error, McpError::HttpStatus { status: 307, .. }),
            "unexpected error: {error}"
        );
        requests.recv().expect("initialize request");
        worker.join().expect("server worker");
        assert!(
            matches!(victim.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "the redirect target must never see the session request"
        );
    }

    #[test]
    fn tool_names_follow_the_provider_grammar_and_schemas_are_bounded() {
        assert!(validate_tool_name("github_list-repos1").is_ok());
        assert!(validate_tool_name(&"a".repeat(MAX_TOOL_NAME_BYTES)).is_ok());
        assert!(matches!(
            validate_tool_name(&"a".repeat(MAX_TOOL_NAME_BYTES + 1)),
            Err(McpError::InvalidInput(message)) if message.contains("exceeds")
        ));
        for name in ["github.list", "tab\tname", "ünïcode", "a b"] {
            assert!(
                matches!(
                    validate_tool_name(name),
                    Err(McpError::InvalidInput(message)) if message.contains("ASCII letters")
                ),
                "{name:?} must be rejected"
            );
        }

        let (base_url, requests, worker) = test_server(vec![
            rpc_response(
                1,
                json!({"protocolVersion": MCP_PROTOCOL_VERSION}),
                false,
                Some("session-789"),
            ),
            response(202, "", &[]),
            rpc_response(
                2,
                json!({"tools": [
                    {"name": "github_list_repos", "inputSchema": {"type": "object"}},
                    {"name": "github.bad", "inputSchema": {"type": "object"}}
                ]}),
                false,
                None,
            ),
        ]);
        let session = McpSession::new(&base_url).expect("initialize session");
        let tools = session.list_tools().expect("list tools");
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["github_list_repos"],
            "a name no provider accepts is omitted instead of failing the listing"
        );
        for _ in 0..3 {
            requests.recv().expect("captured request");
        }
        worker.join().expect("server worker");

        let oversized = json!({
            "type": "object",
            "properties": {"blob": {"description": "x".repeat(MAX_INPUT_SCHEMA_BYTES)}}
        });
        let error = gateway_tool_to_agent_tool(
            session,
            GatewayTool {
                name: "github_huge".to_owned(),
                description: String::new(),
                input_schema: oversized,
            },
            ConnectorOutputs::default(),
        )
        .expect_err("an oversized schema must not reach the model");
        assert!(
            matches!(&error, McpError::InvalidInput(message) if message.contains("input schema exceeds")),
            "unexpected error: {error}"
        );
    }
}
