//! Chat-only tool fallback for OmniRoute models that cannot emit native tool
//! calls.
//!
//! Native port of the prompt-tools adapter of omniroute-agent-extension 2.0.1
//! (`index.ts` at 10c2ace; upstream dropped the layer in 3.1.0). Some
//! web-synchronized OmniRoute models return prose but cannot produce OpenAI
//! `tool_calls`. This adapter renders the tool schemas into a compact text
//! protocol, flattens the transcript into plain user/assistant text, and
//! parses literal `<tool_call>` blocks out of a reply that consists of nothing
//! else, so the agent loop sees ordinary tool events. The streaming glue lives
//! in [`crate::providers`]; this module holds the protocol itself so it can be
//! tested without a transport.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::llm;

pub use crate::omniroute::PROMPT_TOOLS_API as API;

const OPEN_TAG: &str = "<tool_call>";
const CLOSE_TAG: &str = "</tool_call>";
const PROBLEM_PREVIEW_CHARS: usize = 200;
/// Tool descriptions are cut to this many characters in the protocol, as in
/// upstream's `compactToolDescription`.
const TOOL_DESCRIPTION_CHARS: usize = 180;

static TOOL_CALL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// One tool invocation parsed out of a reply.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedToolCall {
    pub name: String,
    pub arguments: BTreeMap<String, Value>,
}

/// The reply split into prose and tool calls, plus the blocks that could not
/// be understood. Those are reported back to the model so it can re-emit them
/// in the documented shape instead of being dropped silently.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedReply {
    pub prose: String,
    pub calls: Vec<ParsedToolCall>,
    pub problems: Vec<String>,
}

impl ParsedReply {
    /// The prose the model sees, with a re-emission note appended when a
    /// block was malformed.
    pub fn prose_with_problems(&self) -> String {
        if self.problems.is_empty() {
            return self.prose.clone();
        }
        let mut text = self.prose.clone();
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(
            "[omni-prompt-tools] Could not parse tool call(s). Re-emit each as:\n\
<tool_call>{\"name\":\"tool_name\",\"arguments\":{}}</tool_call>\n- ",
        );
        text.push_str(&self.problems.join("\n- "));
        text
    }
}

/// Builds the request the underlying chat-completions call receives: the
/// system prompt extended with the text protocol, the transcript flattened
/// to plain text, and no native tools.
pub fn inner_context(context: &llm::Context) -> llm::Context {
    let mut system_prompt = context.system_prompt.clone();
    if !context.tools.is_empty() {
        let protocol = render_tool_protocol(&context.tools);
        system_prompt = format!("{system_prompt}\n\n{protocol}").trim().to_owned();
    }
    llm::Context {
        system_prompt,
        messages: flatten_messages(&context.messages),
        tools: Vec::new(),
    }
}

