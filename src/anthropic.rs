//! Anthropic types: the request of `/v1/messages`, the system prompt, the
//! empty-reply check, the synthetic SSE stream and the model list.
//!
//! The request type reads only the fields of the contract; serde ignores
//! every other field (`max_tokens`, `tool_choice`, unknown fields), because
//! the CLI decides those values. The two tool instruction texts are the
//! verbatim texts of 01-01-contracts.example.md.
//!
//! Rust concept: serde derive and iterators. `#[derive(Deserialize)]` makes
//! a struct read itself from JSON; the rendering functions walk the content
//! array with iterators and closures instead of index loops.

use serde::{Deserialize, Serialize};
use serde_json::ser::Formatter;
use serde_json::{Map, Value, json};
use std::io;
use uuid::Uuid;

/// The model aliases the proxy serves, in the order of the list.
pub const MODEL_ALIASES: [&str; 3] = ["opus", "sonnet", "haiku"];

/// The `created_at` of the model list entries.
pub const MODEL_CREATED_AT: &str = "2026-01-01T00:00:00Z";

/// The tool instruction block of flat mode, verbatim text of today: the
/// result arrives as a TOOL RESULT entry in the transcript.
///
/// Rust concept: `concat!` glues the string literals below at compile time
/// into one `&str`. The text stays line-shaped in the source — the shape it
/// must keep byte for byte — and the binary still holds one constant.
pub const FLAT_TOOL_INSTRUCTIONS: &str = concat!(
    "## Tool use\n",
    "\n",
    "The tools available in this session are provided and executed by the client\n",
    "that started it - they run on the client's machine, not locally. When you\n",
    "call one, the session pauses and the result is delivered to you in your next\n",
    "turn as a TOOL RESULT entry in the transcript; you cannot know it before\n",
    "then.\n",
    "\n",
    "Earlier TOOL CALL entries in the transcript are your own previous calls, and\n",
    "their TOOL RESULT entries are what the client actually returned. Never\n",
    "simulate, guess or narrate a result you have not received in that form - if\n",
    "you have not received it, call the tool, or say so.",
);

/// The tool instruction block of live mode (decision D8 of the plan): the
/// result arrives directly, not as a transcript entry.
pub const LIVE_TOOL_INSTRUCTIONS: &str = concat!(
    "## Tool use\n",
    "\n",
    "The tools available in this session are provided and executed by the client\n",
    "that started it - they run on the client's machine, not locally. When you\n",
    "call one, the session pauses until the client returns the result; you cannot\n",
    "know it before then.\n",
    "\n",
    "The tool results you receive are what the client actually returned. Never\n",
    "simulate, guess or narrate a result you have not received - if you have not\n",
    "received it, call the tool, or say so.",
);

/// The request of `/v1/messages`. Unknown fields are ignored by serde, so
/// the proxy reads the five fields of the contract and nothing else.
#[derive(Debug, Deserialize)]
pub struct MessagesRequest {
    /// The model alias of the request. An absent or empty value gives the
    /// default model; see `model_or`.
    #[serde(default)]
    pub model: Option<String>,
    /// A string, or an array of text blocks. Normalized by `normalize_system`.
    #[serde(default)]
    pub system: Option<Value>,
    /// The messages of the conversation. An empty array is a 400 in the
    /// routes, which check the order of the contract.
    #[serde(default)]
    pub messages: Vec<Message>,
    /// The tool definitions. Only `name`, `description` and `input_schema`
    /// are read.
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// `stream: true` requests an SSE response. An absent value is `false`.
    #[serde(default)]
    pub stream: bool,
}

impl MessagesRequest {
    /// The model of the request, or `default` when the value is absent or
    /// empty.
    ///
    /// * `default` - the value of `PROXY_DEFAULT_MODEL`.
    pub fn model_or<'a>(&'a self, default: &'a str) -> &'a str {
        match self.model.as_deref() {
            Some(model) if !model.is_empty() => model,
            _ => default,
        }
    }
}

/// One message of the conversation. The `content` stays a raw JSON value:
/// a string and an array of blocks are both valid, and every block kind of
/// the caller passes through untouched.
#[derive(Debug, Deserialize)]
pub struct Message {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: Value,
}

