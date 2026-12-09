//! The user's own MCP servers, for GoshCoder's models.
//!
//! [`crate::mcp_config`] says which servers there are,
//! [`crate::mcp_client`] speaks to one, and [`crate::mcp_manager`] runs them
//! for a session. This module is what a server's tools are to a model:
//!
//! - **A name of their own.** Each is offered as `mcp__<server>__<tool>`
//!   ([`tool_name`]), which no built-in tool's name begins like, and which
//!   Planner's allow-list of planning tools therefore never holds: while a
//!   plan is made they are neither offered nor run.
//! - **Tools, and nothing more.** A tool comes with the server's
//!   description and input schema. Those, and every result
//!   ([`tool_result`]), are a third party's words: they reach a model as a
//!   tool definition and a tool result and nowhere else, never the system
//!   prompt. A server's `instructions` are not read at all.
//!
//! A coding agent GoshCoder runs is handed the same servers by the bridge
//! ([`crate::agents`]) and runs them itself.

use std::{collections::BTreeSet, sync::Arc};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    agent, aperture_mcp, llm,
    markdown::sanitize_terminal_text,
    mcp_client::{Client, Error, RemoteTool},
    mcp_config::Server,
    tools,
};

pub use crate::mcp_manager::{
    Manager, Notify, Restart, ServerView, Status, ToolSink, Waiter, startup_notices,
};

/// What the notices about the user's servers are filed under.
pub const NOTICE_KIND: &str = "MCP";
/// What every tool of a server's is named with.
pub const TOOL_PREFIX: &str = "mcp__";
/// The longest tool name every provider takes.
pub const MAX_TOOL_NAME_CHARS: usize = 64;
/// The most tools of one server that are offered.
pub const MAX_TOOLS_PER_SERVER: usize = 256;
/// The most of a tool's description that is passed on.
const MAX_DESCRIPTION_BYTES: usize = 8 << 10;
/// The most pictures one result passes on, and their size together.
pub const MAX_RESULT_IMAGES: usize = 4;
pub const MAX_RESULT_IMAGE_BYTES: usize = 4 << 20;

// ---------------------------------------------------------------------------
// Names

