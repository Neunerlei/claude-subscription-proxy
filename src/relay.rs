//! The tool relay: the caller's tools in the shape of the MCP server
//! `relay`, and the way back.
//!
//! The CLI sees the tools of the caller as its only MCP server. This module
//! holds the pieces of that channel that carry no session state:
//! `sanitize_tool_name` maps a request tool name onto the characters an MCP
//! tool name may use, `RelayTools` builds the `tools/list` entries (with the
//! `_meta` size annotation) and the sanitized-to-original name map,
//! `translate_relay_message` rewrites a model response back to the caller's
//! names, and `mcp_config_json` is the inline `--mcp-config` value that
//! starts the shim. Nothing executes a tool here: the caller executes its
//! own tools, the proxy only carries names.
//!
//! The live side of the channel is here too (phase 2.3): `convert_tool_result`
//! turns a caller `tool_result` into the MCP result the CLI reads, and
//! `RelayExchange` is the exchange of one model response — the expected relay
//! calls in block order, the result buffer by `tool_use` id, and the match
//! state of the calls. `store_results` converts, checks the size limits
//! (500,000 characters, `MAX_RESULT_IMAGES` images) and stores the results of
//! a continuation; `on_tools_call` applies the matching rule — the first
//! unmatched expected call with the same name and the same canonical
//! arguments — and answers through `CallOutcome`. A call that matches nothing
//! after the end of the model response is late; the session ends with
//! `unrelayed` then. The socket side of a run lives here too:
//! `serve_flat_socket` is the task that serves the socket of one flat run
//! (the handshake answers of `shim.rs`, and the `tools/call` signal to the
//! runner), `serve_session_socket` is its live counterpart — it forwards
//! every `tools/call` to the session loop and hands the answers of the loop
//! to a writer task that owns the write half of the socket — and
//! `SocketGuard` owns that socket — listener, accept
//! task and path — and removes the file on drop, also when the request is
//! cancelled, and `socket_dir` decides where the sockets of a credential
//! live: below the state directory while the longest path fits into the
//! 107 bytes of a socket address, else in a `0700` directory below the
//! temp directory, whose owner is checked before every bind (D26).
//!
//! Rust concept: a map (`HashMap`) and pattern matching on
//! `serde_json::Value`. The name map is built once per request; the
//! translation mutates the content blocks in place with `iter_mut`. The
//! `CallOutcome` of `on_tools_call` is an enum used as a value that tells the
//! session loop what to do with one call: write the `Answer` line, keep the
//! call held (`Wait`), send the `UnknownTool` error line, or drop a `Late`
//! call without an answer. The `mpsc` pair of the session socket is the two
//! ends of one channel: the task sends the calls of the CLI to the loop on
//! the sender and reads the answers of the loop from the receiver. One
//! connection of the session socket is two tasks joined by channels: an
//! unbounded `mpsc` carries the answer lines to the writer that owns the
//! write half (an unbounded sender never waits, which is the point — a big
//! answer must never stop the reading, the finding of the phase-2 review),
//! dropping that sender is the writer's end signal, and a `watch` channel
//! carries a failed write back to the reading loop. The
//! guard is the `Drop` concept: the cleanup hangs on the end of the
//! value, not on a line of code the happy path must reach. `JoinHandle`
//! is the handle of a task: its owner ends the accept loop when the run
//! or the session ends.

use crate::anthropic::ToolDefinition;
use crate::matching::ToolResultBlock;
use crate::session::{ExpectedCall, FallbackReason};
use crate::shim::RelayCall;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::task::JoinHandle;

/// The name of the one MCP server the CLI gets. The CLI prefixes every call
/// of one of its tools with the server name, which the translation strips.
pub const MCP_SERVER_NAME: &str = "relay";

/// The prefix the CLI puts on a call of a caller tool:
/// `mcp__relay__<sanitized name>`.
pub const RELAY_PREFIX: &str = "mcp__relay__";

/// The value of the `_meta` annotation `anthropic/maxResultSizeChars` on
/// every `tools/list` entry. The annotation is load-bearing: without it, the
/// CLI replaces a successful text result above 50,000 characters with the
/// path of a file, and the model cannot open the file (`--tools ""`).
pub const MAX_RESULT_SIZE_CHARS: i64 = 500_000;

/// `MAX_RESULT_SIZE_CHARS` as the `usize` the character count compares
/// against.
const MAX_RESULT_CHARS: usize = MAX_RESULT_SIZE_CHARS as usize;

/// The limit on the images of one result (D9): the proxy cannot count
/// tokens, and an image counts at most about 1,600 of them, so 32 images
/// stay below the 100,000 tokens of the CLI's MCP output limit. A result
/// with more images is oversize; the session closes with the reason
/// `oversize`, and the request is a fresh start.
pub const MAX_RESULT_IMAGES: usize = 32;

/// The JSON-RPC error code for a tool name the relay does not know.
const UNKNOWN_TOOL_CODE: i64 = -32602;

/// Map a request tool name onto the characters an MCP tool name may use:
/// each character that is not in `[a-zA-Z0-9_-]` becomes `_`, the result is
/// cut to 64 characters, and an empty result becomes `tool`. The caller
/// translates the sanitized name back through the name map of `RelayTools`.
///
/// * `name` - the original tool name of the request.
pub fn sanitize_tool_name(name: &str) -> String {
    // The replacement is one character for one character, so cutting after
    // the replacement (as the Python proxy does) and cutting while mapping
    // give the same result. After the replacement every character is ASCII,
    // so 64 characters are 64 bytes.
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if sanitized.is_empty() {
        "tool".to_string()
    } else {
        sanitized
    }
}

/// The tools of one request, in the shape of the MCP server: the
/// `tools/list` entries with sanitized names, and the map from a sanitized
/// name back to the original name of the request. Built once per request.
#[derive(Debug)]
pub struct RelayTools {
    /// One entry per request tool, in request order. Two request tools with
    /// the same sanitized name produce two entries; this is the behavior of
    /// today.
    entries: Vec<Value>,
    /// Sanitized name -> original name. The last request tool with the same
    /// sanitized name wins.
    name_map: HashMap<String, String>,
}

impl RelayTools {
    /// Build the relay view of the tools of one request.
    ///
    /// * `tools` - the `tools` array of the request.
    pub fn new(tools: &[ToolDefinition]) -> RelayTools {
        let mut entries = Vec::with_capacity(tools.len());
        let mut name_map = HashMap::with_capacity(tools.len());
        for tool in tools {
            let sanitized = sanitize_tool_name(&tool.name);
            // A plain insert: the last request tool with the same sanitized
            // name wins in the map (the behavior of today).
            name_map.insert(sanitized.clone(), tool.name.clone());
            entries.push(json!({
                "name": sanitized,
                // An absent description is an empty string, as today's shim
                // advertises.
                "description": tool.description.clone().unwrap_or_default(),
                "inputSchema": mcp_input_schema(&tool.input_schema),
                "_meta": { "anthropic/maxResultSizeChars": MAX_RESULT_SIZE_CHARS },
            }));
        }
        RelayTools { entries, name_map }
    }

    /// The entries of the `tools` array of the `tools/list` answer.
    pub fn entries(&self) -> &[Value] {
        &self.entries
    }

    /// The map from a sanitized name back to the original name.
    pub fn name_map(&self) -> &HashMap<String, String> {
        &self.name_map
    }
}

/// The `inputSchema` of a `tools/list` entry: the schema of the request, or
/// the default object schema. The Python proxy reads the field with `or`,
/// so an absent, null, or empty value becomes the default; the same values
/// are falsy here.
///
/// * `input_schema` - the `input_schema` field of the tool definition.
fn mcp_input_schema(input_schema: &Value) -> Value {
    let falsy = match input_schema {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value == 0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
    };
    if falsy {
        json!({ "type": "object" })
    } else {
        input_schema.clone()
    }
}

/// The exact JSON of the `--mcp-config` argument: the one MCP server
/// `relay`, started as the subcommand `relay` of the proxy binary with the
/// socket path of the session. The CLI loads only this server
/// (`--strict-mcp-config`).
///
/// * `relay_bin` - the path of the proxy binary (`PROXY_RELAY_BIN`).
/// * `socket_path` - the path of the socket of the session.
pub fn mcp_config_json(relay_bin: &str, socket_path: &str) -> String {
    let server = json!({
        "command": relay_bin,
        "args": ["relay", socket_path],
    });
    // The server name is a constant, but the `json!` macro reads an unquoted
    // key as a string literal; the map carries the dynamic key.
    let mut servers = Map::new();
    servers.insert(MCP_SERVER_NAME.to_string(), server);
    let config = json!({ "mcpServers": servers });
    // Value serialization into memory cannot fail; the fallback keeps the
    // caller free of an error path that does not exist (same shape as
    // `anthropic::python_json`).
    serde_json::to_string(&config).unwrap_or_else(|_| "{}".to_string())
}

/// Rewrite a relayed model response in place for the caller: each `tool_use`
/// block loses the prefix `mcp__relay__`, and the sanitized name maps back
/// to the original name of the request. A name without the prefix is
/// unchanged, and a name that the map does not know stays as it is. The
/// `input` of a block is unchanged: the shim advertised the request's own
/// schemas, so the model already called with them. The `stop_reason` becomes
/// `tool_use` when the content has a `tool_use` block; the `end_turn` half
/// of today's translation is `anthropic::fill_stop_reason`'s job in v2.
///
/// * `message` - the assistant message, as the CLI wrote it.
/// * `name_map` - the map of the request, from `RelayTools::name_map`.
pub fn translate_relay_message(message: &mut Value, name_map: &HashMap<String, String>) {
    let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    let mut has_tool_use = false;
    for block in content.iter_mut() {
        let Some(object) = block.as_object_mut() else {
            continue;
        };
        if object.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }
        let raw = object
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let short = raw.strip_prefix(RELAY_PREFIX).unwrap_or(&raw);
        // A name that the map does not know stays as it is.
        let original = name_map.get(short).map(String::as_str).unwrap_or(short);
        object.insert("name".to_string(), Value::String(original.to_string()));
        has_tool_use = true;
    }
    if has_tool_use && let Some(object) = message.as_object_mut() {
        object.insert("stop_reason".to_string(), json!("tool_use"));
    }
}

/// True when the content carries a `tool_use` block with a name that starts
/// with the relay prefix: the model called a tool of the caller, and the
/// proxy returns the call instead of waiting for the `result` event.
///
/// * `content` - the content array of an assistant message.
pub fn message_has_relay_calls(content: &[Value]) -> bool {
    content.iter().any(|block| {
        block.get("type").and_then(Value::as_str) == Some("tool_use")
            && block
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with(RELAY_PREFIX))
    })
}