/// One entry of the `tools` array. The proxy reads the three fields of the
/// contract; the rest of the definition belongs to the caller.
#[derive(Debug, Deserialize)]
pub struct ToolDefinition {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Value,
}

/// JSON with the separators of Python's `json.dumps` defaults: `", "` between
/// items and `": "` after keys, no spaces around braces. The transcript line
/// and the SSE payloads of today carry this shape; v2 keeps the bytes
/// identical, so the CLI's parser and the clients see the same text.
///
/// Compared with Python's `json.dumps(value, ensure_ascii=False)`, the
/// output is identical for strings and their escapes, for Unicode, for
/// nesting, for integers within 64 bits, and for floats in plain notation.
/// It differs for floats below 1e-4 (Python writes `1e-05`, serde_json
/// writes `0.00001`), for integers beyond 64 bits, and for a float with
/// more digits than the parser keeps (serde_json's `float_roundtrip`
/// feature is off, and the manifest stays as it is). Tool inputs are JSON
/// that the model writes, so such shapes can occur in them — the parsed
/// value stays the same, only the spelling differs from Python's.
#[derive(Debug, Default)]
struct PythonSpacing;

impl Formatter for PythonSpacing {
    // `Formatter` is serde_json's hook for the wire shape: every method
    // below overrides one piece of the default (compact) shape, and every
    // method it does not override keeps its default body from the trait.
    // `W: ?Sized + io::Write` means: the writer is any type that implements
    // `io::Write`, including unsized ones. `?Sized` only relaxes Rust's
    // default rule that a type parameter must have a size known at compile
    // time — serde_json calls the methods through a reference, so an
    // unsized writer is fine.
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }
}

/// Serialize a JSON value with the separators of Python's `json.dumps`
/// defaults (see `PythonSpacing`).
///
/// * `value` - the value to render.
pub fn python_json(value: &Value) -> String {
    let mut buffer = Vec::new();
    let mut serializer = serde_json::ser::Serializer::with_formatter(&mut buffer, PythonSpacing);
    // Value serialization into memory cannot fail; the fallback keeps the
    // caller free of an error path that does not exist.
    if value.serialize(&mut serializer).is_err() {
        return String::new();
    }
    String::from_utf8(buffer).unwrap_or_default()
}

/// Normalize the `system` field of a request to one string.
///
/// * `system` - the raw field: absent, a string, or an array. In an array,
///   the `text` of `text` blocks and plain strings are joined with two
///   newlines; other blocks and empty parts are left out.
pub fn normalize_system(system: Option<&Value>) -> String {
    match system {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| match block {
                Value::String(text) => Some(text.as_str()),
                Value::Object(map) if is_text_block(map) => map.get("text").and_then(Value::as_str),
                _ => None,
            })
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        // Absent, null, or a form the contract does not define: no system
        // prompt. The CLI then runs with its base prompt only.
        _ => String::new(),
    }
}

/// True when the object is a `text` content block.
fn is_text_block(map: &Map<String, Value>) -> bool {
    map.get("type").and_then(Value::as_str) == Some("text")
}

/// Append the tool instruction block to a normalized system prompt: with a
/// system prompt, the block is appended with two newlines and the result is
/// stripped (Python's `.strip()`); without one, the block is the system
/// prompt.
///
/// * `system` - the normalized system prompt (may be empty).
/// * `tool_block` - `FLAT_TOOL_INSTRUCTIONS` or `LIVE_TOOL_INSTRUCTIONS`.
pub fn compose_system(system: &str, tool_block: &str) -> String {
    if system.is_empty() {
        tool_block.to_string()
    } else {
        // Python strips the composed string, so whitespace that surrounds
        // the parts does not reach the CLI.
        format!("{system}\n\n{tool_block}").trim().to_string()
    }
}

/// True when the content carries a `tool_use` block.
///
/// * `content` - the content array of a message.
pub fn has_tool_use(content: &[Value]) -> bool {
    content
        .iter()
        .any(|block| block_type(block) == Some("tool_use"))
}

/// The `type` of a content block, as a string, when the block is an object
/// with a string `type`.
fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