/// The name a server's tool is offered to a model under.
///
/// It is `mcp__<server>__<tool>` whenever that is a name every provider
/// takes (letters, digits, `_` and `-`, at most 64 of them) and can only
/// mean this server and this tool. Otherwise it is the start of that, with
/// what does not fit the grammar replaced by `_`, and eight hexadecimal
/// digits of a hash of the server's and the tool's own names: a name that
/// had to be changed, that is too long, or that could be read as another
/// server's tool never takes the place of one that could not. The same
/// server and tool always get the same name.
pub fn tool_name(server: &str, tool: &str) -> String {
    let fitted = tool
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let plain = format!("{TOOL_PREFIX}{server}__{fitted}");
    // Where the server's name ends has to be the only `__` there is, or
    // another server and tool could spell the same name.
    let joined = format!("{server}__{fitted}");
    let separators = joined
        .as_bytes()
        .windows(2)
        .filter(|pair| pair == b"__")
        .count();
    if !tool.is_empty() && fitted == tool && separators == 1 && plain.len() <= MAX_TOOL_NAME_CHARS {
        return plain;
    }
    let digest = Sha256::digest(format!("{server}\0{tool}").as_bytes());
    let mark = digest[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let kept = MAX_TOOL_NAME_CHARS - mark.len() - 1;
    // `plain` is ASCII, so bytes are characters.
    format!("{}_{mark}", &plain[..plain.len().min(kept)])
}

// ---------------------------------------------------------------------------
// Results

/// The picture types every provider takes in a tool result.
fn is_passable_image(mime_type: &str) -> bool {
    matches!(
        mime_type.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// The decoded size of base64 data.
fn decoded_bytes(data: &str) -> usize {
    let padding = data.bytes().rev().take_while(|byte| *byte == b'=').count();
    (data.len().saturating_mul(3) / 4).saturating_sub(padding.min(2))
}

/// A mime type as it may be written into a result.
fn shown_mime(item: &Value) -> String {
    let mime = item
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("unknown type");
    sanitize_terminal_text(mime).chars().take(64).collect()
}

/// Cuts text the way the other tools cut theirs: at [`tools::MAX_OUTPUT_LINES`]
/// lines or [`tools::MAX_OUTPUT_BYTES`] bytes, whichever comes first, with a
/// note of how much there was.
fn truncated(text: String) -> String {
    let lines = text.split('\n').count();
    if lines <= tools::MAX_OUTPUT_LINES && text.len() <= tools::MAX_OUTPUT_BYTES {
        return text;
    }
    let mut end = text
        .match_indices('\n')
        .nth(tools::MAX_OUTPUT_LINES - 1)
        .map_or(text.len(), |(index, _)| index)
        .min(tools::MAX_OUTPUT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n[Output truncated: showing the first {end} of {} bytes, {} of {lines} lines.]",
        &text[..end],
        text.len(),
        text[..end].split('\n').count(),
    )
}

/// Turns a server's `tools/call` result into a tool result: its text in
/// order, its pictures as pictures within [`MAX_RESULT_IMAGES`] and
/// [`MAX_RESULT_IMAGE_BYTES`], everything else said to have been there, and
/// its structured content when it sent nothing else. A result the server
/// marked as an error is the error.
pub fn tool_result(server: &str, tool: &str, result: &Value) -> Result<agent::ToolResult, String> {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    let mut image_bytes = 0_usize;
    for item in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text_of = |name: &str| item.get(name).and_then(Value::as_str).unwrap_or_default();
        match text_of("type") {
            "text" => {
                if !text_of("text").is_empty() {
                    texts.push(text_of("text").to_owned());
                }
            }
            "image" => {
                let data = text_of("data");
                let mime_type = text_of("mimeType");
                let bytes = decoded_bytes(data);
                if data.is_empty() || !is_passable_image(mime_type) {
                    texts.push(format!(
                        "[A picture ({}) that cannot be passed on was left out.]",
                        shown_mime(item)
                    ));
                } else if images.len() >= MAX_RESULT_IMAGES
                    || image_bytes.saturating_add(bytes) > MAX_RESULT_IMAGE_BYTES
                {
                    texts.push(format!(
                        "[A picture ({}, {bytes} bytes) was left out: a result carries at most {MAX_RESULT_IMAGES} pictures and {} MiB of them.]",
                        shown_mime(item),
                        MAX_RESULT_IMAGE_BYTES >> 20
                    ));
                } else {
                    image_bytes += bytes;
                    images.push(llm::ContentBlock::Image(llm::ImageContent {
                        data: data.to_owned(),
                        mime_type: mime_type.to_ascii_lowercase(),
                    }));
                }
            }
            "audio" => texts.push(format!(
                "[Audio ({}, {} bytes) was left out: a tool result carries none.]",
                shown_mime(item),
                decoded_bytes(text_of("data"))
            )),
            "resource" => {
                let resource = item.get("resource").unwrap_or(&Value::Null);
                let field = |name: &str| {
                    resource
                        .get(name)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                };
                if field("text").is_empty() {
                    texts.push(format!(
                        "[The resource {} ({}, {} bytes) is not text and was left out.]",
                        sanitize_terminal_text(field("uri")),
                        shown_mime(resource),
                        decoded_bytes(field("blob"))
                    ));
                } else {
                    texts.push(field("text").to_owned());
                }
            }
            "resource_link" => texts.push(format!(
                "[A link to the resource {} {}]",
                sanitize_terminal_text(text_of("uri")),
                sanitize_terminal_text(text_of("name"))
            )),
            other => texts.push(format!(
                "[Content of the kind {:?} was left out.]",
                sanitize_terminal_text(other)
                    .chars()
                    .take(64)
                    .collect::<String>()
            )),
        }
    }
    if texts.is_empty()
        && images.is_empty()
        && let Some(structured) = result
            .get("structuredContent")
            .filter(|structured| !structured.is_null())
    {
        texts.push(structured.to_string());
    }
    let text = truncated(texts.join("\n\n"));
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let pictures = match images.len() {
            0 => String::new(),
            1 => "\n\n[A picture that came with the error was left out.]".to_owned(),
            count => format!("\n\n[{count} pictures that came with the error were left out.]"),
        };
        return Err(if text.is_empty() {
            format!("{tool} failed without saying why.{pictures}")
        } else {
            format!("{text}{pictures}")
        });
    }
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(llm::ContentBlock::text(text));
    }
    content.extend(images);
    if content.is_empty() {
        content.push(llm::ContentBlock::text("(no output)"));
    }
    Ok(agent::ToolResult {
        content,
        details: Some(json!({"mcp": {"server": server, "tool": tool}})),
        ..agent::ToolResult::default()
    })
}