/// Convert one `tool_result` block of a continuation into the MCP result
/// the CLI gets for its `tools/call` — the conversion table of
/// 04-03-live-sessions.md:
///
/// * a string content becomes one `text` block;
/// * an array becomes the list of its `text` and `image` blocks — each
///   `text` block passes as `{"type":"text","text":...}`, each `image`
///   block becomes `{"type":"image","data":<base64>,"mimeType":<media
///   type>}`;
/// * an absent, null, or empty content becomes one `text` block with an
///   empty text (a decision of the plan);
/// * `is_error` marks the result: the first `text` block starts with the
///   line `[tool error]` and a newline, and a result without a `text`
///   block gets a `text` block `[tool error]` first (D9).
///
/// Every result carries `isError: false`. Reason: the CLI cuts an error
/// result above about 11,000 characters down to the first and the last
/// 5,000 characters, while a successful text result arrives complete up
/// to the size annotation — the marker line is the safe error form.
///
/// An image block without a base64 source rides with an empty `data`, and
/// a block of another type (`document`, and so on) is left out: that shape
/// never reaches this function (`matching::classify_tail` makes such a
/// tail `Other`), and the conversion stays total when it happens anyway.
///
/// * `block` - the `tool_result` block of the continuation.
///
/// Returns the MCP result object `{"content":[...],"isError":false}`.
pub fn convert_tool_result(block: &ToolResultBlock) -> Value {
    let mut content: Vec<Value> = match &block.content {
        // A string is one `text` block.
        Value::String(text) => vec![json!({ "type": "text", "text": text })],
        Value::Array(blocks) => blocks.iter().filter_map(mcp_content_block).collect(),
        // Absent content arrives as `Value::Null`
        // (`matching::tool_result_of`); every other kind is read the same
        // way, so the function is total.
        _ => Vec::new(),
    };
    // Absent, null, or empty: one text block with an empty text. A result
    // whose blocks were all left out lands here too, so the CLI always
    // reads at least one text block.
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "" }));
    }
    if block.is_error {
        // The first text block starts with the marker line; without a
        // text block the marker block comes first (D9).
        let first_is_text = content
            .first()
            .is_some_and(|first| first.get("type").and_then(Value::as_str) == Some("text"));
        if first_is_text {
            let text = content[0]
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            content[0] = json!({ "type": "text", "text": format!("[tool error]\n{text}") });
        } else {
            content.insert(0, json!({ "type": "text", "text": "[tool error]" }));
        }
    }
    // The key order is the one of the example answer: content first, then
    // `isError`.
    json!({ "content": content, "isError": false })
}

/// The MCP content block of one block of a `tool_result` array, or `None`
/// when the block is left out: only `text` and `image` blocks travel, and
/// the function never panics on a shape it does not know.
///
/// * `block` - one entry of the `content` array of a `tool_result`.
fn mcp_content_block(block: &Value) -> Option<Value> {
    let object = block.as_object()?;
    match object.get("type").and_then(Value::as_str) {
        Some("text") => Some(json!({
            "type": "text",
            "text": object.get("text").and_then(Value::as_str).unwrap_or_default(),
        })),
        Some("image") => {
            // An image block without a base64 source rides with an empty
            // `data`: the conversion is total, the size check still counts
            // the image, and the model reads an empty picture instead of
            // the conversion failing.
            let data = object
                .get("source")
                .and_then(|source| source.get("data"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mime_type = object
                .get("source")
                .and_then(|source| source.get("media_type"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some(json!({ "type": "image", "data": data, "mimeType": mime_type }))
        }
        // A block of another type is left out.
        _ => None,
    }
}

/// True when the result is above one of the size limits: the text of all
/// its `text` blocks above `MAX_RESULT_SIZE_CHARS` characters (characters,
/// not bytes), or more than `MAX_RESULT_IMAGES` images. Above these sizes
/// the CLI saves a successful result to a file and gives the model the
/// path, and the model cannot open the file (`--tools ""`).
///
/// * `result` - the MCP result of `convert_tool_result`.
fn result_is_oversize(result: &Value) -> bool {
    let mut characters = 0usize;
    let mut images = 0usize;
    for block in result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                characters += block
                    .get("text")
                    .and_then(Value::as_str)
                    .map_or(0, |text| text.chars().count());
            }
            Some("image") => images += 1,
            _ => {}
        }
    }
    characters > MAX_RESULT_CHARS || images > MAX_RESULT_IMAGES
}

/// What the session loop does with one `tools/call` of the CLI. The value
/// tells the loop what to do: an `Answer` and an `UnknownTool` carry one
/// JSON-RPC line each, to write to the CLI; a `Wait` keeps the call held
/// (the loop re-feeds it when the expected list changed or the buffer got
/// its result); a `Late` call gets no answer at all.
#[derive(Debug, PartialEq, Eq)]
pub enum CallOutcome {
    /// The answer for the CLI: one line of JSON-RPC.
    Answer(String),
    /// The call waits: its result was not stored yet, or its block event did not arrive.
    Wait,
    /// The name is not a tool of this session: the JSON-RPC error line (code -32602).
    UnknownTool(String),
    /// A call that matches no block after the end of the model response.
    Late,
}

/// One expected call of the exchange, with its match state.
struct ExpectedState {
    /// The relay call of the block, in block order.
    call: ExpectedCall,
    /// The JSON-RPC id of the `tools/call` that claimed this expected call,
    /// when one did — this is the "matched" of the plan's rule. The CLI
    /// gives every request its own id, so the id identifies the call: when
    /// the loop re-feeds a held call, the re-fed call finds its own claim
    /// again, and a different call with the same name and arguments does
    /// not take the claimed slot.
    claimed_by: Option<Value>,
    /// True when the answer of the call went out on the socket.
    answered: bool,
}

/// The exchange of one model response: the expected relay calls, the
/// results by `tool_use` id, and the match state of the calls. The session
/// loop owns one exchange per response with relay calls: it stores the
/// results of the continuation with `store_results`, feeds every
/// `tools/call` of the CLI through `on_tools_call`, and writes every
/// `Answer` and `UnknownTool` line back to the socket of the session. The
/// rules are the ones of 04-03-live-sessions.md, "Result buffer and
/// matching rule"; the order in which the CLI dispatches the calls is not
/// documented, so the rule works for parallel dispatch and for dispatch
/// one call at a time.
pub struct RelayExchange {
    /// The expected calls in block order.
    expected: Vec<ExpectedState>,
    /// The result buffer: the MCP result of each stored `tool_result`, by
    /// `tool_use` id. A result stays until the next continuation replaces
    /// the buffer.
    results: HashMap<String, Value>,
    /// The relay view of the session's tools: a name outside the expected
    /// calls is the unknown-tool error only when this map does not know it
    /// either.
    tools: Arc<RelayTools>,
    /// True from `response_complete` on: a call that matches nothing is
    /// then late instead of waiting.
    complete: bool,
}

impl RelayExchange {
    /// Build the exchange of one model response. The loop creates it when
    /// the response is complete: the expected calls are the relay blocks
    /// of the response, in block order, each unmatched.
    ///
    /// * `expected` - the relay calls of the response, in block order.
    /// * `tools` - the relay view of the session's tools, for the
    ///   unknown-tool decision.
    pub fn new(expected: Vec<ExpectedCall>, tools: Arc<RelayTools>) -> RelayExchange {
        RelayExchange {
            expected: expected
                .into_iter()
                .map(|call| ExpectedState {
                    call,
                    claimed_by: None,
                    answered: false,
                })
                .collect(),
            results: HashMap::new(),
            tools,
            complete: false,
        }
    }

    /// Convert and store the tool results of the continuation. The buffer
    /// is replaced: a result stays until the next continuation replaces
    /// it. Every result is converted and checked before anything is
    /// stored — nothing is delivered when one result is above a size
    /// limit.
    ///
    /// * `blocks` - the `tool_result` blocks of the continuation.
    ///
    /// Returns `Err(FallbackReason::Oversize)` when a result is above a
    /// size limit (nothing is delivered), `Err(FallbackReason::Mismatch)`
    /// when a result carries a `tool_use_id` that is not expected, and
    /// `Ok(())` when the buffer holds every result.
    pub fn store_results(&mut self, blocks: &[ToolResultBlock]) -> Result<(), FallbackReason> {
        let mut converted = Vec::with_capacity(blocks.len());
        for block in blocks {
            // An id the response never produced: the continuation does not
            // answer the calls of this response.
            if !self
                .expected
                .iter()
                .any(|state| state.call.tool_use_id == block.tool_use_id)
            {
                return Err(FallbackReason::Mismatch);
            }
            let result = convert_tool_result(block);
            if result_is_oversize(&result) {
                return Err(FallbackReason::Oversize);
            }
            converted.push((block.tool_use_id.clone(), result));
        }
        self.results = converted.into_iter().collect();
        Ok(())
    }

    /// The model response is complete: from now on, a call that matches no
    /// block is late instead of waiting (the session ends with
    /// `unrelayed`, detail `late_call`). A call that already claimed an
    /// expected call keeps its claim, and a call that matches one still
    /// answers: the results of the calls usually arrive after the
    /// completion.
    pub fn response_complete(&mut self) {
        self.complete = true;
    }

    /// Apply the matching rule to one `tools/call` of the CLI.
    ///
    /// * `call` - the parsed call (`shim::parse_tools_call`).
    ///
    /// Returns what the loop does with the call: the answer line, the
    /// wait, the unknown-tool error line, or the late verdict without an
    /// answer.
    pub fn on_tools_call(&mut self, call: &RelayCall) -> CallOutcome {
        // A name that is neither among the expected calls nor a tool of
        // the session: the error line of the contract, whatever the state
        // of the response.
        let known_name = self
            .expected
            .iter()
            .any(|state| state.call.sanitized_name == call.name)
            || self.tools.name_map().contains_key(&call.name);
        if !known_name {
            return CallOutcome::UnknownTool(unknown_tool_line(&call.json_rpc_id, &call.name));
        }
        // The same call again: the loop re-feeds a held call when the
        // expected list changed or the buffer got its result, and the
        // re-fed call finds its own claim. The claim is recognized by the
        // id of the call together with its name and arguments — the
        // re-fed call is the same call, so all three agree, and another
        // call that shares the id by coincidence is matched on its own
        // instead of stealing the claim.
        if let Some(index) = self.expected.iter().position(|state| {
            state.claimed_by.as_ref() == Some(&call.json_rpc_id)
                && state.call.sanitized_name == call.name
                && state.call.canonical_input == crate::matching::canonical_json(&call.arguments)
        }) {
            return self.claimed_outcome(index, call);
        }
        // The first unmatched expected call with the same sanitized name
        // and the same canonical arguments. The canonical form sorts the
        // keys, so the key order of the arguments does not matter.
        let index = self.expected.iter().position(|state| {
            state.claimed_by.is_none()
                && state.call.sanitized_name == call.name
                && state.call.canonical_input == crate::matching::canonical_json(&call.arguments)
        });
        let Some(index) = index else {
            // No expected call matches at that moment. Before the end of
            // the model response the block event of the call can still
            // arrive (the loop re-feeds the call when the expected list
            // changes); after the end no block will ever match, and the
            // call is late.
            return if self.complete {
                CallOutcome::Late
            } else {
                CallOutcome::Wait
            };
        };
        // The call claims the expected call, so the next call with the
        // same name and arguments takes the next one. Known limit: two
        // identical calls can get the other result when the CLI
        // dispatches them in parallel and both wait before their blocks.
        self.expected[index].claimed_by = Some(call.json_rpc_id.clone());
        self.claimed_outcome(index, call)
    }

    /// The outcome for a call that holds the claim of the expected call at
    /// `index`: the answer when the buffer holds its result, the wait
    /// otherwise.
    ///
    /// * `index` - the position of the claimed expected call.
    /// * `call` - the call that holds the claim.
    fn claimed_outcome(&mut self, index: usize, call: &RelayCall) -> CallOutcome {
        let tool_use_id = self.expected[index].call.tool_use_id.clone();
        let Some(result) = self.results.get(&tool_use_id) else {
            // The result was not stored yet. The call keeps its claim: the
            // next call with the same name and arguments does not take
            // this expected call.
            return CallOutcome::Wait;
        };
        self.expected[index].answered = true;
        CallOutcome::Answer(answer_line(&call.json_rpc_id, result))
    }

    /// Whether an UNMATCHED expected call of this exchange carries the
    /// sanitized name and the canonical arguments of `call` — the same
    /// match the first rule of the buffer applies (rule 8). The session
    /// loop asks before it feeds the tracker: a call the ANSWERED exchange
    /// recognizes is the delivery of that exchange (the second call of a
    /// response dispatched one call at a time goes out only after the
    /// results were accepted), so the tracker must not hear it as a
    /// signal of the window in flight (rule 9 of the result buffer).
    ///
    /// * `call` - the parsed `tools/call` of the shim.
    pub(crate) fn matches_unmatched(&self, call: &RelayCall) -> bool {
        self.expected.iter().any(|state| {
            state.claimed_by.is_none()
                && state.call.sanitized_name == call.name
                && state.call.canonical_input == crate::matching::canonical_json(&call.arguments)
        })
    }

    /// True when every expected call has its answer on the way: each one
    /// was claimed by a `tools/call` and its answer went out. A call the
    /// CLI denied never arrives, so a denied call leaves the exchange
    /// unanswered.
    pub fn all_answered(&self) -> bool {
        self.expected.iter().all(|state| state.answered)
    }
}

/// The JSON-RPC answer line for a call: the id of the call, whatever its
/// JSON type, and the MCP result of its `tool_result`.
///
/// * `id` - the `id` of the `tools/call`.
/// * `result` - the MCP result from the buffer.
fn answer_line(id: &Value, result: &Value) -> String {
    let response = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    // Serialization of an in-memory value cannot fail; the fallback keeps
    // the answer path free of an error that does not exist (the shape of
    // `mcp_config_json` above).
    serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string())
}