/// True when a reply is empty: no `tool_use` block and no non-blank `text`
/// block. The shape of a generation that died mid-flight; a legitimate reply
/// always has one or the other, which makes the empty shape safe to retry.
///
/// * `content` - the content array of the assistant message. A missing or
///   null content arrives as an empty slice.
pub fn is_empty_reply(content: &[Value]) -> bool {
    !content.iter().any(|block| {
        block_type(block) == Some("tool_use")
            || (block_type(block) == Some("text")
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty()))
    })
}

/// Fill the `stop_reason` of a collected message in place, as the contract
/// fixes: a `tool_use` block in the content sets `tool_use`, whatever the
/// old value was. Without a `tool_use` block, a null, empty, or absent
/// value becomes `end_turn`, and an existing value stays — the Python
/// proxy treats every falsy value as absent, and an empty string is falsy.
/// The CLI sends null; clients fail on null with "unknown finish reason".
///
/// * `message` - the assistant message, as the CLI wrote it.
pub fn fill_stop_reason(message: &mut Value) {
    let has_calls = message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|content| has_tool_use(content));
    let reason = if has_calls {
        "tool_use".to_string()
    } else {
        // Without tool calls the CLI's own value stays when there is one;
        // null, empty, and absent become `end_turn`. The reason is copied
        // out first: the fix below borrows the message mutably, and Rust
        // does not allow the two borrows at once.
        match message.get("stop_reason").and_then(Value::as_str) {
            Some(reason) if !reason.is_empty() => reason.to_string(),
            _ => "end_turn".to_string(),
        }
    };
    if let Some(object) = message.as_object_mut() {
        object.insert("stop_reason".to_string(), json!(reason));
    }
}

/// One SSE event as the wire format: `event: <name>\ndata: <json>\n\n`.
fn sse_event(name: &str, payload: &Value) -> String {
    let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    format!("event: {name}\ndata: {data}\n\n")
}

/// The synthetic SSE stream of a collected message, as the contract's
/// example shows: `message_start`, three events per emitted content block,
/// `message_delta`, `message_stop`. Only `text` and `tool_use` blocks are
/// emitted (the behavior of today); other block types are left out of the
/// stream. The `index` of a block is its position in the content array.
///
/// * `message` - the collected assistant message with `id`, `model`,
///   `content` and `usage`. A missing `id` gets `msg_` plus 24 hex
///   characters of a fresh UUID; the stop reason of `message_delta`
///   follows the rule of `fill_stop_reason`, so the caller does not have
///   to fill it first.
pub fn synthetic_sse(message: &Value) -> Vec<String> {
    let mut events = Vec::new();
    let content = message
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let usage = message.get("usage").cloned().unwrap_or_else(|| json!({}));
    let message_id = match message.get("id").and_then(Value::as_str) {
        Some(id) => id.to_string(),
        // The Python proxy names a message without id the same way: `msg_`
        // plus 24 hex characters of a fresh UUID.
        None => {
            let hex = Uuid::new_v4().simple().to_string();
            format!("msg_{}", &hex[..24])
        }
    };
    let model = message
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    events.push(sse_event(
        "message_start",
        &json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": usage.clone(),
            }
        }),
    ));

    for (index, block) in content.iter().enumerate() {
        match block_type(block) {
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                events.push(sse_event(
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": { "type": "text", "text": "" }
                    }),
                ));
                events.push(sse_event(
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "text_delta", "text": text }
                    }),
                ));
                events.push(sse_event(
                    "content_block_stop",
                    &json!({ "type": "content_block_stop", "index": index }),
                ));
            }
            Some("tool_use") => {
                let tool_id = block.get("id").and_then(Value::as_str).unwrap_or("");
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                // The input rides as one `partial_json` chunk in the Python
                // wire format, so the client re-parses the bytes of today.
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                events.push(sse_event(
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": {
                            "type": "tool_use",
                            "id": tool_id,
                            "name": name,
                            "input": {}
                        }
                    }),
                ));
                events.push(sse_event(
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": {
                            "type": "input_json_delta",
                            "partial_json": python_json(&input)
                        }
                    }),
                ));
                events.push(sse_event(
                    "content_block_stop",
                    &json!({ "type": "content_block_stop", "index": index }),
                ));
            }
            // Other block types (for example `thinking`) stay out of the
            // stream; they remain in the JSON body.
            _ => {}
        }
    }

    // The stop reason follows the rule of `fill_stop_reason`: a tool_use
    // block wins over any stored value; without one, the stored value
    // stays and null or absent become `end_turn`.
    let stop_reason = if has_tool_use(&content) {
        "tool_use"
    } else {
        message
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
    };
    events.push(sse_event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
            "usage": usage
        }),
    ));
    events.push(sse_event(
        "message_stop",
        &json!({ "type": "message_stop" }),
    ));
    events
}