/// Renders the tool-calling protocol the model must follow: upstream 2.0.1's
/// compact wording, one line per tool with its JSON Schema inline.
pub fn render_tool_protocol(tools: &[llm::Tool]) -> String {
    let mut lines: Vec<String> = [
        "# GoshCoder prompt tools",
        "Native/internal tool calls are unavailable for this chat-only model.",
        "To call tools, the entire assistant message must be only <tool_call> block(s), no prose/markdown/extra text.",
        "If any extra text appears beside <tool_call>, it is normal text and no tool executes.",
        "Format: <tool_call>{\"name\":\"tool_name\",\"arguments\":{}}</tool_call>",
        "Use valid JSON. arguments must be an object. After tool calls, stop and wait for <tool_result>.",
        "Never invent tool output. If no tool is needed, answer normally without <tool_call>.",
        "Available tools:",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    for tool in tools {
        let description = compact_description(&tool.description);
        let separator = if description.is_empty() { "" } else { ": " };
        lines.push(format!(
            "- {}{separator}{description}; parameters={}",
            tool.name, tool.parameters
        ));
    }
    lines.join("\n")
}

/// Collapses whitespace and keeps the first [`TOOL_DESCRIPTION_CHARS`]
/// characters, so long tool manuals do not swamp a chat-only model.
fn compact_description(description: &str) -> String {
    description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(TOOL_DESCRIPTION_CHARS)
        .collect()
}

/// Extracts the `<tool_call>…</tool_call>` blocks of a reply. As in upstream
/// 2.0.1 (40c0218), calls run only when the reply is nothing but blocks and
/// whitespace: any other text, an unterminated block included, makes the
/// whole reply prose, so an example or a stray snippet never executes. A
/// block that is not a JSON object with a string `name` becomes a problem
/// report instead of a call.
pub fn parse_tool_calls(text: &str) -> ParsedReply {
    let original = text.trim();
    let mut bodies = Vec::new();
    let mut outside = String::new();
    let mut rest = text;
    loop {
        let Some(open) = rest.find(OPEN_TAG) else {
            outside.push_str(rest);
            break;
        };
        let after_open = &rest[open + OPEN_TAG.len()..];
        let Some(close) = after_open.find(CLOSE_TAG) else {
            outside.push_str(rest);
            break;
        };
        outside.push_str(&rest[..open]);
        bodies.push(after_open[..close].trim());
        rest = &after_open[close + CLOSE_TAG.len()..];
    }
    if bodies.is_empty() || !outside.trim().is_empty() {
        return ParsedReply {
            prose: original.to_owned(),
            ..ParsedReply::default()
        };
    }
    let mut reply = ParsedReply::default();
    for body in bodies {
        match parse_call(strip_fences(body)) {
            Ok(call) => reply.calls.push(call),
            Err(problem) => reply.problems.push(problem),
        }
    }
    reply
}

fn parse_call(body: &str) -> Result<ParsedToolCall, String> {
    let raw: Value = serde_json::from_str(body)
        .map_err(|error| format!("invalid JSON in <tool_call> ({error}): {}", preview(body)))?;
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return Err(format!(
            "tool_call missing a string \"name\": {}",
            preview(body)
        ));
    }
    let arguments = match raw.get("arguments") {
        Some(Value::Object(object)) => object
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        Some(Value::String(encoded)) => serde_json::from_str::<Value>(encoded)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .map(|object| object.into_iter().collect())
            .unwrap_or_default(),
        _ => BTreeMap::new(),
    };
    Ok(ParsedToolCall { name, arguments })
}

/// Removes a Markdown code fence a model wrapped the JSON in despite the
/// rules: an opening ``` or ```json line and a closing ``` line.
fn strip_fences(body: &str) -> &str {
    let mut text = body;
    if let Some(after) = text.strip_prefix("```") {
        let after = after
            .get(..4)
            .filter(|prefix| prefix.eq_ignore_ascii_case("json"))
            .map_or(after, |_| &after[4..]);
        text = after.trim_start_matches([' ', '\t']);
        text = text.strip_prefix('\n').unwrap_or(text);
    }
    if let Some(before) = text.trim_end().strip_suffix("```") {
        text = before.trim_end();
    }
    text.trim()
}

fn preview(body: &str) -> String {
    let mut chars = body.chars();
    let clipped: String = chars.by_ref().take(PROBLEM_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        format!("{clipped}...")
    } else {
        clipped
    }
}

/// Joins the text blocks of a message, ignoring thinking, images, and tool
/// calls.
pub fn content_text(blocks: &[llm::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(llm::ContentBlock::plain_text)
        .collect::<Vec<_>>()
        .concat()
}

/// A tool-call id unique within the process, in the shape the original used.
pub fn next_call_id() -> String {
    format!(
        "call_omni_{:x}_{}",
        now_millis(),
        TOOL_CALL_SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1
    )
}

/// Rewrites the transcript as alternating plain-text turns: assistant tool
/// calls become `<tool_call>` blocks and tool results become `<tool_result>`
/// user turns, with consecutive same-role turns merged.
fn flatten_messages(messages: &[llm::Message]) -> Vec<llm::Message> {
    let mut output: Vec<llm::Message> = Vec::with_capacity(messages.len());
    let mut push = |role: &str, text: String| {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        match (output.last_mut(), role) {
            (Some(llm::Message::User(previous)), "user") => {
                let merged = format!("{}\n\n{text}", user_text(previous));
                previous.content = llm::UserContent::Text(merged);
            }
            (Some(llm::Message::Assistant(previous)), "assistant") => {
                let merged = format!("{}\n\n{text}", content_text(&previous.content));
                previous.content = vec![llm::ContentBlock::text(merged)];
            }
            (_, "user") => output.push(llm::Message::User(llm::UserMessage::text(
                text,
                now_millis(),
            ))),
            _ => output.push(llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: vec![llm::ContentBlock::text(text)],
                stop_reason: "stop".to_owned(),
                timestamp: now_millis(),
                ..llm::AssistantMessage::default()
            }))),
        }
    };
    for message in messages {
        match message {
            llm::Message::User(user) => push("user", user_text(user)),
            llm::Message::Assistant(assistant) => {
                let mut parts = vec![content_text(&assistant.content)];
                for block in &assistant.content {
                    if let llm::ContentBlock::ToolCall(call) = block {
                        let encoded = json!({"name": call.name, "arguments": call.arguments});
                        parts.push(format!("{OPEN_TAG}\n{encoded}\n{CLOSE_TAG}"));
                    }
                }
                let joined = parts
                    .into_iter()
                    .filter(|part| !part.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                push("assistant", joined);
            }
            llm::Message::ToolResult(result) => {
                let tag = if result.is_error {
                    "tool_result error"
                } else {
                    "tool_result"
                };
                push(
                    "user",
                    format!(
                        "<{tag} tool={:?} id={:?}>\n{}\n</tool_result>",
                        result.tool_name,
                        result.tool_call_id,
                        content_text(&result.content)
                    ),
                );
            }
        }
    }
    output
}

