//! Transcript: the messages of a request rendered as the first user line
//! for the CLI.
//!
//! `claude --print --input-format stream-json` consumes the first user
//! event of its stdin, so flat mode collapses the whole conversation into
//! one user message, and the first turn of a live session uses the same
//! line. The rendering is the native one of today: previous turns become
//! USER/ASSISTANT lines, tool calls and results become TOOL CALL and
//! TOOL RESULT entries, and the current user message is framed as such.
//! A request without tools gets no trailer (decision D8): the trailer of
//! today names a protocol that does not exist in v2.
//!
//! Rust concept: iterators and closures. Every rendering step is a small
//! function combined through `iter().filter_map()` and `collect()`; the
//! history and the current message are one slice split and one `Option`,
//! and the pieces are joined once at the end.

use serde_json::{Value, json};

use crate::anthropic::{Message, python_json};

/// The trailer after the current user message, when the request has tools:
/// the text of today, byte for byte.
pub const TRAILER: &str = "Reply to the current user message. If you need any information from the client's machine, call one of the available tools - the result is delivered to you next turn as a TOOL RESULT entry. Never invent or assume a result you have not received.";

/// Render one `content` value as plain text: a string stays, an array of
/// blocks renders block by block, anything else falls back to its JSON.
/// Empty parts are left out and the rest is joined with one newline.
///
/// * `content` - the raw `content` field of a message.
pub fn flatten_content(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(render_block)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        other => python_json(other),
    }
}

/// Render one content block as a transcript piece. `None` leaves the block
/// out: a block without a string `type` cannot be rendered.
fn render_block(block: &Value) -> Option<String> {
    let kind = block.get("type").and_then(Value::as_str)?;
    match kind {
        "text" => Some(
            block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        "tool_use" => {
            // The payload in the Python wire format, as today: the model
            // has seen TOOL CALL entries in this exact shape.
            let payload = json!({
                "name": block.get("name"),
                "input": block.get("input").cloned().unwrap_or_else(|| json!({})),
            });
            Some(format!("TOOL CALL {}", python_json(&payload)))
        }
        "tool_result" => Some(format!("TOOL RESULT: {}", result_text(block))),
        "image" => Some("[image omitted]".to_string()),
        // Any other block rides as its JSON, as today.
        _ => Some(python_json(block)),
    }
}

/// The text of a `tool_result` block: a string stays, an array joins the
/// text of its items with one newline, and everything else falls back to
/// its JSON.
fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                Value::Object(map) => map
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                other => python_json(other),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => python_json(other),
    }
}

/// The role of a message for a history line: the stored role, or `user`
/// when absent. The request type stores an absent role as the empty
/// string, and today's proxy counts a message without a role as a user
/// message in the history lines. The check of the current message is
/// strict instead; see `first_user_line`.
fn message_role(message: &Message) -> &str {
    if message.role.is_empty() {
        "user"
    } else {
        &message.role
    }
}

/// One history line: `USER: <text>` or `ASSISTANT: <text>`. Messages with
/// another role are left out, and a blank text is left out.
fn history_line(message: &Message) -> Option<String> {
    let role = message_role(message);
    if role != "user" && role != "assistant" {
        return None;
    }
    let text = flatten_content(&message.content);
    if text.trim().is_empty() {
        return None;
    }
    let prefix = if role == "user" { "USER" } else { "ASSISTANT" };
    Some(format!("{prefix}: {text}"))
}