/// The JSON-RPC error line for a call of an unknown name: code -32602,
/// with the name in the message (04-03-relay.example.md).
///
/// * `id` - the `id` of the `tools/call`.
/// * `name` - the sanitized name the CLI called.
fn unknown_tool_line(id: &Value, name: &str) -> String {
    let response = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": UNKNOWN_TOOL_CODE, "message": format!("unknown tool: {name}") },
    });
    serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string())
}

/// Serve the socket of one live session: accept the connection of the shim,
/// forward every `tools/call` of the CLI to the session loop on `calls_tx`,
/// hand every answer that comes back on `answers_rx` to the connection's
/// writer task, and
/// answer the other methods of the handshake itself (`initialize`, `ping`,
/// `tools/list`, and the method-not-found error for every other request —
/// the answers of `shim::handle_json_rpc_line`). A `tools/call` is not
/// answered here: the session loop applies the matching rule of the
/// exchange, and its answer arrives on `answers_rx` as the pair of the
/// call's JSON-RPC id and the complete answer line, without the trailing
/// newline.
///
/// One connection at a time: the shim of the CLI is the only client, and a
/// new CLI of the session reconnects after the old connection ended. The
/// task ends when the listener stops accepting (the session ended, and its
/// owner dropped or aborted the task); the serving of one connection ends
/// with the connection. It never ends while the connection is open and
/// answers can still come.
///
/// * `listener` - the bound socket of the session (`shim::bind_socket`).
/// * `tools` - the relay view of the session's tools, for `tools/list`.
/// * `calls_tx` - the channel to the session loop; one message per
///   `tools/call` of the CLI.
/// * `answers_rx` - the channel from the session loop; one pair per answer
///   the loop writes to the CLI.
///
/// Returns the handle of the accept task.
pub fn serve_session_socket(
    listener: tokio::net::UnixListener,
    tools: Arc<RelayTools>,
    calls_tx: Sender<RelayCall>,
    answers_rx: Receiver<(Value, String)>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut answers_rx = answers_rx;
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                // The listener is gone: the session ended.
                Err(error) => {
                    tracing::debug!("the session relay socket stopped accepting: {error}");
                    break;
                }
            };
            // One connection at a time: this await serves the shim until it
            // hangs up, and the loop accepts the next connection after it.
            serve_session_connection(
                stream,
                Arc::clone(&tools),
                calls_tx.clone(),
                &mut answers_rx,
            )
            .await;
        }
    })
}

/// Serve one connection of the session socket until it ends: read the
/// lines of the shim, answer the handshake at once, forward the calls, and
/// hand the answers of the loop to the writer task. Ends when the
/// connection ends (the shim hung up) or when the writer failed (the shim
/// is gone); the closed answers channel alone does not end it, because the
/// handshake of a still-open connection keeps being answered.
///
/// Two tasks joined by channels serve the connection (the finding of the
/// phase-2 review): the reading loop here, and a writer that owns the
/// write half of the socket. The answers ride to the writer through an
/// unbounded channel, so the loop never waits for a write — a pending
/// write of a 300,000-character answer once blocked the loop while the
/// shim blocked on the write of a 250,000-byte call, and neither side read
/// until the turn limit ended the turn. Dropping the sender is the
/// writer's end signal: the read side drops it, the writer drains the
/// queue and ends. A failed write reaches the loop over a `watch`
/// channel, and the loop ends too — the shim is gone, nothing on the
/// connection serves a purpose anymore.
///
/// * `stream` - the accepted connection of the shim.
/// * `tools` - the relay view of the session's tools.
/// * `calls_tx` - the channel to the session loop.
/// * `answers_rx` - the answers of the session loop.
async fn serve_session_connection(
    stream: tokio::net::UnixStream,
    tools: Arc<RelayTools>,
    calls_tx: Sender<RelayCall>,
    answers_rx: &mut Receiver<(Value, String)>,
) {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();
    // The answers end when the loop is gone. The closed receiver is taken
    // out of the option, so its select arm idles instead of returning
    // `None` in a spin.
    let mut answers = Some(answers_rx);
    // The lines for the writer, and the writer's report of a failed write.
    // The channel is unbounded on purpose: the reading loop must never
    // wait for a write (the wedge of the review). The `watch` starts at
    // `true` and turns `false` only on a failed write, so any change the
    // loop sees is the end.
    let (write_tx, mut write_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (write_ok_tx, mut write_ok_rx) = tokio::sync::watch::channel(true);
    let writer_task = tokio::spawn(async move {
        while let Some(line) = write_rx.recv().await {
            if write_socket_line(&mut writer, &line).await.is_err() {
                // The shim is gone (the socket closed under the write):
                // tell the reading loop, then end. A dropped receiver —
                // the loop already ended — needs no report.
                let _ = write_ok_tx.send(false);
                break;
            }
        }
        // The sender is dropped (the reading loop ended): the queued
        // lines are drained, then this task ends. The write half goes
        // with it; its `Drop` shuts the write side down, which ends the
        // shim's wait for the answers.
    });
    loop {
        enum Direction {
            /// One line of the shim.
            Line(String),
            /// One answer of the session loop.
            Answer(Value, String),
            /// The loop is gone: no answer can come anymore.
            AnswersEnded,
            /// The shim hung up: the connection ended.
            LinesEnded,
            /// The writer failed its write: the shim is gone.
            WriteDied,
        }
        let direction = tokio::select! {
            biased;
            line = lines.next_line() => match line {
                Ok(Some(line)) => Direction::Line(line),
                // The connection ended: the shim hung up (the CLI died, or
                // the session closed the socket).
                _ => Direction::LinesEnded,
            },
            answer = async {
                match answers.as_mut() {
                    Some(answers) => answers.recv().await,
                    None => std::future::pending().await,
                }
            } => match answer {
                Some((id, line)) => Direction::Answer(id, line),
                None => Direction::AnswersEnded,
            },
            _ = write_ok_rx.changed() => Direction::WriteDied,
        };
        match direction {
            Direction::LinesEnded | Direction::WriteDied => break,
            // The channel end is a state change, not an end of the
            // connection.
            Direction::AnswersEnded => {
                answers = None;
            }
            Direction::Answer(_id, line) => {
                // The id rides in the line; the pair carries it for the
                // loop's own bookkeeping. The line goes to the writer
                // without a wait; a failed send means the writer is gone
                // (its write failed), and the connection ends too.
                if write_tx.send(line).is_err() {
                    break;
                }
            }
            Direction::Line(line) => {
                // A `tools/call` of the CLI: forwarded to the loop, which
                // answers on the answers channel. The loop gone means the
                // session is ending; nothing on this connection serves a
                // purpose anymore.
                if let Some(call) = crate::shim::parse_tools_call(&line) {
                    if calls_tx.send(call).await.is_err() {
                        break;
                    }
                    continue;
                }
                // The handshake methods, and the method-not-found error of
                // every other request: the answers of `shim.rs`. They ride
                // through the same writer as the answers of the loop, so
                // the socket carries one stream in order.
                if let Some(answer) = crate::shim::handle_json_rpc_line(&line, &tools)
                    && write_tx.send(answer).is_err()
                {
                    break;
                }
                // A line without an answer (a notification, garbage) is
                // consumed silently, like the flat socket reads it.
            }
        }
    }
    // The end: the dropped sender is the writer's end signal, and the
    // await lets it drain the lines that were already handed over — the
    // one stream of the socket keeps its order. The await cannot hang:
    // the writer's writes end with the socket, and the channel ends with
    // the sender dropped above.
    drop(write_tx);
    let _ = writer_task.await;
}

/// Write one answer line to the shim: the payload, the newline that frames
/// it, then the flush — the CLI waits for its answer.
///
/// * `writer` - the write half of the connection.
/// * `line` - the answer line without the trailing newline.
async fn write_socket_line<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    line: &str,
) -> std::io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