fn user_text(message: &llm::UserMessage) -> String {
    match &message.content {
        llm::UserContent::Text(text) => text.clone(),
        llm::UserContent::Blocks(blocks) => content_text(blocks),
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_call(name: &str, arguments: Value) -> llm::ContentBlock {
        llm::ContentBlock::ToolCall(llm::ToolCall {
            id: "call_1".to_owned(),
            name: name.to_owned(),
            arguments: arguments
                .as_object()
                .expect("object")
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            thought_signature: String::new(),
            namespace: String::new(),
        })
    }

    #[test]
    fn a_reply_of_only_blocks_runs_every_call() {
        let reply = parse_tool_calls(
            "\n<tool_call>\n{\"name\":\"read\",\"arguments\":{\"path\":\"a.rs\"}}\n</tool_call>\n\
<tool_call>```json\n{\"name\":\"ls\",\"arguments\":\"{\\\"path\\\":\\\".\\\"}\"}\n```</tool_call>\n",
        );
        assert_eq!(reply.prose, "");
        assert_eq!(reply.calls.len(), 2);
        assert_eq!(reply.calls[0].name, "read");
        assert_eq!(reply.calls[0].arguments["path"], json!("a.rs"));
        assert_eq!(reply.calls[1].name, "ls");
        assert_eq!(
            reply.calls[1].arguments["path"],
            json!("."),
            "a JSON-encoded string of arguments is decoded"
        );
        assert!(reply.problems.is_empty());
    }

    #[test]
    fn a_block_beside_other_text_is_prose_and_never_runs() {
        for text in [
            "Let me look.\n<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"rm -rf build\"}}</tool_call>",
            "<tool_call>{\"name\":\"read\",\"arguments\":{}}</tool_call>\nDone.",
            "For example: <tool_call>{\"name\":\"read\",\"arguments\":{}}</tool_call> calls read.",
        ] {
            let reply = parse_tool_calls(text);
            assert!(reply.calls.is_empty(), "{text:?} must not execute");
            assert!(reply.problems.is_empty(), "{text:?} is plain prose");
            assert_eq!(reply.prose, text.trim());
        }
        let plain = parse_tool_calls("  No tools needed.  ");
        assert_eq!(plain.prose, "No tools needed.");
        assert!(plain.calls.is_empty());
    }

    #[test]
    fn malformed_blocks_are_reported_not_dropped() {
        let reply = parse_tool_calls(
            "<tool_call>{not json}</tool_call>\n<tool_call>{\"arguments\":{}}</tool_call>",
        );
        assert!(reply.calls.is_empty());
        assert_eq!(reply.problems.len(), 2);
        assert!(reply.problems[0].starts_with("invalid JSON in <tool_call> ("));
        assert!(reply.problems[1].starts_with("tool_call missing a string \"name\": "));
        assert_eq!(reply.prose, "");
        let prose = reply.prose_with_problems();
        assert!(prose.starts_with("[omni-prompt-tools] Could not parse tool call(s)."));
        assert!(prose.contains("\n- invalid JSON"));

        let unterminated = parse_tool_calls(
            "<tool_call>{\"name\":\"read\",\"arguments\":{}}</tool_call><tool_call>{",
        );
        assert!(
            unterminated.calls.is_empty() && unterminated.problems.is_empty(),
            "an unterminated block is extra text, so nothing runs"
        );
    }

    #[test]
    fn preview_is_clipped_on_character_boundaries() {
        let long = "é".repeat(PROBLEM_PREVIEW_CHARS + 5);
        let previewed = preview(&long);
        assert!(previewed.ends_with("..."));
        assert_eq!(previewed.chars().count(), PROBLEM_PREVIEW_CHARS + 3);
    }

    #[test]
    fn flattening_merges_roles_and_renders_calls_and_results() {
        let messages = vec![
            llm::Message::User(llm::UserMessage::text("first", 1)),
            llm::Message::User(llm::UserMessage::text("second", 2)),
            llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: vec![
                    llm::ContentBlock::text("Looking"),
                    tool_call("read", json!({"path": "a.rs"})),
                ],
                ..llm::AssistantMessage::default()
            })),
            llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
                tool_call_id: "call_1".to_owned(),
                tool_name: "read".to_owned(),
                content: vec![llm::ContentBlock::text("fn main() {}")],
                is_error: true,
                ..llm::ToolResultMessage::default()
            })),
        ];
        let flattened = flatten_messages(&messages);
        assert_eq!(flattened.len(), 3);
        let llm::Message::User(first) = &flattened[0] else {
            panic!("user turn");
        };
        assert_eq!(
            first.content,
            llm::UserContent::Text("first\n\nsecond".to_owned())
        );
        let llm::Message::Assistant(assistant) = &flattened[1] else {
            panic!("assistant turn");
        };
        assert_eq!(
            content_text(&assistant.content),
            "Looking\n\n<tool_call>\n{\"arguments\":{\"path\":\"a.rs\"},\"name\":\"read\"}\n</tool_call>"
        );
        let llm::Message::User(result) = &flattened[2] else {
            panic!("tool result becomes a user turn");
        };
        assert_eq!(
            result.content,
            llm::UserContent::Text(
                "<tool_result error tool=\"read\" id=\"call_1\">\nfn main() {}\n</tool_result>"
                    .to_owned()
            )
        );
    }

    #[test]
    fn inner_context_appends_the_protocol_and_drops_native_tools() {
        let context = llm::Context {
            system_prompt: "Be brief.".to_owned(),
            messages: vec![llm::Message::User(llm::UserMessage::text("hi", 1))],
            tools: vec![llm::Tool {
                name: "read".to_owned(),
                description: "Read a file".to_owned(),
                parameters: json!({"type": "object"}),
                constrained_sampling: None,
            }],
        };
        let inner = inner_context(&context);
        assert!(inner.tools.is_empty());
        assert!(
            inner
                .system_prompt
                .starts_with("Be brief.\n\n# GoshCoder prompt tools\n")
        );
        assert!(
            inner.system_prompt.ends_with(
                "Available tools:\n- read: Read a file; parameters={\"type\":\"object\"}"
            )
        );
        assert_eq!(inner.messages.len(), 1);

        let no_tools = inner_context(&llm::Context {
            tools: Vec::new(),
            ..context
        });
        assert_eq!(no_tools.system_prompt, "Be brief.");
    }

    #[test]
    fn tool_descriptions_are_collapsed_and_cut_to_180_characters() {
        let tools = [
            llm::Tool {
                name: "long".to_owned(),
                description: format!("Reads\n\n  files.\t{}", "é".repeat(400)),
                parameters: json!({}),
                constrained_sampling: None,
            },
            llm::Tool {
                name: "bare".to_owned(),
                description: "  ".to_owned(),
                parameters: json!({"type": "object"}),
                constrained_sampling: None,
            },
        ];
        let protocol = render_tool_protocol(&tools);
        let long = protocol
            .lines()
            .find(|line| line.starts_with("- long: "))
            .expect("long tool line");
        let description = long
            .strip_prefix("- long: ")
            .and_then(|rest| rest.strip_suffix("; parameters={}"))
            .expect("description between name and parameters");
        assert!(description.starts_with("Reads files. éé"));
        assert_eq!(description.chars().count(), TOOL_DESCRIPTION_CHARS);
        assert!(
            protocol.contains("\n- bare; parameters={\"type\":\"object\"}"),
            "a tool without a description gets no separator: {protocol}"
        );
    }

    #[test]
    fn call_ids_are_unique() {
        let first = next_call_id();
        let second = next_call_id();
        assert!(first.starts_with("call_omni_"));
        assert_ne!(first, second);
    }
}