/// The body of `GET /v1/models`: the three aliases, `has_more` false,
/// `first_id` and `last_id`.
pub fn models_list() -> Value {
    json!({
        "data": MODEL_ALIASES
            .iter()
            .map(|id| model_entry(id))
            .collect::<Vec<_>>(),
        "has_more": false,
        "first_id": MODEL_ALIASES[0],
        "last_id": MODEL_ALIASES[MODEL_ALIASES.len() - 1],
    })
}

/// The body of `GET /v1/models/{model_id}`: the path parameter as the id.
///
/// * `model_id` - the model id of the path.
pub fn model_one(model_id: &str) -> Value {
    model_entry(model_id)
}

/// One entry of the model list.
fn model_entry(id: &str) -> Value {
    json!({
        "id": id,
        "type": "model",
        "display_name": id,
        "created_at": MODEL_CREATED_AT,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_json_uses_python_separators() {
        // The byte shape of today: ", " between items, ": " after keys,
        // no spaces around braces.
        let value = json!({"name": "read", "input": {"path": "/etc/hostname"}});
        assert_eq!(
            python_json(&value),
            r#"{"name": "read", "input": {"path": "/etc/hostname"}}"#
        );
        assert_eq!(python_json(&json!({})), "{}");
        assert_eq!(python_json(&json!(["a", 1])), r#"["a", 1]"#);
    }

    #[test]
    fn is_empty_reply_accepts_empty_shapes() {
        // The same inputs as `IsEmptyReply.test_empty_shapes` of today.
        assert!(is_empty_reply(&[]));
        assert!(is_empty_reply(&[
            json!({"type": "thinking", "thinking": "hmm"})
        ]));
        assert!(is_empty_reply(&[json!({"type": "text", "text": "   "})]));
    }

    #[test]
    fn is_empty_reply_rejects_text_and_tool_use() {
        // The same inputs as `IsEmptyReply.test_non_empty_shapes`.
        assert!(!is_empty_reply(&[
            json!({"type": "text", "text": "verdict"})
        ]));
        assert!(!is_empty_reply(&[json!({
            "type": "tool_use", "id": "x", "name": "read", "input": {}
        })]));
        // One empty text block plus a tool call is not empty.
        assert!(!is_empty_reply(&[
            json!({"type": "text", "text": ""}),
            json!({"type": "tool_use", "id": "x", "name": "bash", "input": {}}),
        ]));
    }

    #[test]
    fn normalize_system_string_and_blocks() {
        // A string stays.
        assert_eq!(
            normalize_system(Some(&json!("You are terse."))),
            "You are terse."
        );
        // An array: text blocks and plain strings join with two newlines;
        // other blocks and empty parts are left out.
        assert_eq!(
            normalize_system(Some(&json!([
                {"type": "text", "text": "You are terse."},
                "Answer in German.",
                {"type": "text", "text": ""},
                {"type": "image", "source": {}}
            ]))),
            "You are terse.\n\nAnswer in German."
        );
        // Absent, null and unknown forms give no system prompt.
        assert_eq!(normalize_system(None), "");
        assert_eq!(normalize_system(Some(&Value::Null)), "");
        assert_eq!(normalize_system(Some(&json!(5))), "");
    }

    #[test]
    fn compose_system_appends_the_tool_block() {
        // With a system prompt: the block is appended with two newlines.
        assert_eq!(
            compose_system("You are terse.", "## Tool use"),
            "You are terse.\n\n## Tool use"
        );
        // Without one: the block is the system prompt.
        assert_eq!(compose_system("", "## Tool use"), "## Tool use");
        // Whitespace at the two ends of the composed string is stripped,
        // as the Python proxy's `.strip()` of `f"{system}\n\n{tool_block}"`
        // does: it trims before the system prompt and after the tool
        // block, not inside.
        assert_eq!(
            compose_system("  You are terse.", "## Tool use  "),
            "You are terse.\n\n## Tool use"
        );
    }

    #[test]
    fn tool_instruction_texts_are_verbatim() {
        // The two texts of the example file as independent byte copies:
        // an accidental edit of the constants fails this test.
        let flat = concat!(
            "## Tool use\n",
            "\n",
            "The tools available in this session are provided and executed by the client\n",
            "that started it - they run on the client's machine, not locally. When you\n",
            "call one, the session pauses and the result is delivered to you in your next\n",
            "turn as a TOOL RESULT entry in the transcript; you cannot know it before\n",
            "then.\n",
            "\n",
            "Earlier TOOL CALL entries in the transcript are your own previous calls, and\n",
            "their TOOL RESULT entries are what the client actually returned. Never\n",
            "simulate, guess or narrate a result you have not received in that form - if\n",
            "you have not received it, call the tool, or say so.",
        );
        let live = concat!(
            "## Tool use\n",
            "\n",
            "The tools available in this session are provided and executed by the client\n",
            "that started it - they run on the client's machine, not locally. When you\n",
            "call one, the session pauses until the client returns the result; you cannot\n",
            "know it before then.\n",
            "\n",
            "The tool results you receive are what the client actually returned. Never\n",
            "simulate, guess or narrate a result you have not received - if you have not\n",
            "received it, call the tool, or say so.",
        );
        assert_eq!(FLAT_TOOL_INSTRUCTIONS, flat);
        assert_eq!(LIVE_TOOL_INSTRUCTIONS, live);
    }

    #[test]
    fn stop_reason_tool_use_and_end_turn() {
        let mut with_tool = json!({
            "id": "msg_1",
            "content": [
                {"type": "text", "text": "I'll check."},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}
            ],
            "stop_reason": Value::Null
        });
        fill_stop_reason(&mut with_tool);
        assert_eq!(with_tool["stop_reason"], "tool_use");

        // A tool_use block wins over an old value, whatever it was: the
        // contract has no condition on the tool_use case.
        let mut over = json!({
            "content": [{"type": "tool_use", "id": "t", "name": "read", "input": {}}],
            "stop_reason": "max_tokens"
        });
        fill_stop_reason(&mut over);
        assert_eq!(over["stop_reason"], "tool_use");

        let mut text_only = json!({
            "id": "msg_2",
            "content": [{"type": "text", "text": "All done."}],
            "stop_reason": Value::Null
        });
        fill_stop_reason(&mut text_only);
        assert_eq!(text_only["stop_reason"], "end_turn");

        // An existing value stays when there is no tool call.
        let mut decided = json!({"content": [], "stop_reason": "max_tokens"});
        fill_stop_reason(&mut decided);
        assert_eq!(decided["stop_reason"], "max_tokens");

        // An empty string is falsy in the Python proxy and becomes
        // `end_turn`, like null.
        let mut blank = json!({"content": [], "stop_reason": ""});
        fill_stop_reason(&mut blank);
        assert_eq!(blank["stop_reason"], "end_turn");
    }

    #[test]
    fn synthetic_sse_sequence() {
        // The message of the example, with one text block and one tool_use
        // block. The stream below is the exact event sequence of the
        // contract example.
        let message = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-5-5",
            "content": [
                {"type": "text", "text": "I'll check."},
                {"type": "tool_use", "id": "toolu_1", "name": "read",
                 "input": {"path": "/etc/hostname"}}
            ],
            "stop_reason": "tool_use",
            "usage": {
                "input_tokens": 10,
                "cache_creation_input_tokens": 21491,
                "cache_read_input_tokens": 0,
                "output_tokens": 5
            }
        });
        let events = synthetic_sse(&message);
        let expected = vec![
            concat!(
                r#"event: message_start"#,
                "\n",
                r#"data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":21491,"cache_read_input_tokens":0,"output_tokens":5}}}"#,
                "\n\n"
            ),
            concat!(
                r#"event: content_block_start"#,
                "\n",
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                "\n\n"
            ),
            concat!(
                r#"event: content_block_delta"#,
                "\n",
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"I'll check."}}"#,
                "\n\n"
            ),
            concat!(
                r#"event: content_block_stop"#,
                "\n",
                r#"data: {"type":"content_block_stop","index":0}"#,
                "\n\n"
            ),
            concat!(
                r#"event: content_block_start"#,
                "\n",
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#,
                "\n\n"
            ),
            concat!(
                r#"event: content_block_delta"#,
                "\n",
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"/etc/hostname\"}"}}"#,
                "\n\n"
            ),
            concat!(
                r#"event: content_block_stop"#,
                "\n",
                r#"data: {"type":"content_block_stop","index":1}"#,
                "\n\n"
            ),
            concat!(
                r#"event: message_delta"#,
                "\n",
                r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"input_tokens":10,"cache_creation_input_tokens":21491,"cache_read_input_tokens":0,"output_tokens":5}}"#,
                "\n\n"
            ),
            concat!(
                r#"event: message_stop"#,
                "\n",
                r#"data: {"type":"message_stop"}"#,
                "\n\n"
            ),
        ];
        assert_eq!(events, expected);
    }

    #[test]
    fn synthetic_sse_skips_other_block_types() {
        // A `thinking` block stays out of the stream; the indexes of the
        // emitted blocks are their positions in the content array.
        let message = json!({
            "id": "msg_3",
            "model": "claude-sonnet-5-5",
            "content": [
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "Answer."}
            ],
            "stop_reason": "end_turn",
            "usage": {}
        });
        let events = synthetic_sse(&message);
        let names: Vec<&str> = events
            .iter()
            .filter_map(|event| event.strip_prefix("event: "))
            .map(|rest| rest.split('\n').next().unwrap_or(""))
            .collect();
        assert_eq!(
            names,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        // The only content block is index 1: the position in the array.
        let start = events
            .iter()
            .find(|event| event.contains("content_block_start"))
            .expect("one block start");
        assert!(start.contains(r#""index":1"#), "event: {start}");
    }

    #[test]
    fn synthetic_sse_derives_the_stop_reason() {
        // A message with a tool_use block and no stored stop reason: the
        // stream ends with `tool_use`, as `fill_stop_reason` decides — the
        // caller does not have to fill the reason first.
        let message = json!({
            "id": "msg_5",
            "model": "claude-sonnet-5-5",
            "content": [{"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}],
            "usage": {}
        });
        let events = synthetic_sse(&message);
        let delta = events
            .iter()
            .find(|event| event.contains("message_delta"))
            .expect("a message_delta");
        assert!(
            delta.contains(r#""stop_reason":"tool_use""#),
            "delta: {delta}"
        );
    }

    #[test]
    fn synthetic_sse_names_a_message_without_id() {
        // The Python proxy builds `msg_` plus 24 hex characters from a
        // fresh UUID when the collected message carries no id.
        let message = json!({"model": "claude-sonnet-5-5", "content": [], "usage": {}});
        let events = synthetic_sse(&message);
        let start = events.first().expect("message_start first");
        let data = start
            .split_once("data: ")
            .expect("a data line")
            .1
            .lines()
            .next()
            .expect("one data line");
        let payload: Value = serde_json::from_str(data).expect("valid JSON");
        let id = payload["message"]["id"].as_str().expect("an id");
        assert_eq!(id.len(), 4 + 24, "id: {id}");
        assert!(id.starts_with("msg_"), "id: {id}");
        assert!(id[4..].chars().all(|c| c.is_ascii_hexdigit()), "id: {id}");
    }

    #[test]
    fn model_list_matches_the_contract() {
        // The exact body of the example, byte for byte.
        let expected = concat!(
            r#"{"data":[{"id":"opus","type":"model","display_name":"opus","created_at":"2026-01-01T00:00:00Z"},"#,
            r#"{"id":"sonnet","type":"model","display_name":"sonnet","created_at":"2026-01-01T00:00:00Z"},"#,
            r#"{"id":"haiku","type":"model","display_name":"haiku","created_at":"2026-01-01T00:00:00Z"}],"#,
            r#""has_more":false,"first_id":"opus","last_id":"haiku"}"#
        );
        assert_eq!(
            serde_json::to_string(&models_list()).expect("serialize"),
            expected
        );
        // The single-model body echoes the path parameter.
        let one = serde_json::to_string(&model_one("opus")).expect("serialize");
        assert_eq!(
            one,
            r#"{"id":"opus","type":"model","display_name":"opus","created_at":"2026-01-01T00:00:00Z"}"#
        );
    }
}