/// Serve the socket of one flat run: accept connections, read each one line
/// by line, and answer every handshake line (`initialize`, `ping`,
/// `tools/list`) with `shim::handle_json_rpc_line`. A `tools/call` gets no
/// answer — flat mode never answers a call, it stops the CLI when the
/// response is complete — but sends one message on `calls_tx`, the fallback
/// end signal of the response window. The task ends when the route aborts
/// the returned handle (the run is over) or when the listener is closed;
/// each connection task ends with its connection (the CLI died, so the shim
/// hung up).
///
/// Rust concept: a task per connection. `tokio::spawn` runs each connection
/// on its own; the returned `JoinHandle` lets the route abort the accept
/// loop the moment its run is over.
///
/// * `listener` - the bound socket of the run (`shim::bind_socket`); the
///   `Arc` lets the route serve the empty-reply retry on the same listener.
/// * `tools` - the relay view of the request's tools, for `tools/list`.
/// * `calls_tx` - the channel to the runner of the run; one message per
///   `tools/call` of the CLI.
pub fn serve_flat_socket(
    listener: Arc<tokio::net::UnixListener>,
    tools: Arc<RelayTools>,
    calls_tx: Sender<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                // The listener is gone or closed: the run is over.
                Err(error) => {
                    tracing::debug!("the relay socket stopped accepting: {error}");
                    break;
                }
            };
            // One task per connection: the shim opens one per CLI run, and
            // its lines are answered while the accept loop keeps waiting.
            let tools = Arc::clone(&tools);
            let calls_tx = calls_tx.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(stream);
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    // A `tools/call` of the CLI: no answer in flat mode,
                    // one message to the runner instead. The receiver being
                    // gone means the run is over; the connection ends.
                    if crate::shim::parse_tools_call(&line).is_some() {
                        if calls_tx.send(()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if let Some(answer) = crate::shim::handle_json_rpc_line(&line, &tools) {
                        if writer.write_all(answer.as_bytes()).await.is_err() {
                            break;
                        }
                        if writer.write_all(b"\n").await.is_err() {
                            break;
                        }
                        // Flushed at once: the CLI waits for its answer.
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }
                    // A line without an answer (a notification, a call,
                    // garbage) is consumed silently, like the MCP spec's
                    // stdio servers do.
                }
            });
        }
    })
}

/// The guard of the socket of one run (or of one live session, from phase
/// 2 on): it owns the listener, the accept task and the path. Its `Drop`
/// aborts the accept task and removes the socket file — deterministically,
/// also when the request future is dropped: a request that the caller
/// cancels drops its future, and without the guard the task, the listener
/// and the file stayed behind.
///
/// Rust concept: `Drop`. The cleanup hangs on the end of the value, not on
/// a line of code the happy path must reach.
pub struct SocketGuard {
    listener: Arc<tokio::net::UnixListener>,
    accept_task: Option<JoinHandle<()>>,
    socket_path: PathBuf,
}

impl SocketGuard {
    /// Bind the socket of a run. The accept task starts with `serve`, once
    /// per CLI run — the empty-reply retry runs the CLI twice on the same
    /// socket, and each run consumes its own channel.
    ///
    /// * `socket_path` - the path of the socket; the parent directories are
    ///   created when they do not exist (`shim::bind_socket`).
    pub fn bind(socket_path: PathBuf) -> std::io::Result<SocketGuard> {
        let listener = Arc::new(crate::shim::bind_socket(&socket_path)?);
        Ok(SocketGuard {
            listener,
            accept_task: None,
            socket_path,
        })
    }

    /// Serve one run: (re)start the accept task with the channel of the
    /// run. An accept task of the previous run ends here.
    ///
    /// * `tools` - the relay view of the request's tools, for `tools/list`.
    /// * `calls_tx` - the channel of this run.
    pub fn serve(&mut self, tools: Arc<RelayTools>, calls_tx: Sender<()>) {
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        self.accept_task = Some(serve_flat_socket(
            Arc::clone(&self.listener),
            tools,
            calls_tx,
        ));
    }