// ---------------------------------------------------------------------------
// A server's tools, as the session's

/// What a server lists, as tools of the session: the tools, the name each
/// is offered under, and what the user should hear about the ones left out.
pub(crate) fn session_tools(
    server: &Server,
    client: &Arc<Client>,
    listed: Vec<RemoteTool>,
) -> (Vec<agent::Tool>, Vec<String>, Vec<String>) {
    let mut notes = Vec::new();
    if listed.len() > MAX_TOOLS_PER_SERVER {
        notes.push(format!(
            "{} lists {} tools; the first {MAX_TOOLS_PER_SERVER} are offered.",
            server.name,
            listed.len()
        ));
    }
    let mut names = BTreeSet::new();
    let mut heavy = 0_usize;
    let mut made = Vec::new();
    let mut offered = Vec::new();
    for remote in listed.into_iter().take(MAX_TOOLS_PER_SERVER) {
        let name = tool_name(&server.name, &remote.name);
        if !names.insert(name.clone()) {
            continue;
        }
        let parameters = aperture_mcp::coerce_input_schema(&remote.input_schema);
        if serde_json::to_vec(&parameters).map_or(usize::MAX, |encoded| encoded.len())
            > aperture_mcp::MAX_INPUT_SCHEMA_BYTES
        {
            heavy += 1;
            continue;
        }
        let description = match remote.description.trim() {
            "" => format!(
                "The tool {} of the MCP server {}.",
                sanitize_terminal_text(&remote.name),
                server.name
            ),
            given if given.len() > MAX_DESCRIPTION_BYTES => {
                let mut end = MAX_DESCRIPTION_BYTES;
                while !given.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}…", &given[..end])
            }
            given => given.to_owned(),
        };
        let calls = Arc::clone(client);
        let original = remote.name.clone();
        let from = server.name.clone();
        let allowed = server.call_timeout;
        made.push(agent::Tool::new(
            name.clone(),
            name.clone(),
            description,
            parameters,
            move |cancellation, _, arguments, _| {
                if !calls.alive() {
                    return Err(format!(
                        "The MCP server {from} is not running, so {original} was not called. The user can start it again with /mcp reconnect {from}."
                    ));
                }
                let arguments = arguments.into_iter().collect::<Map<_, _>>();
                match calls.call_tool(&original, arguments, allowed, &cancellation) {
                    Ok(result) => tool_result(&from, &original, &result),
                    Err(Error::Cancelled) => Err("The call was cancelled.".to_owned()),
                    Err(error @ (Error::Timeout { .. } | Error::Closed(_))) => Err(format!(
                        "The MCP server {from} did not finish {original}: {error}. What the call had done by then is not known."
                    )),
                    Err(error) => Err(format!(
                        "The MCP server {from} did not run {original}: {error}."
                    )),
                }
            },
        ));
        offered.push(name);
    }
    if heavy > 0 {
        notes.push(format!(
            "{}: {heavy} tool{} left out, whose input schema is larger than {} KiB.",
            server.name,
            if heavy == 1 { " was" } else { "s were" },
            aperture_mcp::MAX_INPUT_SCHEMA_BYTES >> 10
        ));
    }
    (made, offered, notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of a tool result.
    fn text(result: &agent::ToolResult) -> String {
        crate::mcp_manager::test_support::text(result)
    }

    #[test]
    fn a_tool_is_named_for_its_server_and_changed_only_when_it_must_be() {
        // A name that already fits is left alone.
        assert_eq!(tool_name("files", "read_file"), "mcp__files__read_file");
        assert_eq!(
            tool_name("git-hub", "list-issues"),
            "mcp__git-hub__list-issues"
        );
        // One that does not fit is fitted, and marked so that it cannot
        // take the place of a name that did.
        let dotted = tool_name("files", "read.file");
        assert!(dotted.starts_with("mcp__files__read_file_"), "{dotted}");
        assert_eq!(dotted.len(), "mcp__files__read_file_".len() + 8);
        assert_ne!(dotted, tool_name("files", "read/file"));
        assert_ne!(dotted, tool_name("files", "read_file"));
        // A name that could be another server's tool is marked too.
        let inner = tool_name("a", "b__c");
        let outer = tool_name("a__b", "c");
        assert!(inner.starts_with("mcp__a__b__c_") && outer.starts_with("mcp__a__b__c_"));
        assert_ne!(inner, outer);
        assert_ne!(tool_name("a_", "b"), tool_name("a", "_b"));
        // Too long: cut to what every provider takes, and still distinct.
        let long = tool_name("files", &"x".repeat(80));
        let longer = tool_name("files", &"x".repeat(81));
        assert_eq!(long.len(), MAX_TOOL_NAME_CHARS);
        assert_ne!(long, longer);
        let crowded = tool_name(&"s".repeat(64), "tool");
        assert_eq!(crowded.len(), MAX_TOOL_NAME_CHARS);
        assert_ne!(crowded, tool_name(&"s".repeat(64), "other"));
        // Always the same name for the same server and tool, and always
        // one a provider takes.
        for (server, tool) in [
            ("files", "read_file"),
            ("files", "read.file"),
            ("a", "b__c"),
            ("files", ""),
            ("files", "名前 with spaces"),
            ("s", &"y".repeat(200)),
        ] {
            let name = tool_name(server, tool);
            assert_eq!(name, tool_name(server, tool));
            assert!(name.starts_with(TOOL_PREFIX), "{name}");
            assert!(name.len() <= MAX_TOOL_NAME_CHARS, "{name}");
            assert!(
                name.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'),
                "{name}"
            );
        }
    }

    #[test]
    fn a_result_is_its_text_and_its_pictures_and_says_what_it_left_out() {
        let picture =
            |mime: &str, data: &str| json!({"type": "image", "data": data, "mimeType": mime});
        let result = tool_result(
            "files",
            "look",
            &json!({"content": [
                {"type": "text", "text": "first"},
                picture("image/png", "aGVsbG8="),
                {"type": "text", "text": "second"},
                picture("image/svg+xml", "PHN2Zz4="),
                {"type": "audio", "data": "AAAA", "mimeType": "audio/wav"},
                {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "inside a.txt"}},
                {"type": "resource", "resource": {"uri": "file:///b.bin", "blob": "AAAAAAAA", "mimeType": "application/octet-stream"}},
                {"type": "resource_link", "uri": "file:///c.txt", "name": "c"},
                {"type": "hologram"},
            ]}),
        )
        .expect("a result");
        let said = text(&result);
        assert!(said.starts_with("first\n\nsecond\n\n"), "{said}");
        assert!(said.contains("A picture (image/svg+xml) that cannot be passed on"));
        assert!(said.contains("Audio (audio/wav, 3 bytes) was left out"));
        assert!(said.contains("inside a.txt"));
        assert!(said.contains("file:///b.bin (application/octet-stream, 6 bytes) is not text"));
        assert!(said.contains("A link to the resource file:///c.txt c"));
        assert!(said.contains("\"hologram\""));
        // The one picture a provider takes is passed on as a picture.
        let pictures = result
            .content
            .iter()
            .filter_map(|block| match block {
                llm::ContentBlock::Image(image) => Some(image),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].mime_type, "image/png");
        assert_eq!(pictures[0].data, "aGVsbG8=");
        assert_eq!(
            result.details,
            Some(json!({"mcp": {"server": "files", "tool": "look"}}))
        );

        // No more pictures than a result carries, and no more of them.
        let many = (0..MAX_RESULT_IMAGES + 2)
            .map(|_| picture("image/jpeg", "aGVsbG8="))
            .collect::<Vec<_>>();
        let result = tool_result("files", "look", &json!({"content": many})).expect("a result");
        let kept = result
            .content
            .iter()
            .filter(|block| matches!(block, llm::ContentBlock::Image(_)))
            .count();
        assert_eq!(kept, MAX_RESULT_IMAGES);
        assert_eq!(text(&result).matches("was left out").count(), 2);
        let heavy = picture("image/png", &"A".repeat(MAX_RESULT_IMAGE_BYTES * 4 / 3 + 8));
        let result = tool_result("files", "look", &json!({"content": [heavy]})).expect("a result");
        assert!(
            result
                .content
                .iter()
                .all(|block| !matches!(block, llm::ContentBlock::Image(_)))
        );

        // Nothing but structured content: that is the text.
        let result = tool_result(
            "files",
            "count",
            &json!({"content": [], "structuredContent": {"n": 3}}),
        )
        .expect("a result");
        assert_eq!(text(&result), "{\"n\":3}");
        // Nothing at all.
        assert_eq!(
            text(&tool_result("files", "quiet", &json!({})).expect("a result")),
            "(no output)"
        );

        // A result the server marked as an error is the error.
        assert_eq!(
            tool_result(
                "files",
                "write",
                &json!({"isError": true, "content": [{"type": "text", "text": "disk full"}]})
            )
            .expect_err("an error"),
            "disk full"
        );
        assert!(
            tool_result("files", "write", &json!({"isError": true}))
                .expect_err("an error")
                .contains("write failed without saying why")
        );
    }

    #[test]
    fn long_text_is_cut_the_way_other_tools_cut_theirs() {
        let long = "x".repeat(tools::MAX_OUTPUT_BYTES + 100);
        let result = tool_result(
            "s",
            "t",
            &json!({"content": [{"type": "text", "text": long}]}),
        )
        .expect("a result");
        let said = text(&result);
        assert!(said.len() < tools::MAX_OUTPUT_BYTES + 200);
        assert!(said.contains(&format!(
            "[Output truncated: showing the first {} of {} bytes",
            tools::MAX_OUTPUT_BYTES,
            tools::MAX_OUTPUT_BYTES + 100
        )));
        let many = "line\n".repeat(tools::MAX_OUTPUT_LINES + 50);
        let said = text(
            &tool_result(
                "s",
                "t",
                &json!({"content": [{"type": "text", "text": many}]}),
            )
            .expect("a result"),
        );
        assert!(said.contains(&format!(
            "{} of {} lines",
            tools::MAX_OUTPUT_LINES,
            tools::MAX_OUTPUT_LINES + 51
        )));
        // Never in the middle of a character.
        let wide = "é".repeat(tools::MAX_OUTPUT_BYTES);
        assert!(
            tool_result(
                "s",
                "t",
                &json!({"content": [{"type": "text", "text": wide}]})
            )
            .is_ok()
        );
        let short = "three\nshort\nlines";
        assert_eq!(truncated(short.to_owned()), short);
    }
}