/// Render the messages of a request as the first user line for the CLI:
/// one JSON object (`{"type":"user","message":...}`) and one newline. When
/// the last message has the role `user`, it is the current message and the
/// others are the history; the check is strict, as the Python proxy. The
/// trailer follows only when the request has tools (decision D8). An empty
/// role still counts as a user message in the history lines, because the
/// `Message` type cannot tell an absent role from an empty one.
///
/// * `messages` - the parsed messages of the request. They arrive as the
///   request type holds them, so the route never serializes and parses the
///   body a second time.
/// * `has_tools` - whether the request carries tool definitions.
pub fn first_user_line(messages: &[Message], has_tools: bool) -> String {
    // The last user message is the current request; everything before is
    // history. The check of the current message is strict —
    // `last.role == "user"` — because the Python proxy compares the stored
    // role exactly here (`history[-1].get("role") == "user"`) and defaults
    // to `user` only in the history loop. The let-chain runs the role
    // check only when a last message exists, and names it `last` for the
    // branch below.
    let mut history = messages;
    let mut current: Option<&Message> = None;
    if let Some(last) = messages.last()
        && last.role == "user"
    {
        current = Some(last);
        history = &messages[..messages.len() - 1];
    }

    let mut pieces: Vec<String> = Vec::new();
    let transcript_lines: Vec<String> = history.iter().filter_map(history_line).collect();
    if !transcript_lines.is_empty() {
        pieces.push("=== Previous conversation ===".to_string());
        pieces.extend(transcript_lines);
        // The trailing newline of the end frame makes the empty line that
        // separates the frames, exactly as today.
        pieces.push("=== End previous conversation ===\n".to_string());
    }
    match current {
        Some(message) => {
            pieces.push("=== Current user message ===".to_string());
            pieces.push(flatten_content(&message.content));
            pieces.push("=== End current user message ===".to_string());
            pieces.push(String::new());
            if has_tools {
                pieces.push(TRAILER.to_string());
            }
        }
        // No history and no current message: the extreme edge case of
        // today, kept as the same text.
        None if pieces.is_empty() => pieces.push("(no message)".to_string()),
        None => {}
    }

    let event = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{ "type": "text", "text": pieces.join("\n") }]
        }
    });
    let line = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_string());
    format!("{line}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `Message` of the request type, from a role and a content value.
    fn message(role: &str, content: Value) -> Message {
        Message {
            role: role.to_string(),
            content,
        }
    }

    #[test]
    fn native_renders_tool_call_and_result() {
        // The inputs of `NativeTranscriptRendering.test_native_renders_tool_call_and_result`.
        let content = json!([
            {"type": "text", "text": "checking"},
            {"type": "tool_use", "id": "t1", "name": "read",
             "input": {"path": "/etc/hostname"}},
            {"type": "tool_result", "tool_use_id": "t1", "content": "laptop-3-1"}
        ]);
        let native = flatten_content(&content);
        assert!(native.contains("TOOL CALL"), "native: {native}");
        assert!(native.contains(r#""name": "read""#), "native: {native}");
        assert!(
            native.contains("TOOL RESULT: laptop-3-1"),
            "native: {native}"
        );
        // No tag of the dropped protocol appears anywhere.
        assert!(!native.contains("<proxy_tool_call>"), "native: {native}");
        assert!(!native.contains("proxy_tool_result"), "native: {native}");
    }

    #[test]
    fn native_trailer() {
        // The inputs of `NativeTranscriptRendering.test_native_trailer`,
        // with tools: the trailer names the TOOL RESULT entry.
        let messages = vec![message("user", json!("go"))];
        let line = first_user_line(&messages, true);
        assert!(line.contains("TOOL RESULT entry"), "line: {line}");
        assert!(!line.contains("<proxy_tool_call>"), "line: {line}");
    }

    #[test]
    fn no_tools_no_trailer() {
        // Decision D8: a request without tools gets no trailer.
        let messages = vec![message("user", json!("go"))];
        let line = first_user_line(&messages, false);
        assert!(!line.contains("TOOL RESULT entry"), "line: {line}");
        // The frame of the current message is still there.
        assert!(
            line.contains("=== Current user message ==="),
            "line: {line}"
        );
    }

    #[test]
    fn history_lines_and_frames() {
        // The roles of the history render as USER/ASSISTANT lines; another
        // role and a blank text are left out; a tool_result list joins its
        // texts with a newline; an image is omitted.
        let messages = vec![
            message("user", json!("read /etc/hostname")),
            message(
                "assistant",
                json!([
                    {"type": "text", "text": "checking"},
                    {"type": "tool_use", "id": "t1", "name": "read",
                     "input": {"path": "/etc/hostname"}}
                ]),
            ),
            message("system", json!("not rendered")),
            message(
                "user",
                json!([
                    {"type": "tool_result", "tool_use_id": "t1",
                     "content": [{"type": "text", "text": "laptop-3-1"}]},
                    {"type": "image", "source": {}}
                ]),
            ),
            message("user", json!([{"type": "text", "text": "now summarize"}])),
        ];
        let line = first_user_line(&messages, true);
        let text = extract_text(&line);
        assert!(text.contains("USER: read /etc/hostname\n"), "text: {text}");
        assert!(
            text.contains("ASSISTANT: checking\nTOOL CALL "),
            "text: {text}"
        );
        assert!(!text.contains("not rendered"), "text: {text}");
        assert!(text.contains("TOOL RESULT: laptop-3-1"), "text: {text}");
        assert!(text.contains("[image omitted]"), "text: {text}");
        // The current message is the last one, after the frame.
        assert!(
            text.contains("=== Current user message ===\nnow summarize"),
            "text: {text}"
        );
    }

    #[test]
    fn absent_role_counts_as_user() {
        // The request type stores an absent role as the empty string; the
        // history line counts it as a user message, as today.
        let messages = vec![
            message("", json!("still renders")),
            message("user", json!("go")),
        ];
        let line = first_user_line(&messages, false);
        let text = extract_text(&line);
        assert!(text.contains("USER: still renders"), "text: {text}");
    }

    #[test]
    fn roleless_last_message_is_history() {
        // The Python proxy is strict for the current message
        // (`history[-1].get("role") == "user"`): a last message without a
        // role is history, not the current request.
        let messages = vec![message("", json!("no role"))];
        let line = first_user_line(&messages, false);
        let text = extract_text(&line);
        assert!(
            text.contains("=== Previous conversation ==="),
            "text: {text}"
        );
        assert!(text.contains("USER: no role"), "text: {text}");
        assert!(
            !text.contains("=== Current user message ==="),
            "text: {text}"
        );
    }

    #[test]
    fn first_user_line_matches_the_contract_example() {
        // The example of 01-01-contracts.example.md, byte for byte: two
        // history messages and a current message with a tool result and a
        // text, with tools.
        let messages = vec![
            message("user", json!("read /etc/hostname")),
            message(
                "assistant",
                json!([
                    {"type": "text", "text": "I'll check."},
                    {"type": "tool_use", "id": "toolu_1", "name": "read",
                     "input": {"path": "/etc/hostname"}}
                ]),
            ),
            message(
                "user",
                json!([
                    {"type": "tool_result", "tool_use_id": "toolu_1",
                     "content": "laptop-3-1"},
                    {"type": "text", "text": "now summarize"}
                ]),
            ),
        ];
        let expected = concat!(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"=== Previous conversation ===\n"#,
            r#"USER: read /etc/hostname\n"#,
            r#"ASSISTANT: I'll check.\n"#,
            r#"TOOL CALL {\"name\": \"read\", \"input\": {\"path\": \"/etc/hostname\"}}\n"#,
            r#"=== End previous conversation ===\n\n"#,
            r#"=== Current user message ===\n"#,
            r#"TOOL RESULT: laptop-3-1\n"#,
            r#"now summarize\n"#,
            r#"=== End current user message ===\n\n"#,
            r#"Reply to the current user message. If you need any information from the client's machine, call one of the available tools - the result is delivered to you next turn as a TOOL RESULT entry. Never invent or assume a result you have not received."}]}}"#,
        );
        let line = first_user_line(&messages, true);
        assert_eq!(line, format!("{expected}\n"));
    }

    #[test]
    fn empty_messages_render_the_placeholder() {
        // No history and no current message: the text of today.
        let line = first_user_line(&[], false);
        assert!(line.contains("(no message)"), "line: {line}");
        assert!(line.ends_with("}\n"));
    }

    /// The transcript text inside the JSON line, for readable assertions.
    fn extract_text(line: &str) -> String {
        let event: Value =
            serde_json::from_str(line.trim_end()).expect("the line is one JSON object");
        event["message"]["content"][0]["text"]
            .as_str()
            .expect("a text block")
            .to_string()
    }
}