    /// The path of the socket, for the `--mcp-config` of the CLI.
    pub fn path(&self) -> &std::path::Path {
        &self.socket_path
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        // The accept task ends first, so no new connection arrives; the
        // listener closes when the task's `Arc` goes with the abort.
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
        // The file is the observable piece: it must be gone even when the
        // request was cancelled mid-run.
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// The directory for the sockets of one credential (D26): below the state
/// directory when the longest possible path fits into the 107 bytes of a
/// Unix socket address (the kernel buffer holds 108 bytes including the
/// final NUL); else the temp directory of the system, then
/// `claude-subscription-proxy-<key>/run/`. Only the sockets move; the
/// quota record and the CLI home stay below the state directory.
///
/// The warning rides with the first use of the short directory, once per
/// credential and process: an operator should see the move once, not once
/// per request.
///
/// * `state_dir` - the state directory (`Config::state_dir`).
/// * `key` - the credential key.
///
/// The error is the refusal of the short directory: it exists and has
/// another owner, so no socket of this process may bind below it.
pub fn socket_dir(state_dir: &std::path::Path, key: &str) -> Result<PathBuf, String> {
    let uid = effective_uid();
    // The candidates of D26, in order: the temp directory of the
    // environment first, then /tmp. The first whose longest socket path
    // fits carries the sockets — a long TMPDIR must not break the
    // fallback (review 2026-12-17).
    let mut candidates = vec![std::env::temp_dir()];
    let system = std::path::PathBuf::from("/tmp");
    if candidates.last() != Some(&system) {
        candidates.push(system);
    }
    for candidate in &candidates {
        if let Some(result) = socket_dir_for(state_dir, key, uid, candidate) {
            return result;
        }
    }
    // No candidate carries a fitting path: the socket of a live session
    // is impossible, and the run answers 502. The refusal names the
    // candidates that were tried.
    Err(format!(
        "no temp directory carries a socket path below 107 bytes: {}",
        candidates
            .iter()
            .map(|candidate| candidate.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// The effective user id of this process, as `id -u` reports it.
fn effective_uid() -> u32 {
    // SAFETY: `geteuid` reads a kernel-maintained value of this process;
    // it touches no memory and cannot fail.
    unsafe { libc::geteuid() }
}

/// The socket directory of one credential, compared against the owner id
/// `uid` instead of the effective user of the process, and below the temp
/// root `temp_root` when the path below the state directory is too long.
/// The two parameters are the seams of the tests: a refusal needs no
/// second user on the machine, and a too-long temp directory needs no
/// `TMPDIR` of the environment.
///
/// `None` means "this temp root does not carry a fitting socket path" —
/// the caller tries the next candidate. `Some` carries the decision:
/// `Ok` the directory in use, `Err` the refusal of the contract (a
/// directory of another owner).
///
/// * `state_dir` - the state directory (`Config::state_dir`).
/// * `key` - the credential key.
/// * `uid` - the owner id the directory must have.
/// * `temp_root` - the temp directory candidate for the short path.
fn socket_dir_for(
    state_dir: &std::path::Path,
    key: &str,
    uid: u32,
    temp_root: &std::path::Path,
) -> Option<Result<PathBuf, String>> {
    // The longest possible path: the directory, one slash, the 32 hex
    // characters of a session id, and ".sock".
    const LONGEST_TAIL: usize = 1 + 32 + 5;
    let below_state = state_dir.join("creds").join(key).join("run");
    if below_state.as_os_str().len() + LONGEST_TAIL <= 107 {
        return Some(Ok(below_state));
    }
    let fallback = temp_root
        .join(format!("claude-subscription-proxy-{key}"))
        .join("run");
    // This candidate does not carry a fitting socket path either: the
    // caller tries the next candidate, and the last refusal names them
    // all. A long TMPDIR must not break the fallback.
    if fallback.as_os_str().len() + LONGEST_TAIL > 107 {
        return None;
    }
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut warned = warned
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if warned.insert(key.to_string()) {
        // The line of the contract (04-09): once per credential, with the
        // directory in use.
        tracing::warn!(
            "sockets moved to {}: the state path is too long for a socket",
            fallback.display()
        );
    }
    // The temp directory is shared with the other users of the host: the
    // directory is created with the mode 0700, so no other user can look
    // into it, let alone reach a socket inside. (`mode` is a Unix
    // extension of the builder. The kernel applies the umask of the
    // process to the asked mode, and a umask may also clear owner bits —
    // for example 0777 — which would leave an unusable directory; the
    // mode is therefore set again below, after the owner check, and
    // `set_permissions` is not umask-masked.)
    use std::os::unix::fs::DirBuilderExt;
    if let Err(error) = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&fallback)
    {
        tracing::warn!("the short socket directory could not be created: {error}");
    }
    // The bind below this directory is refused when another owner holds
    // it: a foreign-owned directory could carry a socket of someone else,
    // and the shim of the CLI would talk to it. The refusal is the error
    // line of the contract: 502 to the caller and one ERROR line here.
    if !owned_by(&fallback, uid) {
        tracing::error!(
            "the socket directory has another owner: {}",
            fallback.display()
        );
        return Some(Err(format!(
            "the socket directory has another owner: {}",
            fallback.display()
        )));
    }
    // A directory of the same owner that already exists keeps the mode of
    // its creation — a 0755 from an old deployment would stay
    // world-readable, and the listing of a 0755 parent would name every
    // socket. The mode is set to 0700 on the parent and on `run` on every
    // use, so the owner check above and the modes always agree. (These
    // writes are not umask-masked, so they land even when the creation's
    // mode was narrowed.)
    use std::os::unix::fs::PermissionsExt;
    let mut directories: Vec<&std::path::Path> = vec![fallback.as_path()];
    if let Some(parent) = fallback.parent() {
        directories.push(parent);
    }
    for directory in directories {
        if let Err(error) =
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
        {
            tracing::warn!("the mode of the short socket directory could not be set: {error}");
        }
    }
    Some(Ok(fallback))
}

/// True when the directory exists and is owned by `uid`.
///
/// * `path` - the directory.
/// * `uid` - the owner id to compare against.
fn owned_by(path: &std::path::Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.uid() == uid)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::fill_stop_reason;

    /// The guard of a socket: bind, serve, drop — the file is gone and the
    /// accept task has ended.
    #[tokio::test]
    async fn socket_guard_removes_the_file_on_drop() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("run").join("guard.sock");
        let mut guard = SocketGuard::bind(path.clone()).expect("the bind must work");
        assert!(
            path.exists(),
            "the socket file exists while the guard lives"
        );
        // A second serve (the empty-reply retry) restarts the accept task
        // on the same listener.
        let tools = Arc::new(RelayTools::new(&[]));
        let (calls_tx, _calls_rx) = tokio::sync::mpsc::channel(1);
        guard.serve(tools, calls_tx);
        drop(guard);
        assert!(!path.exists(), "the socket file is gone after the drop");
    }

    /// The socket directory of a credential (D26): below the state
    /// directory while the longest path fits, else the temp directory.
    #[test]
    fn socket_dir_stays_below_the_state_dir_while_it_fits() {
        // The state directory sits below /tmp, the last candidate of the
        // rule: the below-state path then fits whatever `TMPDIR` says
        // (review 2026-12-17).
        let state = std::path::PathBuf::from("/tmp").join("csp-socket-dir-test");
        let key = "0123456789abcdef";
        let dir = socket_dir(&state, key).expect("the directory must be usable");
        assert_eq!(dir, state.join("creds").join(key).join("run"));
        // The longest possible path fits into 107 bytes.
        let longest = dir.join(format!("{}{}", "0".repeat(32), ".sock"));
        assert!(
            longest.as_os_str().len() <= 107,
            "longest: {}",
            longest.display()
        );
    }

    #[test]
    fn socket_dir_moves_to_the_temp_dir_when_the_path_is_too_long() {
        // A state directory whose path is 90 bytes: the path below it is
        // longer than 107 bytes with the id and the suffix.
        let base = std::env::temp_dir();
        let mut pad = String::from("csp-long-");
        while base.join(&pad).as_os_str().len() < 90 {
            pad.push('x');
        }
        let state = base.join(&pad);
        assert_eq!(state.as_os_str().len(), 90, "state: {}", state.display());
        // A key of this test alone: the socket_dir tests run in parallel,
        // and a shared key would share one short directory.
        let key = "b1c2d3e4f5a60718";
        let _guard = ShortDirGuard::for_key(key);
        let dir = socket_dir(&state, key).expect("the directory must be usable");
        let expected = expected_fallback(key);
        assert_eq!(dir, expected, "dir: {}", dir.display());
        // The longest possible path in the short directory fits.
        let longest = dir.join(format!("{}{}", "0".repeat(32), ".sock"));
        assert!(
            longest.as_os_str().len() <= 107,
            "longest: {}",
            longest.display()
        );
        // The fallback directory is short enough by construction.
    }

    /// The directory the rule uses for the short path of one key: below
    /// the first temp candidate whose longest socket path fits — the temp
    /// directory of the environment first, then /tmp. The tests must not
    /// depend on the length of `TMPDIR` (review 2026-12-17).
    fn expected_fallback(key: &str) -> std::path::PathBuf {
        let candidates = [std::env::temp_dir(), std::path::PathBuf::from("/tmp")];
        for candidate in candidates {
            let fallback = candidate
                .join(format!("claude-subscription-proxy-{key}"))
                .join("run");
            if fallback.as_os_str().len() + (1 + 32 + 5) <= 107 {
                return fallback;
            }
        }
        panic!("/tmp always carries a fitting path in the tests");
    }

    /// Removes the short directory of one key when the test ends, also on
    /// a panic: the socket_dir tests create directories below the temp
    /// directory of the system, and a leftover would keep the next run
    /// from a clean start (review 2026-12-17).
    struct ShortDirGuard(std::path::PathBuf);

    impl ShortDirGuard {
        /// A guard for the short directory of one key (the parent of the
        /// `run` directory, so both go).
        fn for_key(key: &str) -> ShortDirGuard {
            let parent = expected_fallback(key)
                .parent()
                .expect("the parent of the run directory")
                .to_path_buf();
            let _ = std::fs::remove_dir_all(&parent);
            ShortDirGuard(parent)
        }
    }

    impl Drop for ShortDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A long candidate temp directory: below it, no socket path fits, and
    /// the rule moves the sockets below /tmp (the probe of the review: a
    /// long `TMPDIR` must not break the fallback).
    #[test]
    fn a_long_temp_candidate_moves_the_sockets_below_tmp() {
        let key = "a1b2c3d4e5f60718";
        let _guard = ShortDirGuard::for_key(key);
        let long_candidate = std::env::temp_dir().join(format!("csp-long-cand-{}", "y".repeat(60)));
        // The state directory is too long, so the short rule runs at all.
        let state = std::env::temp_dir().join(format!("csp-long-state-{}", "z".repeat(80)));
        // The long candidate carries no fitting socket path: the caller
        // tries the next candidate.
        assert!(
            socket_dir_for(&state, key, effective_uid(), &long_candidate).is_none(),
            "a long candidate does not fit"
        );
        // The next candidate (/tmp) carries it: the sockets land there.
        let dir = socket_dir_for(&state, key, effective_uid(), std::path::Path::new("/tmp"))
            .expect("a candidate carries the decision")
            .expect("the directory must be usable");
        let expected = std::path::PathBuf::from("/tmp")
            .join(format!("claude-subscription-proxy-{key}"))
            .join("run");
        assert_eq!(dir, expected, "dir: {}", dir.display());
        let longest = dir.join(format!("{}{}", "0".repeat(32), ".sock"));
        assert!(
            longest.as_os_str().len() <= 107,
            "longest: {}",
            longest.display()
        );
    }

    /// A writer that collects the formatted lines of a subscriber into a
    /// shared buffer, for the log assertions of the tests below.
    #[derive(Clone)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
        type Writer = CapturedLog;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A state directory whose path is too long, and the fallback
    /// directory that the short-directory rule uses for it — below /tmp,
    /// the last candidate, so the tests do not depend on the length of
    /// `TMPDIR` (review 2026-12-17).
    fn long_state_dir(key: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base = std::env::temp_dir();
        let mut pad = String::from("csp-check-");
        while base.join(&pad).as_os_str().len() < 90 {
            pad.push('x');
        }
        let state = base.join(&pad);
        let fallback = std::path::PathBuf::from("/tmp")
            .join(format!("claude-subscription-proxy-{key}"))
            .join("run");
        (state, fallback)
    }

    #[test]
    fn socket_dir_sets_the_mode_on_an_existing_directory_of_the_same_owner() {
        use std::os::unix::fs::PermissionsExt;
        // A key of this test alone: the socket_dir tests run in parallel,
        // and a shared key would share one temp directory. The guard
        // removes the directory when the test ends, also on a panic —
        // without it every run left the directory below /tmp behind.
        let key = "1a2b3c4d5e6f7081";
        let _guard = ShortDirGuard::for_key(key);
        let (state, expected) = long_state_dir(key);
        // The directories of an old deployment: parent and run created
        // 0755 by this test's user, so group and other can look into
        // both — the parent would even name every socket in its listing.
        let parent = expected.parent().expect("the parent");
        let _ = std::fs::remove_dir_all(parent);
        std::fs::create_dir_all(&expected).expect("pre-create the fallback directory");
        for directory in [parent, &expected] {
            let before = std::fs::metadata(directory)
                .expect("the directory must exist")
                .permissions()
                .mode()
                & 0o777;
            assert!(
                before & 0o007 != 0,
                "the precondition needs other-readable bits, got {before:o} (a private umask would skip this test's point)"
            );
        }

        let dir = socket_dir_for(&state, key, effective_uid(), std::path::Path::new("/tmp"))
            .expect("a candidate carries the decision")
            .expect("the directory of the own user must be usable");
        assert_eq!(dir, expected);
        // The parent and the run directory both come out 0700.
        for directory in [parent, &expected] {
            let after = std::fs::metadata(directory)
                .expect("the directory must exist")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(after, 0o700, "the mode after the call: {after:o}");
        }
    }

    #[test]
    fn the_refusal_writes_one_error_line() {
        // A key of this test alone: the socket_dir tests run in parallel,
        // and a shared key would share one temp directory. The guard
        // removes the directory when the test ends, also on a panic —
        // without it every run left the directory below /tmp behind.
        let key = "2b3c4d5e6f708192";
        let _guard = ShortDirGuard::for_key(key);
        let (state, expected) = long_state_dir(key);
        // The directory exists and belongs to this user; the check below
        // runs with a foreign id, so the refusal fires.
        std::fs::create_dir_all(&expected).expect("pre-create the fallback directory");

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturedLog(Arc::clone(&buffer)))
            .with_ansi(false)
            .with_target(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let error = socket_dir_for(
                &state,
                key,
                effective_uid().wrapping_add(1),
                std::path::Path::new("/tmp"),
            )
            .expect("a candidate carries the decision")
            .expect_err("a directory of another owner must be refused");
            assert_eq!(
                error,
                format!(
                    "the socket directory has another owner: {}",
                    expected.display()
                )
            );
        });

        // One ERROR line, with the message and the path of the contract.
        let captured = String::from_utf8_lossy(
            &buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
        .into_owned();
        assert!(captured.contains("ERROR"), "captured: {captured}");
        assert!(
            captured.contains("the socket directory has another owner"),
            "captured: {captured}"
        );
        assert!(
            captured.contains(&expected.display().to_string()),
            "captured: {captured}"
        );
        assert_eq!(
            captured.matches("ERROR").count(),
            1,
            "exactly one ERROR line: {captured}"
        );
    }

    #[test]
    fn socket_dir_creates_the_short_directory_with_mode_0700() {
        // A state directory whose path is too long, so the fallback below
        // the temp directory is used. A previous run of the test may have
        // left the directory: the guard removes it first, so the mode
        // below is the one of this creation.
        let base = std::env::temp_dir();
        let mut pad = String::from("csp-mode-");
        while base.join(&pad).as_os_str().len() < 90 {
            pad.push('x');
        }
        let state = base.join(&pad);
        // A key of this test alone: the socket_dir tests run in parallel,
        // and a shared key would share one short directory.
        let key = "c1d2e3f4a5b60718";
        let _guard = ShortDirGuard::for_key(key);
        let expected = expected_fallback(key);
        let dir = socket_dir(&state, key).expect("the directory must be usable");
        assert_eq!(dir, expected);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir)
            .expect("the directory must exist")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "the mode of the short directory: {mode:o}");
    }

    #[test]
    fn socket_dir_refuses_a_directory_of_another_owner() {
        // A state directory whose path is too long: the fallback below
        // the temp directory is used, and the ownership check compares
        // against the given id. The foreign id here needs no second user:
        // the check itself is what the test drives.
        let base = std::env::temp_dir();
        let mut pad = String::from("csp-owner-");
        while base.join(&pad).as_os_str().len() < 90 {
            pad.push('x');
        }
        let state = base.join(&pad);
        // A key of this test alone: the socket_dir tests run in parallel,
        // and a shared key would share one short directory.
        let key = "d1e2f3a4b5c60718";
        let _guard = ShortDirGuard::for_key(key);
        let expected = expected_fallback(key);

        // The directory of this process: usable.
        let mine = socket_dir_for(&state, key, effective_uid(), std::path::Path::new("/tmp"))
            .expect("a candidate carries the decision")
            .expect("the directory of the own user must be usable");
        assert_eq!(mine, expected);
        assert!(owned_by(&expected, effective_uid()));
        assert!(!owned_by(&expected, effective_uid().wrapping_add(1)));

        // The same directory as the property of another id: refused, with
        // the error line of the contract.
        let error = socket_dir_for(
            &state,
            key,
            effective_uid().wrapping_add(1),
            std::path::Path::new("/tmp"),
        )
        .expect("a candidate carries the decision")
        .expect_err("a directory of another owner must be refused");
        assert_eq!(
            error,
            format!(
                "the socket directory has another owner: {}",
                expected.display()
            )
        );
    }

