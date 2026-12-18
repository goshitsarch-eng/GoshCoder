//! Core pi-compatible LLM data types.
//!
//! These types intentionally preserve the JSON field names used by existing
//! session files and provider payload adapters. Protocol-specific clients are
//! layered on top of this module as they are migrated.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error as DeError, IntoDeserializer},
};
use serde_json::Value;

pub const THINKING_OFF: &str = "off";
pub const THINKING_MINIMAL: &str = "minimal";
pub const THINKING_LOW: &str = "low";
pub const THINKING_MEDIUM: &str = "medium";
pub const THINKING_HIGH: &str = "high";
pub const THINKING_XHIGH: &str = "xhigh";
pub const THINKING_MAX: &str = "max";

pub type Api = String;
pub type ProviderId = String;
pub type ThinkingLevel = String;
pub type ThinkingLevelMap = BTreeMap<String, Option<String>>;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ThinkingBudgets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimal: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct TextContent {
    pub text: String,
    #[serde(
        rename = "textSignature",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub text_signature: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(
        rename = "thinkingSignature",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub thinking_signature: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub redacted: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImageContent {
    pub data: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: BTreeMap<String, Value>,
    #[serde(
        rename = "thoughtSignature",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub thought_signature: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub namespace: String,
}

/// A content block is discriminated by pi's required `type` field.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum ContentBlock {
    #[serde(rename = "text")]
    Text(TextContent),
    #[serde(rename = "thinking")]
    Thinking(ThinkingContent),
    #[serde(rename = "image")]
    Image(ImageContent),
    #[serde(rename = "toolCall")]
    ToolCall(ToolCall),
}

impl ContentBlock {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(TextContent {
            text: value.into(),
            ..TextContent::default()
        })
    }

    pub fn plain_text(&self) -> Option<&str> {
        match self {
            Self::Text(content) => Some(&content.text),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl UserContent {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Blocks(_) => None,
        }
    }

    pub fn blocks(&self) -> Vec<ContentBlock> {
        match self {
            Self::Text(text) if text.is_empty() => Vec::new(),
            Self::Text(text) => vec![ContentBlock::text(text)],
            Self::Blocks(blocks) => blocks.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UserMessage {
    #[serde(default = "user_role")]
    pub role: String,
    pub content: UserContent,
    pub timestamp: i64,
    /// Exact persisted Auto Mode stage-dispatch ID for crash-safe exactly-once startup
    /// recovery and typed internal-dispatch verification (R9-01, R9-08).
    #[serde(
        rename = "dispatchId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub dispatch_id: Option<String>,
    /// Typed internal advisor-gate marker set ONLY in-process by `advisor_runtime` so
    /// user-supplied text or untrusted restored session JSONL can NEVER forge advisor-gate
    /// follow-up priority or skip mission-scope validation (R9-01, R10-01).
    #[serde(skip)]
    pub internal_advisor_gate: bool,
    /// Typed internal Ralph iteration marker set ONLY in-process by Ralph's prompt builder so
    /// structural task extraction never applies to untrusted user prompts or restored JSONL (R10-01).
    #[serde(skip)]
    pub internal_ralph_dispatch: bool,
    /// Typed marker set ONLY in-process for Auto Mode continuation prompts constructed by
    /// `main.rs` so `advisor_runtime` preserves the active task/revision-round tracker
    /// without treating them as new user tasks AND without granting any mission-scope bypass
    /// (R10-01). Skipped from serialization so untrusted session JSONL can never forge it.
    #[serde(skip)]
    pub internal_auto_continuation: bool,
    /// Optional user guidance merged onto a pending lifecycle dispatch so the engine
    /// boundary can validate user guidance independently (R9-01).
    #[serde(
        rename = "extraUserGuidance",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub extra_user_guidance: Option<String>,
}

impl UserMessage {
    pub fn text(content: impl Into<String>, timestamp: i64) -> Self {
        Self {
            role: user_role(),
            content: UserContent::Text(content.into()),
            timestamp,
            dispatch_id: None,
            internal_advisor_gate: false,
            internal_ralph_dispatch: false,
            internal_auto_continuation: false,
            extra_user_guidance: None,
        }
    }

    /// Constructs a typed internal advisor-gate nudge (never forgeable by plain text; R9-01).
    pub fn advisor_gate(content: impl Into<String>, timestamp: i64) -> Self {
        Self {
            internal_advisor_gate: true,
            ..Self::text(content, timestamp)
        }
    }

    /// Marks this message as a trusted Ralph iteration dispatch built by `ralph::build_prompt*`
    /// so structural task-body extraction applies only to genuine Ralph payloads (R10-01).
    pub fn with_internal_ralph_dispatch(mut self) -> Self {
        self.internal_ralph_dispatch = true;
        self
    }

    /// Marks this message as an in-process Auto Mode continuation prompt so the advisor
    /// revision-round tracker continues the active task instead of starting a new task
    /// (grants zero mission-scope exemption).
    pub fn with_internal_auto_continuation(mut self) -> Self {
        self.internal_auto_continuation = true;
        self
    }

    /// Attaches an exact persisted Auto Mode stage-dispatch identity (R9-08).
    pub fn with_dispatch_id(mut self, dispatch_id: impl Into<String>) -> Self {
        self.dispatch_id = Some(dispatch_id.into());
        self
    }

    /// Attaches separately-tracked user guidance appended to a pending dispatch (R9-01).
    pub fn with_extra_user_guidance(mut self, guidance: Option<String>) -> Self {
        self.extra_user_guidance = guidance;
        self
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct UsageCost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(rename = "cacheRead", default)]
    pub cache_read: f64,
    #[serde(rename = "cacheWrite", default)]
    pub cache_write: f64,
    #[serde(default)]
    pub total: f64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Usage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(rename = "cacheRead", default)]
    pub cache_read: u64,
    #[serde(rename = "cacheWrite", default)]
    pub cache_write: u64,
    #[serde(
        rename = "cacheWrite1h",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_write_1h: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(rename = "totalTokens", default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cost: UsageCost,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct DeferredHandle {
    pub provider: String,
    #[serde(rename = "modelId")]
    pub model_id: String,
    pub api: String,
    pub id: String,
    #[serde(rename = "expiresAt", default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(
        rename = "pollAfterMs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub poll_after_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AssistantMessage {
    #[serde(default = "assistant_role")]
    pub role: String,
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    pub api: Api,
    pub provider: ProviderId,
    pub model: String,
    #[serde(
        rename = "responseModel",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub response_model: String,
    #[serde(
        rename = "responseId",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub response_id: String,
    /// pi's `providerThinkingLevel`: the provider-native effort this reply
    /// was produced at, recorded by protocols that replay it (Anthropic's
    /// per-message effort markers). Absent for unmanaged replies.
    #[serde(
        rename = "providerThinkingLevel",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Value>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(
        rename = "stopReason",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub stop_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<DeferredHandle>,
    #[serde(
        rename = "errorMessage",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub error_message: String,
    #[serde(
        rename = "rawStopReason",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub raw_stop_reason: String,
    #[serde(rename = "endTurn", default, skip_serializing_if = "Option::is_none")]
    pub end_turn: Option<bool>,
    /// Exact credential mechanism that authenticated this provider request (B07, S14).
    #[serde(
        rename = "authMechanism",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auth_mechanism: Option<String>,
    /// R11-02 (Round 13): Stable durable attempt identifier stamped at execution time so
    /// reconciled attempts from the durable executor-attempt journal are never double-counted
    /// alongside historical/legacy transcript deltas across restarts.
    #[serde(
        rename = "accountingAttemptId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub accounting_attempt_id: Option<String>,
    /// R11-02 (Round 15): Monotonic durable executor-attempt journal sequence assigned when
    /// `ExecutorRequestLease::settle` persists this attempt, allowing O(1) HWM-based
    /// deduplication across crash-before-watermark restarts without unbounded attempt-ID sets.
    #[serde(
        rename = "accountingJournalSeq",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub accounting_journal_seq: Option<u64>,
    /// R24-P1-01: Canonical logical selected `(provider, model)` recorded alongside
    /// `accounting_attempt_id` / `accounting_journal_seq` so gateway-routed wire model rewrites
    /// (e.g., Aperture `claude` -> `anthropic/claude`) remain reconciled identically to the journal.
    #[serde(
        rename = "accountingProvider",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub accounting_provider: Option<String>,
    #[serde(
        rename = "accountingModel",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub accounting_model: Option<String>,
    pub timestamp: i64,
}

impl AssistantMessage {
    pub fn error(
        api: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        message: impl Into<String>,
        timestamp: i64,
    ) -> Self {
        Self {
            role: assistant_role(),
            content: vec![ContentBlock::text("")],
            api: api.into(),
            provider: provider.into(),
            model: model.into(),
            stop_reason: "error".to_owned(),
            error_message: message.into(),
            timestamp,
            ..Self::default()
        }
    }
}

impl Default for AssistantMessage {
    fn default() -> Self {
        Self {
            role: assistant_role(),
            content: Vec::new(),
            api: String::new(),
            provider: String::new(),
            model: String::new(),
            response_model: String::new(),
            response_id: String::new(),
            provider_thinking_level: None,
            diagnostics: Vec::new(),
            usage: Usage::default(),
            stop_reason: String::new(),
            deferred: None,
            error_message: String::new(),
            raw_stop_reason: String::new(),
            end_turn: None,
            auth_mechanism: None,
            accounting_attempt_id: None,
            accounting_journal_seq: None,
            accounting_provider: None,
            accounting_model: None,
            timestamp: 0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolResultMessage {
    #[serde(default = "tool_result_role")]
    pub role: String,
    #[serde(rename = "toolCallId")]
    pub tool_call_id: String,
    #[serde(rename = "toolName")]
    pub tool_name: String,
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(
        rename = "addedToolNames",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub added_tool_names: Vec<String>,
    #[serde(rename = "isError")]
    pub is_error: bool,
    pub timestamp: i64,
}

impl Default for ToolResultMessage {
    fn default() -> Self {
        Self {
            role: tool_result_role(),
            tool_call_id: String::new(),
            tool_name: String::new(),
            content: Vec::new(),
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: 0,
        }
    }
}

/// LLM transcript messages. Deserialization dispatches on `role`, mirroring
/// pi's strict behavior instead of accepting a structurally similar message
/// with the wrong role.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    User(UserMessage),
    Assistant(Box<AssistantMessage>),
    ToolResult(Box<ToolResultMessage>),
}

impl Message {
    pub fn role(&self) -> &'static str {
        match self {
            Self::User(_) => "user",
            Self::Assistant(_) => "assistant",
            Self::ToolResult(_) => "toolResult",
        }
    }

    pub fn text_preview(&self) -> String {
        match self {
            Self::User(message) => match &message.content {
                UserContent::Text(text) => text.clone(),
                UserContent::Blocks(blocks) => text_from_blocks(blocks),
            },
            Self::Assistant(message) => text_from_blocks(&message.content),
            Self::ToolResult(message) => text_from_blocks(&message.content),
        }
    }
}

impl Serialize for Message {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::User(message) => message.serialize(serializer),
            Self::Assistant(message) => message.serialize(serializer),
            Self::ToolResult(message) => message.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let role = value
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| D::Error::custom("llm: message has no role"))?;
        let decode = |value: Value| value.into_deserializer();
        match role {
            "user" => UserMessage::deserialize(decode(value))
                .map(Self::User)
                .map_err(D::Error::custom),
            "assistant" => AssistantMessage::deserialize(decode(value))
                .map(Box::new)
                .map(Self::Assistant)
                .map_err(D::Error::custom),
            "toolResult" => ToolResultMessage::deserialize(decode(value))
                .map(Box::new)
                .map(Self::ToolResult)
                .map_err(D::Error::custom),
            other => Err(D::Error::custom(format!(
                "llm: unknown message role {other:?}"
            ))),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(
        rename = "constrainedSampling",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub constrained_sampling: Option<Value>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Context {
    #[serde(
        rename = "systemPrompt",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub system_prompt: String,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ModelCostRates {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(rename = "cacheRead", default)]
    pub cache_read: f64,
    #[serde(rename = "cacheWrite", default)]
    pub cache_write: f64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ModelCostTier {
    #[serde(flatten)]
    pub rates: ModelCostRates,
    #[serde(rename = "inputTokensAbove")]
    pub input_tokens_above: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ModelCost {
    #[serde(flatten)]
    pub rates: ModelCostRates,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ModelCostTier>,
}

/// Provider/model metadata from the generated catalog.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub api: Api,
    pub provider: ProviderId,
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
    #[serde(
        rename = "samplingParams",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub sampling_params: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<Value>,
}

impl Model {
    pub fn supports_images(&self) -> bool {
        self.input.iter().any(|input| input == "image")
    }
}

fn text_from_blocks(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(ContentBlock::plain_text)
        .collect::<Vec<_>>()
        .join(" ")
}

fn user_role() -> String {
    "user".to_owned()
}

fn assistant_role() -> String {
    "assistant".to_owned()
}

fn tool_result_role() -> String {
    "toolResult".to_owned()
}

fn is_false(value: &bool) -> bool {
    !value
}

/// Which tool result answers which tool call, in a message history.
///
/// Call ids are only unique within one assistant message: several
/// OpenAI-compatible servers number calls `call_0`, `call_1` on every turn,
/// and a call the provider sent without an id has only its name. Keying a
/// whole history by id would show one result under every call that shares
/// it, so each result answers the oldest earlier call with the same id (or,
/// without an id, the same name) that is still waiting for one.
#[derive(Debug, Default)]
pub struct ToolPairing {
    /// (assistant message index, content block index) -> result message index.
    calls: BTreeMap<(usize, usize), usize>,
    answered: BTreeSet<usize>,
}

impl ToolPairing {
    /// Pairs the tool calls and results of `messages`, whose positions are
    /// the indices the lookups use; `None` holds the place of an entry that
    /// is not a message (a compaction marker in an export).
    pub fn new<'a>(messages: impl IntoIterator<Item = Option<&'a Message>>) -> Self {
        let mut pairing = Self::default();
        let mut waiting = BTreeMap::<(bool, String), VecDeque<(usize, usize)>>::new();
        for (index, message) in messages.into_iter().enumerate() {
            match message {
                Some(Message::Assistant(assistant)) => {
                    for (block, content) in assistant.content.iter().enumerate() {
                        if let ContentBlock::ToolCall(call) = content {
                            waiting
                                .entry(Self::key(&call.id, &call.name))
                                .or_default()
                                .push_back((index, block));
                        }
                    }
                }
                Some(Message::ToolResult(result)) => {
                    if let Some(call) = waiting
                        .get_mut(&Self::key(&result.tool_call_id, &result.tool_name))
                        .and_then(VecDeque::pop_front)
                    {
                        pairing.calls.insert(call, index);
                        pairing.answered.insert(index);
                    }
                }
                _ => {}
            }
        }
        pairing
    }

    fn key(id: &str, name: &str) -> (bool, String) {
        if id.is_empty() {
            (false, name.to_owned())
        } else {
            (true, id.to_owned())
        }
    }

    /// The index of the result answering block `block` of message `message`.
    pub fn result_for(&self, message: usize, block: usize) -> Option<usize> {
        self.calls.get(&(message, block)).copied()
    }

    /// Whether the result at `index` answers a call in the history.
    pub fn is_answer(&self, index: usize) -> bool {
        self.answered.contains(&index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_messages_keep_pi_json_shapes() {
        let message = Message::Assistant(Box::new(AssistantMessage {
            api: "anthropic-messages".to_owned(),
            provider: "anthropic".to_owned(),
            model: "claude-sonnet-5".to_owned(),
            content: vec![
                ContentBlock::Thinking(ThinkingContent {
                    thinking: "considering".to_owned(),
                    thinking_signature: "opaque".to_owned(),
                    ..ThinkingContent::default()
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: "toolu_01".to_owned(),
                    name: "read".to_owned(),
                    arguments: BTreeMap::from([("path".to_owned(), json!("main.rs"))]),
                    ..ToolCall::default()
                }),
            ],
            stop_reason: "toolUse".to_owned(),
            timestamp: 2,
            ..AssistantMessage::default()
        }));

        let encoded = serde_json::to_value(&message).expect("encode");
        assert_eq!(encoded["role"], "assistant");
        assert_eq!(encoded["content"][0]["type"], "thinking");
        assert_eq!(encoded["content"][0]["thinkingSignature"], "opaque");
        assert_eq!(encoded["content"][1]["type"], "toolCall");
        assert_eq!(encoded["content"][1]["arguments"]["path"], "main.rs");

        let decoded: Message = serde_json::from_value(encoded).expect("decode");
        assert_eq!(decoded, message);
    }

    #[test]
    fn unknown_message_roles_are_rejected() {
        let error = serde_json::from_value::<Message>(json!({
            "role": "hookMessage",
            "content": "not a model message"
        }))
        .expect_err("unknown role should not silently enter LLM context");

        assert!(error.to_string().contains("unknown message role"));
    }

    #[test]
    fn model_catalog_metadata_keeps_optional_compat() {
        let model: Model = serde_json::from_value(json!({
            "id": "test",
            "name": "Test",
            "api": "openai-responses",
            "provider": "example",
            "baseUrl": "https://example.test/v1",
            "reasoning": true,
            "input": ["text", "image"],
            "cost": {},
            "contextWindow": 128000,
            "maxTokens": 4096,
            "compat": {"supportsReasoning": true}
        }))
        .expect("decode model");

        assert!(model.supports_images());
        assert_eq!(model.compat, Some(json!({"supportsReasoning": true})));
    }

    #[test]
    fn tool_pairing_answers_the_oldest_waiting_call() {
        let call = |id: &str, name: &str| {
            ContentBlock::ToolCall(ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                ..ToolCall::default()
            })
        };
        let assistant = |content| {
            Message::Assistant(Box::new(AssistantMessage {
                content,
                ..AssistantMessage::default()
            }))
        };
        let result = |id: &str, name: &str| {
            Message::ToolResult(Box::new(ToolResultMessage {
                tool_call_id: id.to_owned(),
                tool_name: name.to_owned(),
                ..ToolResultMessage::default()
            }))
        };
        let messages = [
            assistant(vec![call("a", "read"), call("", "ls")]),
            result("a", "read"),
            result("", "ls"),
            assistant(vec![call("a", "read"), call("", "ls")]),
            result("", "ls"),
            result("a", "read"),
            // Answers nothing: every call above already has its result.
            result("a", "read"),
        ];
        let mut items = messages.iter().map(Some).collect::<Vec<_>>();
        // A placeholder (an export's compaction marker) keeps the indices.
        items.insert(3, None);
        let pairing = ToolPairing::new(items);
        assert_eq!(pairing.result_for(0, 0), Some(1));
        assert_eq!(pairing.result_for(0, 1), Some(2));
        assert_eq!(pairing.result_for(4, 0), Some(6));
        assert_eq!(pairing.result_for(4, 1), Some(5));
        assert!(pairing.is_answer(6));
        assert!(!pairing.is_answer(7));
    }
}