    #[test]
    fn sanitize_round_trip() {
        // The names of `ToolNameSanitization.test_round_trip` of today.
        for name in [
            "read",
            "shell",
            "doc-lib_find_files",
            "hindsight_search_pages",
            "weird name.with!stuff",
        ] {
            let sanitized = sanitize_tool_name(name);
            // Sanitized names are MCP-legal ...
            assert!(
                sanitized
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric()
                        || character == '_'
                        || character == '-'),
                "sanitized name is MCP-legal: {name} -> {sanitized}"
            );
            // ... and map back through the same map the proxy builds.
            let name_map = HashMap::from([(sanitized.clone(), name.to_string())]);
            assert_eq!(name_map.get(&sanitized).map(String::as_str), Some(name));
        }
    }

    #[test]
    fn translate_strips_prefix_and_maps_name() {
        // The input of `RelayTranslation.test_translate_strips_prefix_and_maps_name`.
        let mut message = json!({
            "content": [
                { "type": "text", "text": "I'll check." },
                { "type": "tool_use", "id": "toolu_1",
                  "name": "mcp__relay__doc_lib_find_files", "input": { "q": "x" } },
            ],
            "stop_reason": Value::Null,
        });
        let name_map = HashMap::from([(
            "doc_lib_find_files".to_string(),
            "doc-lib_find_files".to_string(),
        )]);
        translate_relay_message(&mut message, &name_map);
        assert_eq!(message["content"][1]["name"], "doc-lib_find_files");
        // The input rides unchanged.
        assert_eq!(message["content"][1]["input"], json!({ "q": "x" }));
        assert_eq!(message["stop_reason"], "tool_use");
    }

    #[test]
    fn translate_final_answer_keeps_text() {
        // The input of `RelayTranslation.test_translate_final_answer_keeps_text`.
        let mut message = json!({
            "content": [{ "type": "text", "text": "done" }],
            "stop_reason": Value::Null,
        });
        translate_relay_message(&mut message, &HashMap::new());
        // The text block rides unchanged.
        assert_eq!(message["content"][0]["text"], "done");
        // The end_turn half of today's translation belongs to
        // `fill_stop_reason` in v2; the collect path calls it after the
        // translation.
        fill_stop_reason(&mut message);
        assert_eq!(message["stop_reason"], "end_turn");
    }

    #[test]
    fn message_has_relay_calls_detects_relay_calls() {
        // The inputs of `RelayTranslation.test_message_has_relay_calls`;
        // the function reads the content array, so the `None` message of
        // today is an empty slice here.
        let yes = [json!({
            "type": "tool_use", "id": "t", "name": "mcp__relay__read", "input": {}
        })];
        let no = [json!({
            "type": "tool_use", "id": "t", "name": "Task", "input": {}
        })];
        assert!(message_has_relay_calls(&yes));
        assert!(!message_has_relay_calls(&no));
        assert!(!message_has_relay_calls(&[]));
    }

    #[test]
    fn mcp_config_and_name_map() {
        // The tools of `RelayMcpConfig.test_config_and_name_map` of today.
        let tools = [
            ToolDefinition {
                name: "read".to_string(),
                description: Some("Read a file".to_string()),
                input_schema: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                }),
            },
            ToolDefinition {
                name: "doc-lib_search".to_string(),
                description: Some("Search docs".to_string()),
                input_schema: json!({ "type": "object" }),
            },
        ];
        let relay_tools = RelayTools::new(&tools);

        // The `--mcp-config` JSON names the server `relay` with the
        // subcommand `relay` of the binary and the socket path.
        let config: Value = serde_json::from_str(&mcp_config_json(
            "/usr/local/bin/claude-subscription-proxy",
            "/run/1a2b3c4d.sock",
        ))
        .expect("the config parses");
        let server = &config["mcpServers"][MCP_SERVER_NAME];
        assert_eq!(
            server["command"],
            "/usr/local/bin/claude-subscription-proxy"
        );
        assert_eq!(server["args"], json!(["relay", "/run/1a2b3c4d.sock"]));

        // Hyphens are MCP-legal: these names map to themselves.
        assert_eq!(
            relay_tools
                .name_map()
                .get("doc-lib_search")
                .map(String::as_str),
            Some("doc-lib_search")
        );
        assert_eq!(
            relay_tools.name_map().get("read").map(String::as_str),
            Some("read")
        );
    }

    #[test]
    fn name_map_for_invalid_characters() {
        // The input of `RelayMcpConfig.test_name_map_for_invalid_characters`.
        let tools = [ToolDefinition {
            name: "weird name.with!stuff".to_string(),
            description: Some("x".to_string()),
            input_schema: json!({}),
        }];
        let relay_tools = RelayTools::new(&tools);
        assert!(
            relay_tools.name_map().keys().all(|key| !key.contains(' ')),
            "no space in a sanitized key: {:?}",
            relay_tools.name_map()
        );
        assert_eq!(
            relay_tools
                .name_map()
                .get("weird_name_with_stuff")
                .map(String::as_str),
            Some("weird name.with!stuff")
        );
    }

    #[test]
    fn tools_list_entry_has_the_size_annotation() {
        let tools = [ToolDefinition {
            name: "doc-lib_find_files".to_string(),
            description: Some("Find files by a glob.".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": { "pattern": { "type": "string" } },
                "required": ["pattern"],
            }),
        }];
        let relay_tools = RelayTools::new(&tools);
        // The exact entry of 04-03-relay.example.md, byte for byte.
        assert_eq!(
            serde_json::to_string(&relay_tools.entries()[0]).expect("serialize"),
            concat!(
                r#"{"name":"doc-lib_find_files","description":"Find files by a glob.","#,
                r#""inputSchema":{"type":"object","properties":{"pattern":{"type":"string"}},"required":["pattern"]},"#,
                r#""_meta":{"anthropic/maxResultSizeChars":500000}}"#
            )
        );
    }

    #[test]
    fn a_name_cut_to_64_characters() {
        let long = "a".repeat(80);
        assert_eq!(sanitize_tool_name(&long).len(), 64);
        // Characters, not bytes: every replaced multi-byte character is one
        // character of the result, so the result stays below the limit of
        // the MCP tool name.
        let multi_byte = "ä".repeat(80);
        assert_eq!(sanitize_tool_name(&multi_byte).len(), 64);
    }

    #[test]
    fn an_empty_name_becomes_tool() {
        // A name that sanitizes to nothing still needs a tool name.
        assert_eq!(sanitize_tool_name(""), "tool");
    }

    /// The socket task of a flat run, over a real socket in a temporary
    /// directory: the handshake gets its answers through the shim functions,
    /// and a `tools/call` sends its signal on the channel instead of an
    /// answer.
    #[tokio::test]
    async fn flat_socket_answers_the_handshake_and_signals_calls() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("run").join("test.sock");
        let listener = Arc::new(crate::shim::bind_socket(&path).expect("the bind must work"));
        let tools = Arc::new(RelayTools::new(&[ToolDefinition {
            name: "read".to_string(),
            description: Some("Read a file".to_string()),
            input_schema: json!({ "type": "object" }),
        }]));
        let (calls_tx, mut calls_rx) = tokio::sync::mpsc::channel(4);
        let task = serve_flat_socket(Arc::clone(&listener), tools, calls_tx);

        let mut stream = tokio::net::UnixStream::connect(&path)
            .await
            .expect("the shim must connect");

        // The handshake: `initialize` echoes the version, `tools/list`
        // names the sanitized tool with the size annotation.
        write_line_to(&mut stream, r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#).await;
        let answer = read_line_from(&mut stream).await;
        assert!(
            answer.contains(r#""protocolVersion":"2024-11-05""#),
            "initialize answer: {answer}"
        );
        write_line_to(
            &mut stream,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        )
        .await;
        let answer = read_line_from(&mut stream).await;
        // The entry carries the sanitized name; the prefix is the CLI's.
        assert!(
            answer.contains(r#""name":"read""#),
            "tools/list answer: {answer}"
        );
        assert!(
            answer.contains("anthropic/maxResultSizeChars"),
            "the size annotation rides: {answer}"
        );

        // A `tools/call` gets no answer line, but signals the runner.
        write_line_to(&mut stream, r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read","arguments":{}}}"#).await;
        // The message type is the unit: the arrival itself is the signal.
        tokio::time::timeout(std::time::Duration::from_secs(2), calls_rx.recv())
            .await
            .expect("the signal must arrive in time")
            .expect("the channel must carry the call");

        // No answer line followed the call: the next line on the socket is
        // the answer of the ping below, not one for the call.
        write_line_to(&mut stream, r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).await;
        let answer = read_line_from(&mut stream).await;
        assert!(answer.contains(r#""id":3"#), "the ping answers: {answer}");

        // The run is over: the route ends the accept loop through the
        // handle. (Dropping the listener alone would not end it — the
        // accept loop holds its own clone of the `Arc`.)
        task.abort();
        let _ = task.await;
    }

    /// Write one JSON-RPC line to the socket: the payload, the newline that
    /// frames it, then the flush.
    async fn write_line_to(stream: &mut tokio::net::UnixStream, line: &str) {
        use tokio::io::AsyncWriteExt;
        stream
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("the line must write");
        stream.flush().await.expect("the line must flush");
    }

    /// Read one line from the socket, bounded by two seconds, as plain
    /// text. Every read is bounded, so a missing answer fails the test
    /// instead of hanging it.
    async fn read_line_from(stream: &mut tokio::net::UnixStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            // One byte at a time keeps the test free of a line-buffer
            // state machine; the answers are short.
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                stream.read_exact(&mut byte),
            )
            .await
            .expect("the answer must arrive in time")
            .expect("the answer must read");
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        String::from_utf8(line).expect("the answer is UTF-8")
    }

    // ---- 2.3.1: the conversion of a tool result ----

    /// An expected call of the fixtures, with the canonical form of the
    /// given input.
    fn expected_call(id: &str, name: &str, input: Value) -> ExpectedCall {
        ExpectedCall {
            tool_use_id: id.to_string(),
            sanitized_name: name.to_string(),
            canonical_input: crate::matching::canonical_json(&input),
        }
    }

    /// A `tools/call` of the CLI with the number id 1.
    fn relay_call(name: &str, arguments: Value) -> RelayCall {
        relay_call_with_id(&json!(1), name, arguments)
    }

    /// A `tools/call` of the CLI with the given JSON-RPC id.
    fn relay_call_with_id(id: &Value, name: &str, arguments: Value) -> RelayCall {
        RelayCall {
            json_rpc_id: id.clone(),
            name: name.to_string(),
            arguments,
        }
    }

    /// A successful `tool_result` block with the given content.
    fn result_block(id: &str, content: Value) -> ToolResultBlock {
        ToolResultBlock {
            tool_use_id: id.to_string(),
            is_error: false,
            content,
        }
    }

    /// The relay view of one session tool named `read`, as every session
    /// of the tests below carries it.
    fn one_tool() -> Arc<RelayTools> {
        Arc::new(RelayTools::new(&[ToolDefinition {
            name: "read".to_string(),
            description: None,
            input_schema: json!({ "type": "object" }),
        }]))
    }

    /// An exchange with the given expected calls and the `read` tool.
    fn exchange(expected: Vec<ExpectedCall>) -> RelayExchange {
        RelayExchange::new(expected, one_tool())
    }

    #[test]
    fn a_string_becomes_one_text_block() {
        // The first row of the conversion table, with the content of the
        // first `tools/call` example.
        let converted =
            convert_tool_result(&result_block("toolu_1", json!("docs/a.md\ndocs/b.md")));
        assert_eq!(
            converted,
            json!({
                "content": [{ "type": "text", "text": "docs/a.md\ndocs/b.md" }],
                "isError": false,
            })
        );
    }

    #[test]
    fn text_and_image_blocks_become_mcp_content() {
        // The second row: every text block passes, every image block
        // becomes the MCP image shape with `data` and `mimeType`.
        let content = json!([
            { "type": "text", "text": "screenshot.png" },
            { "type": "image", "source": { "type": "base64",
              "media_type": "image/png", "data": "aGVsbG8=" } },
        ]);
        let converted = convert_tool_result(&result_block("toolu_1", content));
        assert_eq!(
            converted,
            json!({
                "content": [
                    { "type": "text", "text": "screenshot.png" },
                    { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
                ],
                "isError": false,
            })
        );
    }

    #[test]
    fn an_absent_content_becomes_an_empty_text_block() {
        // The third row: absent content arrives as `Value::Null`
        // (`matching::tool_result_of`), and an empty array reads the same.
        let absent = convert_tool_result(&result_block("toolu_1", Value::Null));
        assert_eq!(absent["content"], json!([{ "type": "text", "text": "" }]));
        let empty = convert_tool_result(&result_block("toolu_1", json!([])));
        assert_eq!(empty["content"], json!([{ "type": "text", "text": "" }]));
        assert_eq!(empty["isError"], false);
    }

    #[test]
    fn an_error_result_gets_the_marker_line() {
        // The error row: the first text block starts with the marker line
        // and a newline, and `isError` stays `false` (D9).
        let block = ToolResultBlock {
            tool_use_id: "toolu_1".to_string(),
            is_error: true,
            content: json!("ENOENT: no such file or directory"),
        };
        let converted = convert_tool_result(&block);
        // The exact answer of the error example, byte for byte.
        assert_eq!(
            serde_json::to_string(&converted).expect("the result serializes"),
            r#"{"content":[{"type":"text","text":"[tool error]\nENOENT: no such file or directory"}],"isError":false}"#
        );
    }

    #[test]
    fn an_error_result_without_text_gets_the_marker_first() {
        // An image-only error result: the marker text block comes first.
        let block = ToolResultBlock {
            tool_use_id: "toolu_1".to_string(),
            is_error: true,
            content: json!([
                { "type": "image", "source": { "type": "base64",
                  "media_type": "image/png", "data": "aGVsbG8=" } },
            ]),
        };
        let converted = convert_tool_result(&block);
        let content = converted["content"].as_array().expect("the content array");
        assert_eq!(content.len(), 2);
        assert_eq!(
            content[0],
            json!({ "type": "text", "text": "[tool error]" })
        );
        assert_eq!(content[1]["type"], "image");
    }

    #[test]
    fn every_result_has_is_error_false() {
        // Success and error alike: the CLI cuts an error result above
        // about 11,000 characters, so the marker line is the safe error
        // form and `isError` stays `false`.
        let success = convert_tool_result(&result_block("toolu_1", json!("ok")));
        assert_eq!(success["isError"], false);
        let failure = convert_tool_result(&ToolResultBlock {
            tool_use_id: "toolu_1".to_string(),
            is_error: true,
            content: json!("nope"),
        });
        assert_eq!(failure["isError"], false);
    }

    #[test]
    fn a_block_of_another_type_is_left_out() {
        // A `document` block never reaches the conversion
        // (`matching::classify_tail` makes such a tail `Other`); when it
        // happens anyway, it is left out and the function stays total.
        let content = json!([
            { "type": "document", "source": { "type": "base64",
              "media_type": "application/pdf", "data": "" } },
            { "type": "text", "text": "still here" },
        ]);
        let converted = convert_tool_result(&result_block("toolu_1", content));
        assert_eq!(
            converted["content"],
            json!([{ "type": "text", "text": "still here" }])
        );
        // An image block without a base64 source: an empty `data`, no
        // panic.
        let without_source =
            convert_tool_result(&result_block("toolu_1", json!([{ "type": "image" }])));
        assert_eq!(
            without_source["content"][0],
            json!({ "type": "image", "data": "", "mimeType": "" })
        );
    }

    // ---- 2.3.2: the size limits ----

    #[test]
    fn text_at_the_limit_is_accepted() {
        // Exactly 500,000 characters: the limit is "above", so this
        // result stores and answers.
        let text = "a".repeat(MAX_RESULT_CHARS);
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        relay_exchange
            .store_results(&[result_block("toolu_1", json!(text.clone()))])
            .expect("the result at the limit stores");
        let outcome = relay_exchange.on_tools_call(&relay_call("read", json!({})));
        let CallOutcome::Answer(line) = outcome else {
            panic!("the call answers, got {outcome:?}");
        };
        assert!(line.contains(text.as_str()), "the answer carries the text");
        // Characters, not bytes: 250,001 two-byte characters are 500,002
        // bytes and stay below the limit.
        let multi_byte = "ä".repeat(250_001);
        relay_exchange
            .store_results(&[result_block("toolu_1", json!(multi_byte))])
            .expect("characters are counted, not bytes");
    }

    #[test]
    fn text_above_the_limit_is_oversize() {
        // 500,001 characters: above the limit, reason `oversize`.
        let text = "a".repeat(MAX_RESULT_CHARS + 1);
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        let error = relay_exchange
            .store_results(&[result_block("toolu_1", json!(text))])
            .expect_err("the result above the limit is oversize");
        assert_eq!(error, FallbackReason::Oversize);
    }

    #[test]
    fn images_at_the_limit_are_accepted() {
        // Exactly 32 images: 32 stay below the 100,000 tokens (D9).
        let image = json!({ "type": "image", "source": { "type": "base64",
            "media_type": "image/png", "data": "aGVsbG8=" } });
        let content: Vec<Value> = std::iter::repeat_n(image, MAX_RESULT_IMAGES).collect();
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        relay_exchange
            .store_results(&[result_block("toolu_1", Value::Array(content))])
            .expect("32 images store");
    }

    #[test]
    fn images_above_the_limit_are_oversize() {
        // 33 images: above the limit (D9).
        let image = json!({ "type": "image", "source": { "type": "base64",
            "media_type": "image/png", "data": "aGVsbG8=" } });
        let content: Vec<Value> = std::iter::repeat_n(image, MAX_RESULT_IMAGES + 1).collect();
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        let error = relay_exchange
            .store_results(&[result_block("toolu_1", Value::Array(content))])
            .expect_err("33 images are oversize");
        assert_eq!(error, FallbackReason::Oversize);
    }

    #[test]
    fn nothing_is_stored_when_one_result_is_oversize() {
        // The check runs over every result before anything is stored: a
        // good result next to an oversize one stores neither, and no call
        // is answered.
        let mut relay_exchange = exchange(vec![
            expected_call("toolu_1", "read", json!({ "path": "a" })),
            expected_call("toolu_2", "read", json!({ "path": "b" })),
        ]);
        let good = result_block("toolu_1", json!("fine"));
        let big = result_block("toolu_2", json!("a".repeat(MAX_RESULT_CHARS + 1)));
        let error = relay_exchange
            .store_results(&[good, big])
            .expect_err("the oversize result fails the whole continuation");
        assert_eq!(error, FallbackReason::Oversize);
        assert!(
            relay_exchange.results.is_empty(),
            "no result of the continuation is in the buffer"
        );
        // The call of the good result waits: nothing was delivered.
        assert_eq!(
            relay_exchange.on_tools_call(&relay_call("read", json!({ "path": "a" }))),
            CallOutcome::Wait
        );
    }

    // ---- 2.3.3: the result buffer and the matching rule ----

    #[test]
    fn parallel_dispatch_in_reverse_order() {
        // The dispatch order of the CLI is not documented
        // (04-03-relay.example.md): the call of the second block arrives
        // first, and each call gets its own result.
        let mut relay_exchange = exchange(vec![
            expected_call("toolu_1", "read", json!({ "path": "a" })),
            expected_call("toolu_2", "read", json!({ "path": "b" })),
        ]);
        relay_exchange
            .store_results(&[
                result_block("toolu_1", json!("result one")),
                result_block("toolu_2", json!("result two")),
            ])
            .expect("the results store");
        // The second block's call first: it matches the second expected
        // call, the first unmatched one with its name and arguments.
        let outcome = relay_exchange.on_tools_call(&relay_call("read", json!({ "path": "b" })));
        let CallOutcome::Answer(line) = outcome else {
            panic!("the second call answers at once, got {outcome:?}");
        };
        assert!(
            line.contains("result two"),
            "the answer of the second call: {line}"
        );
        // The first block's call: its own result.
        let outcome = relay_exchange.on_tools_call(&relay_call("read", json!({ "path": "a" })));
        let CallOutcome::Answer(line) = outcome else {
            panic!("the first call answers too, got {outcome:?}");
        };
        assert!(
            line.contains("result one"),
            "the answer of the first call: {line}"
        );
        assert!(relay_exchange.all_answered());
    }

    #[test]
    fn sequential_dispatch() {
        // One call at a time: the CLI waits for each answer before it
        // asks for the next result.
        let mut relay_exchange = exchange(vec![
            expected_call("toolu_1", "read", json!({ "path": "a" })),
            expected_call("toolu_2", "read", json!({ "path": "b" })),
        ]);
        relay_exchange
            .store_results(&[
                result_block("toolu_1", json!("one")),
                result_block("toolu_2", json!("two")),
            ])
            .expect("the results store");
        let outcome = relay_exchange.on_tools_call(&relay_call("read", json!({ "path": "a" })));
        let CallOutcome::Answer(first) = outcome else {
            panic!("the first call answers, got {outcome:?}");
        };
        assert!(first.contains("one"));
        assert!(!relay_exchange.all_answered(), "one call is still open");
        let outcome = relay_exchange.on_tools_call(&relay_call("read", json!({ "path": "b" })));
        let CallOutcome::Answer(second) = outcome else {
            panic!("the second call answers, got {outcome:?}");
        };
        assert!(second.contains("two"));
        assert!(relay_exchange.all_answered());
    }

    #[test]
    fn identical_calls_take_the_first_unmatched_each() {
        // Two identical expected calls with different results: the first
        // call takes the first expected call, the second one the second.
        // (Known limit: parallel dispatch of two identical calls can swap
        // the results.)
        let mut relay_exchange = exchange(vec![
            expected_call("toolu_1", "read", json!({ "path": "a" })),
            expected_call("toolu_2", "read", json!({ "path": "a" })),
        ]);
        relay_exchange
            .store_results(&[
                result_block("toolu_1", json!("result 1")),
                result_block("toolu_2", json!("result 2")),
            ])
            .expect("the results store");
        let outcome = relay_exchange.on_tools_call(&relay_call_with_id(
            &json!(1),
            "read",
            json!({ "path": "a" }),
        ));
        let CallOutcome::Answer(first) = outcome else {
            panic!("the first call answers, got {outcome:?}");
        };
        assert!(first.contains("result 1"), "the first call: {first}");
        let outcome = relay_exchange.on_tools_call(&relay_call_with_id(
            &json!(2),
            "read",
            json!({ "path": "a" }),
        ));
        let CallOutcome::Answer(second) = outcome else {
            panic!("the second call answers, got {outcome:?}");
        };
        assert!(second.contains("result 2"), "the second call: {second}");
        // A third identical call takes no expected call: both are
        // claimed, and the response is not complete.
        assert_eq!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(3),
                "read",
                json!({ "path": "a" })
            )),
            CallOutcome::Wait
        );
    }

    #[test]
    fn a_call_before_its_block_waits() {
        // The call of a block whose event has not arrived: the exchange
        // holds no expected call for it, the name is a tool of the
        // session, and the response is not complete — the call waits.
        let mut relay_exchange = exchange(vec![]);
        assert_eq!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(1),
                "read",
                json!({ "path": "a" })
            )),
            CallOutcome::Wait
        );
        // The block event arrived: the loop builds the exchange of the
        // response and re-feeds the held call into it. The re-fed call
        // matches the first unmatched expected call with its name and
        // arguments, and gets its result from the buffer.
        let mut relay_exchange = exchange(vec![expected_call(
            "toolu_1",
            "read",
            json!({ "path": "a" }),
        )]);
        relay_exchange
            .store_results(&[result_block("toolu_1", json!("the file"))])
            .expect("the result stores");
        let outcome = relay_exchange.on_tools_call(&relay_call_with_id(
            &json!(1),
            "read",
            json!({ "path": "a" }),
        ));
        let CallOutcome::Answer(line) = outcome else {
            panic!("the re-fed call matches, got {outcome:?}");
        };
        assert!(line.contains("the file"), "the answer: {line}");
    }

    #[test]
    fn a_matched_call_without_its_result_waits() {
        // The call matches its block before the continuation arrived: it
        // claims the expected call and waits. The next identical call
        // does not take the claimed expected call.
        let mut relay_exchange = exchange(vec![expected_call(
            "toolu_1",
            "read",
            json!({ "path": "a" }),
        )]);
        assert_eq!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(1),
                "read",
                json!({ "path": "a" })
            )),
            CallOutcome::Wait
        );
        assert_eq!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(2),
                "read",
                json!({ "path": "a" })
            )),
            CallOutcome::Wait,
            "the claimed expected call is not taken twice"
        );
        // The result arrives: the loop re-feeds the held call, and it
        // finds its own claim and its result.
        relay_exchange
            .store_results(&[result_block("toolu_1", json!("late but there"))])
            .expect("the result stores");
        let outcome = relay_exchange.on_tools_call(&relay_call_with_id(
            &json!(1),
            "read",
            json!({ "path": "a" }),
        ));
        let CallOutcome::Answer(line) = outcome else {
            panic!("the held call gets its result, got {outcome:?}");
        };
        assert!(line.contains("late but there"), "the answer: {line}");
    }

    #[test]
    fn an_unknown_tool_is_an_error() {
        // A name that is neither among the expected calls nor a tool of
        // the session: the error line -32602 (04-03-relay.example.md).
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        let outcome = relay_exchange.on_tools_call(&relay_call("write", json!({})));
        let CallOutcome::UnknownTool(line) = outcome else {
            panic!("the unknown tool is an error, got {outcome:?}");
        };
        assert_eq!(
            line,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"unknown tool: write"}}"#
        );
    }

    #[test]
    fn a_late_call_after_the_complete_response() {
        // The response is complete and no expected call matches: the call
        // is late, and the loop does not answer it (the session ends with
        // `unrelayed`, detail `late_call`).
        let mut relay_exchange = exchange(vec![expected_call(
            "toolu_1",
            "read",
            json!({ "path": "a" }),
        )]);
        relay_exchange.response_complete();
        // Another call of the same tool with other arguments matches
        // nothing.
        assert_eq!(
            relay_exchange.on_tools_call(&relay_call("read", json!({ "path": "z" }))),
            CallOutcome::Late
        );
        // A call that matches the expected call is not late: the results
        // of the calls usually arrive after the completion, and the call
        // answers from the buffer.
        relay_exchange
            .store_results(&[result_block("toolu_1", json!("still mine"))])
            .expect("the result stores");
        let outcome = relay_exchange.on_tools_call(&relay_call_with_id(
            &json!(5),
            "read",
            json!({ "path": "a" }),
        ));
        let CallOutcome::Answer(line) = outcome else {
            panic!("a call that matches a block is not late, got {outcome:?}");
        };
        assert!(line.contains("still mine"), "the answer: {line}");
    }

    #[test]
    fn a_result_with_an_unknown_id_is_a_mismatch() {
        // A `tool_use_id` the response never produced: the continuation
        // does not answer the calls of this response, and nothing is
        // stored.
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        let error = relay_exchange
            .store_results(&[result_block("toolu_other", json!("nope"))])
            .expect_err("an unknown id is a mismatch");
        assert_eq!(error, FallbackReason::Mismatch);
        assert!(
            relay_exchange.results.is_empty(),
            "the unknown result is not in the buffer"
        );
    }

    #[test]
    fn the_answer_carries_the_id_of_the_call() {
        // The answer echoes the id of the call, a number and a string
        // alike, in the exact shape of 04-03-relay.example.md.
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        relay_exchange
            .store_results(&[result_block("toolu_1", json!("42"))])
            .expect("the result stores");
        let outcome =
            relay_exchange.on_tools_call(&relay_call_with_id(&json!(7), "read", json!({})));
        let CallOutcome::Answer(line) = outcome else {
            panic!("the call answers, got {outcome:?}");
        };
        assert_eq!(
            line,
            r#"{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"42"}],"isError":false}}"#
        );
        // A string id comes back as a string.
        let mut relay_exchange = exchange(vec![expected_call("toolu_1", "read", json!({}))]);
        relay_exchange
            .store_results(&[result_block("toolu_1", json!("42"))])
            .expect("the result stores");
        let outcome =
            relay_exchange.on_tools_call(&relay_call_with_id(&json!("abc"), "read", json!({})));
        let CallOutcome::Answer(line) = outcome else {
            panic!("the call answers, got {outcome:?}");
        };
        assert_eq!(
            line,
            r#"{"jsonrpc":"2.0","id":"abc","result":{"content":[{"type":"text","text":"42"}],"isError":false}}"#
        );
    }

    #[test]
    fn all_answered_after_every_call() {
        // The flag turns only when every expected call was asked for and
        // its answer went out — stored results alone do not count.
        let mut relay_exchange = exchange(vec![
            expected_call("toolu_1", "read", json!({ "path": "a" })),
            expected_call("toolu_2", "read", json!({ "path": "b" })),
        ]);
        assert!(!relay_exchange.all_answered());
        relay_exchange
            .store_results(&[
                result_block("toolu_1", json!("one")),
                result_block("toolu_2", json!("two")),
            ])
            .expect("the results store");
        assert!(
            !relay_exchange.all_answered(),
            "stored results are not answers on the way"
        );
        assert!(matches!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(1),
                "read",
                json!({ "path": "a" })
            )),
            CallOutcome::Answer(_)
        ));
        assert!(!relay_exchange.all_answered(), "one call is still open");
        assert!(matches!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(2),
                "read",
                json!({ "path": "b" })
            )),
            CallOutcome::Answer(_)
        ));
        assert!(relay_exchange.all_answered());
    }

    /// The socket task of a session, over a real socket in a temporary
    /// directory: the handshake is answered through the shim functions, a
    /// `tools/call` reaches the loop as the parsed `RelayCall`, the answer
    /// of the loop is written back to the shim, and an unknown method gets
    /// the method-not-found error. The serving of the connection ends with
    /// the connection (the stream goes); the accept task holds the
    /// listener, so its owner ends it through the handle, as `SocketGuard`
    /// ends the accept task of a flat run.
    #[tokio::test]
    async fn the_session_socket_pipes_calls_and_answers() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("run").join("session.sock");
        let listener = crate::shim::bind_socket(&path).expect("the bind must work");
        let tools = Arc::new(RelayTools::new(&[ToolDefinition {
            name: "read".to_string(),
            description: Some("Read a file".to_string()),
            input_schema: json!({ "type": "object" }),
        }]));
        let (calls_tx, mut calls_rx) = tokio::sync::mpsc::channel(4);
        let (answers_tx, answers_rx) = tokio::sync::mpsc::channel(4);
        let task = serve_session_socket(listener, tools, calls_tx, answers_rx);

        let mut stream = tokio::net::UnixStream::connect(&path)
            .await
            .expect("the shim must connect");

        // The handshake: `initialize` echoes the requested version.
        write_line_to(&mut stream, r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#).await;
        let answer = read_line_from(&mut stream).await;
        assert!(
            answer.contains(r#""protocolVersion":"2025-06-18""#),
            "the initialize answer: {answer}"
        );

        // A `tools/call` is not answered on the socket: it reaches the
        // loop as the parsed call.
        write_line_to(&mut stream, r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read","arguments":{"path":"a"}}}"#).await;
        let call = tokio::time::timeout(std::time::Duration::from_secs(2), calls_rx.recv())
            .await
            .expect("the call must arrive in time")
            .expect("the channel must carry the call");
        assert_eq!(call.json_rpc_id, json!(2));
        assert_eq!(call.name, "read");
        assert_eq!(call.arguments, json!({ "path": "a" }));

        // The answer of the loop comes back on the answers channel and is
        // written to the shim.
        answers_tx
            .send((
                call.json_rpc_id.clone(),
                r#"{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"a"}],"isError":false}}"#
                    .to_string(),
            ))
            .await
            .expect("the answer must send");
        let answer = read_line_from(&mut stream).await;
        assert!(
            answer.contains(r#""id":2"#) && answer.contains(r#""content""#),
            "the answer of the loop: {answer}"
        );

        // An unknown method gets the error line of `handle_json_rpc_line`.
        write_line_to(
            &mut stream,
            r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#,
        )
        .await;
        let answer = read_line_from(&mut stream).await;
        assert!(
            answer.contains("-32601") && answer.contains("method not found"),
            "the error line: {answer}"
        );

        // The end: the shim hangs up (the stream goes), the owner ends the
        // accept task through its handle, and no process stays behind.
        drop(stream);
        drop(answers_tx);
        task.abort();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), task).await;
    }

    // ---- 2.3.4: the denied call and the late block ----

    #[test]
    fn a_denied_call_leaves_the_exchange_unanswered() {
        // The CLI denied the second call: it wrote its own `user` event
        // with a `tool_result` for the relay `tool_use` id (the tracker's
        // `DeniedCall`) and never asked for the result. The exchange saw
        // one `tools/call` only, so one answer is on the way and the
        // exchange stays unanswered — the loop ends the session with
        // `unrelayed`.
        let mut relay_exchange = exchange(vec![
            expected_call("toolu_1", "read", json!({ "path": "a" })),
            expected_call("toolu_2", "read", json!({ "path": "b" })),
        ]);
        relay_exchange
            .store_results(&[
                result_block("toolu_1", json!("one")),
                result_block("toolu_2", json!("two")),
            ])
            .expect("the results store");
        assert!(matches!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(1),
                "read",
                json!({ "path": "a" })
            )),
            CallOutcome::Answer(_)
        ));
        assert!(
            !relay_exchange.all_answered(),
            "the denied call was never asked for"
        );
        // The late half of 2.3.4 from the relay side: a call that matches
        // nothing after the complete response is `Late`, and the loop
        // does not answer it.
        relay_exchange.response_complete();
        assert_eq!(
            relay_exchange.on_tools_call(&relay_call_with_id(
                &json!(9),
                "read",
                json!({ "path": "late" })
            )),
            CallOutcome::Late
        );
    }
}
