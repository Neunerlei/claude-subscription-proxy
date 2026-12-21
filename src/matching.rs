//! The content match: the pure logic that decides whether a request can
//! continue a live session, and what kind of continuation its tail carries.
//!
//! Each request carries the complete conversation, so the proxy recognizes
//! a conversation from the content of the request: it hashes every message
//! in a normalized form (the match view), compares the hashes with the
//! transcript of each live session, and the session with the longest
//! matching transcript is the candidate. The messages after the transcript
//! (the tail) are classified into the shapes a continuation can have, and
//! the session header narrows the candidate set for clients that send one.
//! Everything here is a pure function without I/O: the routes and the
//! session loop call these functions, and nothing here writes a log line —
//! a hint value never reaches one (the value is opaque, principle 9).
//!
//! Rust concept: `BTreeMap` is a map that keeps its entries in key order —
//! collecting the entries of a JSON object into one and building the object
//! back sorts the keys, which is how the canonical form sorts at every
//! depth. Recursion on an enum: `serde_json::Value` is an enum with one
//! variant per JSON kind (object, array, string, number, ...), so a `match`
//! over a value walks a whole document; the normalization functions here
//! call themselves for every object entry and array item until they reach a
//! leaf. The lifetime `'a` in `select_candidate` names the span for which
//! the `sessions` slice is borrowed: it ties the returned candidate to that
//! same slice, so the compiler rejects a candidate that would outlive the
//! snapshot of the registry it came from.

use crate::anthropic::{Message, ToolDefinition};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Number, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::Instant;

/// A hash of a message in the match view.
pub type MessageHash = [u8; 32];

/// Normalize one JSON number to its canonical form: a float with an integer
/// value and no fraction becomes the integer (`1.0` is `1`, `1e5` is
/// `100000`), a float with a fraction stays as it is, an integer stays as it
/// is (decision D31). Two JSON writers spell the same number in two ways;
/// without this rule the caller and the proxy would fail the match on the
/// spelling alone.
fn canonical_number(number: &Number) -> Number {
    // Only a value that arrived as a float is rewritten: an integer is
    // already canonical, and `as_f64` answers for integers too.
    if !number.is_f64() {
        return number.clone();
    }
    let Some(float) = number.as_f64() else {
        return number.clone();
    };
    if float.fract() == 0.0 && (i64::MIN as f64..i64::MAX as f64).contains(&float) {
        // The bound keeps the cast exact: at and beyond 2^63 the float no
        // longer distinguishes the integers below it, and the cast would
        // saturate to a value the source never held. Such a large integral
        // float stays a float and keeps its spelling.
        return Number::from(float as i64);
    }
    number.clone()
}

/// The canonical form of a value: every object key sorted, at every depth,
/// every number in canonical form. `serde_json` keeps the order of the
/// input (the manifest sets `preserve_order`), so the sort must be
/// explicit: the gateway parses the body and writes it again, and the key
/// order of the caller is not the key order of the proxy.
fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            // BTreeMap keeps its entries in key order: collecting into one
            // sorts this depth, the recursion sorts the values.
            let sorted: BTreeMap<&str, Value> = map
                .iter()
                .map(|(key, inner)| (key.as_str(), canonical_value(inner)))
                .collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, canonical)| (key.to_string(), canonical))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        Value::Number(number) => Value::Number(canonical_number(number)),
        other => other.clone(),
    }
}

/// Canonical JSON of a value: object keys in sorted order at every depth,
/// no whitespace, numbers in canonical form. Two equal values always give
/// the same text, whatever key order or number spelling the source had.
///
/// * `value` - any JSON value.
///
/// Returns the canonical text of the value.
pub fn canonical_json(value: &Value) -> String {
    canonical_value(value).to_string()
}

/// The SHA-256 of the canonical JSON of a value. A transcript is a list of
/// these hashes, one per message in the match view.
///
/// * `value` - any JSON value.
///
/// Returns the 32-byte hash.
pub fn content_hash(value: &Value) -> MessageHash {
    Sha256::digest(canonical_json(value).as_bytes()).into()
}

/// The view form of a value: the canonical form, and every `cache_control`
/// key dropped at every depth. The gateway and the clients move these keys
/// between requests; they steer the prompt cache of the API, not the
/// conversation, so they take no part in the match (decision D5).
fn view_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&str, Value> = map
                .iter()
                .filter(|(key, _)| key.as_str() != "cache_control")
                .map(|(key, inner)| (key.as_str(), view_value(inner)))
                .collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, canonical)| (key.to_string(), canonical))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(view_value).collect()),
        Value::Number(number) => Value::Number(canonical_number(number)),
        other => other.clone(),
    }
}

/// True when the block is a reasoning block (`thinking` or
/// `redacted_thinking`).
fn is_reasoning_block(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("thinking") | Some("redacted_thinking")
    )
}

/// The view of a `tool_result` block: `type`, `tool_use_id`, `is_error` and
/// the normalized content. An absent `is_error` is `false`, so absent and
/// `false` hash equal (a client can add the field). Every other field of
/// the block is left out. With `blind` the `tool_use_id` is replaced by one
/// constant: the id-blind view of the diagnostic (a client that writes its
/// own ids still matches by everything else).
fn tool_result_view(object: &Map<String, Value>, blind: bool) -> Value {
    let tool_use_id = if blind {
        json!(BLIND_ID)
    } else {
        object.get("tool_use_id").cloned().unwrap_or(Value::Null)
    };
    view_value(&json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "is_error": object.get("is_error").and_then(Value::as_bool).unwrap_or(false),
        "content": view_content(object.get("content").unwrap_or(&Value::Null), false, blind),
    }))
}

/// The view of a `tool_use` block: `type`, `id`, `name` and the canonical
/// `input`. The caller sends the block back in the history, and only these
/// fields are the conversation; the id is load-bearing — it links the
/// result to the call — so two calls with different ids are different
/// messages. With `blind` the `id` is replaced by one constant: the
/// id-blind view of the diagnostic.
fn tool_use_view(object: &Map<String, Value>, blind: bool) -> Value {
    let id = if blind {
        json!(BLIND_ID)
    } else {
        object.get("id").cloned().unwrap_or(Value::Null)
    };
    view_value(&json!({
        "type": "tool_use",
        "id": id,
        "name": object.get("name").cloned().unwrap_or(Value::Null),
        "input": object.get("input").cloned().unwrap_or_else(|| json!({})),
    }))
}

/// The normalized `content` of a message or of a `tool_result` block: a
/// string equals one `text` block with the same text (the API accepts both
/// forms, so the view always holds an array), a `null` or absent content is
/// an empty array, an array keeps its blocks through `block_view`. A
/// content of another kind stays as it is: the match fails on it, which is
/// correct for a shape the API does not define. With `blind` the ids of the
/// blocks are replaced by one constant (the id-blind view of the
/// diagnostic).
///
/// * `content` - the raw content value.
/// * `assistant` - true for the content of an assistant message, whose
///   reasoning blocks leave the view.
/// * `blind` - true replaces every `tool_use` id and every `tool_result`
///   tool_use_id with the same constant.
fn view_content(content: &Value, assistant: bool, blind: bool) -> Value {
    match content {
        Value::String(text) => {
            Value::Array(vec![view_value(&json!({ "type": "text", "text": text }))])
        }
        Value::Null => Value::Array(Vec::new()),
        Value::Array(blocks) => Value::Array(
            blocks
                .iter()
                .filter_map(|block| block_view(block, assistant, blind))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The view of one content block, or `None` when the block leaves the view:
/// the reasoning blocks of assistant content do (a client can leave them
/// out of the history; the conversation is the same, decision D5). Every
/// other block keeps its fields, canonicalized; `cache_control` is dropped
/// at every depth. With `blind` the ids of the relay blocks are replaced by
/// one constant.
///
/// * `block` - one entry of a content array.
/// * `assistant` - true inside the content of an assistant message.
/// * `blind` - true replaces every `tool_use` id and every `tool_result`
///   tool_use_id with the same constant.
fn block_view(block: &Value, assistant: bool, blind: bool) -> Option<Value> {
    if assistant && is_reasoning_block(block) {
        return None;
    }
    let Some(object) = block.as_object() else {
        // A block that is not an object stays, canonicalized: the match
        // fails on it, which is correct for a shape the API does not
        // define.
        return Some(view_value(block));
    };
    match object.get("type").and_then(Value::as_str) {
        Some("tool_result") => Some(tool_result_view(object, blind)),
        Some("tool_use") => Some(tool_use_view(object, blind)),
        // Every other block kind is unchanged in the view.
        _ => Some(view_value(block)),
    }
}

/// The view of a message that takes part in the content match: `role` and
/// `content`, normalized. Every other field of the message is left out —
/// clients add or leave out `id`, `model`, `usage` and `stop_reason`, and
/// those are not the conversation. Two requests of one conversation give
/// the same view for the same message.
///
/// * `message` - one message of a request.
///
/// Returns the view as a JSON value with `role` and `content`.
pub fn match_view(message: &Message) -> Value {
    message_view(message, false)
}

/// The match view with the ids either kept or replaced: one function builds
/// it, so the id-blind view of the diagnostic follows every rule of the
/// table "The match view of a message" (the string against a `text` block,
/// `cache_control`, `is_error`, the reasoning blocks, the canonical form).
fn message_view(message: &Message, blind: bool) -> Value {
    // An empty role is `user`: the field defaults in the request type, and
    // the default of the API is the user role.
    let role = if message.role.is_empty() {
        "user"
    } else {
        message.role.as_str()
    };
    json!({
        "role": role,
        "content": view_content(&message.content, role == "assistant", blind),
    })
}

/// The hash of one message in the match view.
///
/// * `message` - one message of a request.
///
/// Returns the 32-byte hash of the view.
pub fn message_hash(message: &Message) -> MessageHash {
    content_hash(&match_view(message))
}

/// The constant that replaces the ids in the id-blind view: every
/// `tool_use` id and every `tool_result` tool_use_id hashes equal then, so
/// only a difference of the ids can distinguish the full hash of a message
/// from its parts.
const BLIND_ID: &str = "-";

/// One message in the two hashes of the `match fail` diagnostic: the role,
/// and the content with the ids blinded. The full hash (`message_hash`)
/// stays as it is — the ids take part in it — so a full-hash difference
/// with equal parts can only be a difference of the ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageParts {
    /// The hash of the role string. An empty role hashes as `user`, the
    /// default of the API.
    pub role: MessageHash,
    /// The hash of the content in the match view, with every `tool_use` id
    /// and every `tool_result` tool_use_id replaced by the same constant.
    pub content: MessageHash,
}

/// The parts of one message: the role hash and the id-blind content hash,
/// for the `match fail` diagnostic.
///
/// * `message` - one message of a request.
pub fn message_parts(message: &Message) -> MessageParts {
    let role = if message.role.is_empty() {
        "user"
    } else {
        message.role.as_str()
    };
    MessageParts {
        role: content_hash(&json!(role)),
        content: content_hash(&view_content(&message.content, role == "assistant", true)),
    }
}

/// Why a request did not continue a session, for the debug line
/// `match fail sess=<id8> at=<index> why=<reason>`: the position of the
/// first message whose hash differs, and what differs there. `None` when
/// the transcript is a prefix of the request, and when the transcript is
/// longer than the request but equal up to its length — that is an older
/// request of the session (a repeat), not a match fail.
///
/// * `transcript` - the full hashes of the messages the session relayed.
/// * `transcript_parts` - the parts of the same messages, in the same
///   order.
/// * `request` - the full hashes of the messages of the request.
/// * `request_parts` - the parts of the same messages, in the same order.
pub fn match_fail(
    transcript: &[MessageHash],
    transcript_parts: &[MessageParts],
    request: &[MessageHash],
    request_parts: &[MessageParts],
) -> Option<(usize, &'static str)> {
    // A prefix is a continuation: no line. A transcript longer than the
    // request and equal up to the length of the request is an older
    // request of the session: no line either.
    if is_prefix(transcript, request) {
        return None;
    }
    // The first position where the full hashes differ. A non-prefix
    // transcript always has one inside the zip.
    let index = transcript
        .iter()
        .zip(request)
        .position(|(relayed, sent)| relayed != sent)?;
    // The parts are kept next to the transcript; a shorter parts list is a
    // bug, and the diagnostic stays silent instead of lying.
    let transcript_part = transcript_parts.get(index)?;
    let request_part = request_parts.get(index)?;
    let why = if transcript_part.role != request_part.role {
        "role"
    } else if transcript_part.content != request_part.content {
        // The role is equal, and the content without the ids differs: a
        // text, a block, the order of the blocks.
        "content"
    } else {
        // The role and the content without the ids are equal, and the full
        // hashes differ: only a `tool_use` id or a `tool_result`
        // tool_use_id differs (a client that writes its own ids).
        "tool_use_id"
    };
    Some((index, why))
}

/// The hashes of the messages of a request, in request order. This is the
/// form in which the transcript of a session and the request itself are
/// compared.
///
/// * `messages` - the messages of a request.
///
/// Returns one hash per message, in order.
pub fn message_hashes(messages: &[Message]) -> Vec<MessageHash> {
    messages.iter().map(message_hash).collect()
}

/// The pins of a session: the model and the hashes of the system prompt and
/// of the tools. A change of one of the three invalidates the cache of the
/// CLI and changes its state, so a request with other pins is not a
/// continuation of the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pins {
    /// The model of the request, as a string.
    pub model: String,
    /// The hash of the composed system prompt text.
    pub system: MessageHash,
    /// The hash of the tool definitions of the request.
    pub tools: MessageHash,
}

/// The pins of a request.
///
/// * `model` - the model of the request.
/// * `system` - the composed system prompt text of the request.
/// * `tools` - the tool definitions of the request.
///
/// Returns the pins to compare a session against.
pub fn pins(model: &str, system: &str, tools: &[ToolDefinition]) -> Pins {
    // Only the fields the proxy reads take part: the rest of a definition
    // belongs to the caller and can differ between equal conversations.
    // The canonical form makes the key order of the input schema
    // irrelevant.
    let definitions: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                // An absent description is an empty string, as the relay
                // advertises it.
                "description": tool.description.clone().unwrap_or_default(),
                "input_schema": tool.input_schema.clone(),
            })
        })
        .collect();
    Pins {
        model: model.to_string(),
        system: content_hash(&json!(system)),
        tools: content_hash(&Value::Array(definitions)),
    }
}

/// True when `transcript` is a prefix of `request_hashes`: each hash of the
/// transcript equals the hash at the same position of the request, and the
/// transcript is not longer than the request. An empty transcript is a
/// prefix — the first request of a session always matches the fresh
/// session.
///
/// * `transcript` - the hashes of the messages a session relayed.
/// * `request_hashes` - the hashes of the messages of the request.
pub fn is_prefix(transcript: &[MessageHash], request_hashes: &[MessageHash]) -> bool {
    transcript.len() <= request_hashes.len()
        && transcript
            .iter()
            .zip(request_hashes)
            .all(|(relayed, sent)| relayed == sent)
}

/// What a session loop and a handler need to see of one live session, to
/// select a candidate. The registry hands out these summaries; the state of
/// the CLI process stays inside the session loop.
#[derive(Debug, Clone)]
pub struct SessionSummary {
    /// The session id. The log shows the first 8 characters.
    pub id: String,
    /// The value of the session header of the latest accepted request, when
    /// that request had one. The proxy compares values for equality only
    /// and never logs the value.
    pub hint: Option<String>,
    /// The model, the system prompt and the tools the session fixed at
    /// start.
    pub pins: Pins,
    /// One hash per message the session relayed, in conversation order.
    pub transcript: Vec<MessageHash>,
    /// The parts of the same messages, in the same order: the role hash and
    /// the id-blind content hash of each, for the `match fail` diagnostic.
    pub parts: Vec<MessageParts>,
    /// The hashes of the whole request of the turn that runs, when one does
    /// (D33). A repeated request with these hashes joins the turn.
    pub running_request: Option<Vec<MessageHash>>,
    /// The hashes of the whole request whose response the session stores,
    /// when one does (D33). A repeated request with these hashes receives
    /// the stored response.
    pub stored_request: Option<Vec<MessageHash>>,
    /// The time of the last accepted continuation; the tie-break of the
    /// selection.
    pub last_used: Instant,
}

/// The candidate with the longest transcript that is a prefix of the
/// request, with equal pins and the same hint. Ties: the most recently used
/// session wins.
///
/// * `request_hashes` - the hashes of the messages of the request.
/// * `pins` - the pins of the request.
/// * `hint` - the session header value of the request, when it sent one.
/// * `sessions` - the live sessions of the credential of the request.
///
/// Returns the selected session, or `None` when no session matches.
pub fn select_candidate<'a>(
    request_hashes: &[MessageHash],
    pins: &Pins,
    hint: Option<&str>,
    sessions: &'a [SessionSummary],
) -> Option<&'a SessionSummary> {
    let mut best: Option<&SessionSummary> = None;
    for session in sessions {
        // The pins decide first: a request with another model, system
        // prompt or tool set is not a continuation of the session (reason
        // `mismatch`).
        if session.pins != *pins {
            continue;
        }
        // The header makes the candidate set smaller — never larger: a
        // request with a hint takes only the sessions that hold the same
        // value, a request without one takes every session. The comparison
        // is equality of opaque values.
        if let Some(request_hint) = hint
            && session.hint.as_deref() != Some(request_hint)
        {
            continue;
        }
        if !is_prefix(&session.transcript, request_hashes) {
            continue;
        }
        let wins = match best {
            None => true,
            Some(current) => {
                session.transcript.len() > current.transcript.len()
                    || (session.transcript.len() == current.transcript.len()
                        && session.last_used > current.last_used)
            }
        };
        if wins {
            best = Some(session);
        }
    }
    best
}

/// The session of a repeated request (D33): the request has the same
/// message hashes as the whole request of the turn that runs on the
/// session, or as the whole request whose response the session stores.
/// The pins must be equal, and the hint rule of `select_candidate` holds.
/// Ties: the most recently used session wins.
///
/// The route calls this before `select_candidate`: after an acceptance the
/// transcript holds the continuation, and after the turn it holds the
/// response, so the transcript is no longer a prefix of a repeated request.
///
/// * `request_hashes` - the hashes of the messages of the whole request.
/// * `pins` - the pins of the request.
/// * `hint` - the session header value of the request, when it sent one.
/// * `sessions` - the live sessions of the credential of the request.
///
/// Returns the selected session, or `None` when no session repeats.
pub fn select_repeat<'a>(
    request_hashes: &[MessageHash],
    pins: &Pins,
    hint: Option<&str>,
    sessions: &'a [SessionSummary],
) -> Option<&'a SessionSummary> {
    let mut best: Option<&SessionSummary> = None;
    for session in sessions {
        // The pins decide first: a request with another model, system
        // prompt or tool set is not a repeat of the session.
        if session.pins != *pins {
            continue;
        }
        // The header rule of `select_candidate`: a request with a hint
        // takes only the sessions that hold the same value, a request
        // without one takes every session.
        if let Some(request_hint) = hint
            && session.hint.as_deref() != Some(request_hint)
        {
            continue;
        }
        // The repeat rule itself: the hashes of the whole request match
        // the request of the running turn, or the request of the stored
        // response.
        let repeats = session.running_request.as_deref() == Some(request_hashes)
            || session.stored_request.as_deref() == Some(request_hashes);
        if !repeats {
            continue;
        }
        // Ties: the most recently used session wins.
        let wins = match best {
            None => true,
            Some(current) => session.last_used > current.last_used,
        };
        if wins {
            best = Some(session);
        }
    }
    best
}

/// One `tool_result` block of a request, with the fields the continuation
/// uses.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultBlock {
    /// The `id` of the `tool_use` block this block answers.
    pub tool_use_id: String,
    /// `is_error` of the block; `false` when the field is absent.
    pub is_error: bool,
    /// The content of the block: a string, or an array of blocks.
    pub content: Value,
}

/// The shape of the tail of a request: the messages after the transcript of
/// the candidate session. The session loop reads the shape against its
/// current state — a right shape for a wrong state is the reason
/// `mismatch`. A repeated request is recognized by `tail_hash` against the
/// stored hashes of the accepted continuations; every other shape is
/// stale.
#[derive(Debug, Clone, PartialEq)]
pub enum TailShape {
    /// One or more user messages; every block is a `tool_result`.
    ToolResults(Vec<ToolResultBlock>),
    /// One or more user messages; every block is `text` or `image`.
    NewUser(Vec<Value>),
    /// Every other shape.
    Other,
}

/// The `type` of a content block, when the block is an object with a string
/// `type`.
fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

/// The content of a message as the list of blocks the classification reads:
/// an array stays, a string is one `text` block (the API accepts both
/// forms, and the view has an array). A content of another kind has no
/// blocks: `None`.
fn content_blocks(message: &Message) -> Option<Vec<Value>> {
    match &message.content {
        Value::Array(blocks) => Some(blocks.clone()),
        Value::String(text) => Some(vec![json!({ "type": "text", "text": text })]),
        _ => None,
    }
}

/// The `ToolResultBlock` of a content block, when the block is a
/// `tool_result` with a string `tool_use_id`. A `tool_result` without its
/// id is a shape the continuation cannot answer: `None`, which makes the
/// tail `Other`.
fn tool_result_of(block: &Value) -> Option<ToolResultBlock> {
    if block_type(block) != Some("tool_result") {
        return None;
    }
    Some(ToolResultBlock {
        tool_use_id: block
            .get("tool_use_id")
            .and_then(Value::as_str)?
            .to_string(),
        is_error: block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        content: block.get("content").cloned().unwrap_or(Value::Null),
    })
}

/// True when the block takes part in a new user turn: a `text` or an
/// `image` block.
fn is_new_user_block(block: &Value) -> bool {
    matches!(block_type(block), Some("text") | Some("image"))
}

/// The shape of the tail of a request. One or more user messages whose
/// every block is a `tool_result` are `ToolResults` with the blocks in
/// order; one or more user messages whose every block is `text` or `image`
/// are `NewUser` with the blocks in order (a message whose content is a
/// string counts as one `text` block). Everything else — an assistant
/// message in the tail, a `tool_result` next to a `text` block, an empty
/// tail, a `document` block, a message of another role — is `Other`.
///
/// * `tail` - the messages of a request after the transcript of the
///   candidate session.
///
/// Returns the shape of the tail.
pub fn classify_tail(tail: &[Message]) -> TailShape {
    // An empty tail adds nothing to the conversation, and a message of
    // another role than `user` is no continuation of either kind.
    if tail.is_empty() || tail.iter().any(|message| message.role != "user") {
        return TailShape::Other;
    }
    // The blocks of every message, in order; a message whose content is
    // neither an array nor a string ends the classification (collecting
    // into `Option` short-circuits at the first `None`).
    let Some(per_message) = tail.iter().map(content_blocks).collect::<Option<Vec<_>>>() else {
        return TailShape::Other;
    };
    let mut tool_results = Vec::new();
    let mut new_user = Vec::new();
    let mut all_tool_results = true;
    let mut all_new_user = true;
    for blocks in &per_message {
        for block in blocks {
            match tool_result_of(block) {
                Some(result) => tool_results.push(result),
                None => all_tool_results = false,
            }
            if is_new_user_block(block) {
                new_user.push(block.clone());
            } else {
                all_new_user = false;
            }
        }
    }
    // A continuation carries at least one block: a user message with an
    // empty content array would satisfy both "every block" checks
    // vacuously, and it is a shape the CLI cannot answer.
    if all_tool_results && !tool_results.is_empty() {
        return TailShape::ToolResults(tool_results);
    }
    if all_new_user && !new_user.is_empty() {
        return TailShape::NewUser(new_user);
    }
    TailShape::Other
}

/// True when the `tool_use_id` values of the blocks are exactly the
/// expected ids: the same number of blocks, and each id exactly one time,
/// in any order. This is the check that makes the tail the answer to
/// exactly the relay calls of the last response.
///
/// * `blocks` - the `tool_result` blocks of the tail.
/// * `expected_ids` - the `tool_use` ids the session waits for.
pub fn tool_results_match(blocks: &[ToolResultBlock], expected_ids: &[String]) -> bool {
    blocks.len() == expected_ids.len()
        && expected_ids.iter().all(|id| {
            blocks
                .iter()
                .filter(|block| &block.tool_use_id == id)
                .count()
                == 1
        })
}

/// The hash of the continuation: the tail in the match view, as the array
/// of the views of its messages. The session loop compares this hash with
/// the stored hashes of the accepted continuations to recognize a repeated
/// request.
///
/// * `tail` - the messages of a request after the transcript of the
///   candidate session.
///
/// Returns the 32-byte hash of the canonical tail.
pub fn tail_hash(tail: &[Message]) -> MessageHash {
    let views: Vec<Value> = tail.iter().map(match_view).collect();
    content_hash(&Value::Array(views))
}

/// The accepted session header names in priority order: the name of the
/// gateway first, then the generic name. A header of the form
/// `x-<vendor>-session-id` comes last.
const HINT_FIXED_NAMES: [&str; 2] = ["x-litellm-session-id", "x-session-id"];

/// True when the header name has the form `x-<vendor>-session-id` with a
/// non-empty vendor part. The generic name `x-session-id` has an empty
/// vendor part and is not a vendor name.
fn is_vendor_hint_name(name: &str) -> bool {
    name.strip_prefix("x-")
        .and_then(|rest| rest.strip_suffix("-session-id"))
        .is_some_and(|vendor| !vendor.is_empty())
}

/// The header value as a hint. The plan gives the value no rule — "an
/// opaque string. The proxy compares values for equality only." — so any
/// non-empty value narrows the candidate set: LiteLLM drops a value of
/// another form from its LOGS, but a proxy rule for the value would read
/// `hint=no` in `session open` for a header that arrived (O3). A header
/// with an empty value is no header — the client sent nothing to compare.
fn hint_value(value: Option<&HeaderValue>) -> Option<String> {
    let value = value?.to_str().ok()?;
    if value.is_empty() {
        return None;
    }
    Some(value.to_string())
}

/// The session header of a request, or `None`. The accepted names, in
/// order: `x-litellm-session-id`, `x-session-id`, then any
/// `x-<vendor>-session-id`, the first by the alphabetical order of the
/// names. The names compare without case. The value has no rule: every
/// non-empty value is a hint, compared for equality only; a header with an
/// empty value is no header. The header only makes the candidate set
/// smaller; the transcript check and the pins confirm the continuation in
/// every case. No log line holds the value.
///
/// * `headers` - the headers of the request.
///
/// Returns the hint value, or `None` when no accepted header holds a
/// value.
pub fn session_hint(headers: &HeaderMap) -> Option<String> {
    HINT_FIXED_NAMES
        .iter()
        .find_map(|name| hint_value(headers.get(*name)))
        .or_else(|| {
            // The vendor names: the iteration order of the map is not
            // sorted, so the alphabetical order of the names is explicit.
            let mut names: Vec<&str> = headers
                .keys()
                .map(HeaderName::as_str)
                .filter(|name| is_vendor_hint_name(name))
                .collect();
            names.sort_unstable();
            names.iter().find_map(|name| hint_value(headers.get(*name)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The hashes of simple text messages, for transcript and request
    /// fixtures.
    fn hashes(texts: &[&str]) -> Vec<MessageHash> {
        texts
            .iter()
            .map(|text| content_hash(&json!(*text)))
            .collect()
    }

    /// An instant some seconds before now, for the `last_used` order.
    fn past(seconds: u64) -> Instant {
        Instant::now()
            .checked_sub(Duration::from_secs(seconds))
            .expect("a past instant")
    }

    /// A session summary with the pins of the fixtures and the given
    /// transcript (a prefix of the request fixtures).
    fn summary(
        id: &str,
        hint: Option<&str>,
        transcript: &[MessageHash],
        last_used: Instant,
    ) -> SessionSummary {
        SessionSummary {
            id: id.to_string(),
            hint: hint.map(str::to_string),
            pins: pins("sonnet", "system", &[]),
            transcript: transcript.to_vec(),
            parts: Vec::new(),
            running_request: None,
            stored_request: None,
            last_used,
        }
    }

    /// A summary for the `select_repeat` fixtures: the given running and
    /// stored request hashes (D33).
    fn repeat_summary(
        id: &str,
        hint: Option<&str>,
        running: Option<Vec<MessageHash>>,
        stored: Option<Vec<MessageHash>>,
        last_used: Instant,
    ) -> SessionSummary {
        SessionSummary {
            id: id.to_string(),
            hint: hint.map(str::to_string),
            pins: pins("sonnet", "system", &[]),
            transcript: Vec::new(),
            parts: Vec::new(),
            running_request: running,
            stored_request: stored,
            last_used,
        }
    }

    // ---- 2.2.1: canonical JSON, hashes, the match view, the pins ----

    #[test]
    fn canonical_json_sorts_keys_at_every_depth() {
        let value = json!({ "z": { "c": 1, "a": 2 }, "a": [ { "y": 1, "b": 2 } ] });
        assert_eq!(
            canonical_json(&value),
            r#"{"a":[{"b":2,"y":1}],"z":{"a":2,"c":1}}"#
        );
    }

    #[test]
    fn canonical_json_has_no_whitespace() {
        let value = json!({ "a": [1, 2], "b": { "c": "x" } });
        assert_eq!(canonical_json(&value), r#"{"a":[1,2],"b":{"c":"x"}}"#);
    }

    #[test]
    fn canonical_json_writes_an_integral_float_as_an_integer() {
        // D31: an integral float is the integer (decision D31).
        assert_eq!(canonical_json(&json!(1.0)), "1");
        assert_eq!(canonical_json(&json!(1e5)), "100000");
        // A float with a fraction stays as it is.
        assert_eq!(canonical_json(&json!(1.5)), "1.5");
        // An integer keeps its spelling.
        assert_eq!(canonical_json(&json!(3)), "3");
        // At every depth, also for a number the body spelled `1e5`.
        let value: Value = serde_json::from_str(r#"{"list": [2.0, 1e5]}"#).expect("valid JSON");
        assert_eq!(canonical_json(&value), r#"{"list":[2,100000]}"#);
    }

    #[test]
    fn content_hash_is_stable_under_key_order() {
        let first: Value =
            serde_json::from_str(r#"{"b": 1, "a": {"d": 2, "c": 3}}"#).expect("valid JSON");
        let second: Value =
            serde_json::from_str(r#"{"a": {"c": 3, "d": 2}, "b": 1}"#).expect("valid JSON");
        assert_eq!(canonical_json(&first), canonical_json(&second));
        assert_eq!(content_hash(&first), content_hash(&second));
    }

    #[test]
    fn match_view_drops_cache_control_at_every_depth() {
        let message = Message {
            role: "user".to_string(),
            content: json!([
                { "type": "text", "text": "read this", "cache_control": { "type": "ephemeral" } },
                { "type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    { "type": "text", "text": "the file", "cache_control": { "type": "ephemeral" } }
                ]}
            ]),
        };
        let view = match_view(&message);
        // No `cache_control` key at any depth, and the blocks survive.
        assert!(!canonical_json(&view).contains("cache_control"));
        assert_eq!(view["content"][0]["text"], "read this");
        assert_eq!(view["content"][1]["content"][0]["text"], "the file");
    }

    #[test]
    fn match_view_string_equals_one_text_block() {
        let as_string = Message {
            role: "user".to_string(),
            content: json!("Hello."),
        };
        let as_block = Message {
            role: "user".to_string(),
            content: json!([{ "type": "text", "text": "Hello." }]),
        };
        assert_eq!(match_view(&as_string), match_view(&as_block));
        assert_eq!(match_view(&as_string)["content"][0]["type"], "text");
    }

    #[test]
    fn match_view_is_error_absent_and_false_are_equal() {
        let absent = Message {
            role: "user".to_string(),
            content: json!([{ "type": "tool_result", "tool_use_id": "toolu_1", "content": "ok" }]),
        };
        let false_value = Message {
            role: "user".to_string(),
            content: json!([
                { "type": "tool_result", "tool_use_id": "toolu_1", "is_error": false, "content": "ok" }
            ]),
        };
        let true_value = Message {
            role: "user".to_string(),
            content: json!([
                { "type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": "ok" }
            ]),
        };
        assert_eq!(message_hash(&absent), message_hash(&false_value));
        assert_ne!(message_hash(&absent), message_hash(&true_value));
    }

    #[test]
    fn match_view_drops_reasoning_blocks_in_assistant_content() {
        let with_reasoning = Message {
            role: "assistant".to_string(),
            content: json!([
                { "type": "thinking", "thinking": "hmm", "signature": "x" },
                { "type": "redacted_thinking", "data": "x" },
                { "type": "text", "text": "Answer." }
            ]),
        };
        let view = match_view(&with_reasoning);
        let blocks = view["content"].as_array().expect("an array");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        // The same conversation without the reasoning blocks hashes equal.
        let without = Message {
            role: "assistant".to_string(),
            content: json!([{ "type": "text", "text": "Answer." }]),
        };
        assert_eq!(message_hash(&with_reasoning), message_hash(&without));
        // A reasoning block in user content stays in the view.
        let user = Message {
            role: "user".to_string(),
            content: json!([
                { "type": "thinking", "thinking": "hmm" },
                { "type": "text", "text": "Question." }
            ]),
        };
        assert_eq!(
            match_view(&user)["content"]
                .as_array()
                .expect("an array")
                .len(),
            2
        );
    }

    #[test]
    fn match_view_keeps_the_id_of_a_tool_use_block() {
        let call_a = Message {
            role: "assistant".to_string(),
            content: json!([
                { "type": "tool_use", "id": "toolu_a", "name": "read",
                  "input": { "path": "/etc/hostname" } }
            ]),
        };
        let call_b = Message {
            role: "assistant".to_string(),
            content: json!([
                { "type": "tool_use", "id": "toolu_b", "name": "read",
                  "input": { "path": "/etc/hostname" } }
            ]),
        };
        // Two otherwise equal calls with different ids are different
        // messages: the id links the result to the call.
        assert_ne!(message_hash(&call_a), message_hash(&call_b));
        assert_eq!(match_view(&call_a)["content"][0]["id"], "toolu_a");
        assert_eq!(match_view(&call_a)["content"][0]["name"], "read");
        assert_eq!(
            match_view(&call_a)["content"][0]["input"]["path"],
            "/etc/hostname"
        );
        // The input is canonical: another key order hashes equal.
        let call_a_other_order = Message {
            role: "assistant".to_string(),
            content: serde_json::from_str(
                r#"[{"input": {"path": "/etc/hostname"}, "name": "read", "id": "toolu_a",
                     "type": "tool_use"}]"#,
            )
            .expect("valid JSON"),
        };
        assert_eq!(message_hash(&call_a), message_hash(&call_a_other_order));
    }

    #[test]
    fn message_hash_of_a_null_content() {
        // Absent and null content arrive as `Value::Null` (the field
        // defaults in the request type) and hash like an empty array.
        let null_content = Message {
            role: "user".to_string(),
            content: Value::Null,
        };
        let empty_content = Message {
            role: "user".to_string(),
            content: json!([]),
        };
        assert_eq!(message_hash(&null_content), message_hash(&empty_content));
    }

    #[test]
    fn pins_are_equal_for_another_key_order() {
        let schema_first: Value = serde_json::from_str(
            r#"{"type": "object", "properties": {"path": {"type": "string"}}}"#,
        )
        .expect("valid JSON");
        let schema_second: Value = serde_json::from_str(
            r#"{"properties": {"path": {"type": "string"}}, "type": "object"}"#,
        )
        .expect("valid JSON");
        let tools_first = vec![ToolDefinition {
            name: "read".to_string(),
            description: Some("Reads a file.".to_string()),
            input_schema: schema_first,
        }];
        let tools_second = vec![ToolDefinition {
            name: "read".to_string(),
            description: Some("Reads a file.".to_string()),
            input_schema: schema_second,
        }];
        assert_eq!(
            pins("sonnet", "system", &tools_first),
            pins("sonnet", "system", &tools_second)
        );
        // Another model gives other pins.
        assert_ne!(
            pins("opus", "system", &tools_first),
            pins("sonnet", "system", &tools_first)
        );
    }

    // ---- 2.2.2: candidate selection and the shape of the tail ----

    #[test]
    fn empty_transcript_is_a_prefix() {
        let request = hashes(&["one", "two"]);
        assert!(is_prefix(&[], &request));
    }

    #[test]
    fn prefix_is_checked_position_by_position() {
        let request = hashes(&["one", "two", "three"]);
        assert!(is_prefix(&request[..2], &request));
        // The second hash differs: no prefix, whatever the rest holds.
        let diverging = hashes(&["one", "other", "three"]);
        assert!(!is_prefix(&diverging[..2], &request));
    }

    #[test]
    fn a_longer_transcript_than_the_request_is_no_prefix() {
        let transcript = hashes(&["one", "two", "three"]);
        let request = hashes(&["one", "two"]);
        assert!(!is_prefix(&transcript, &request));
    }

    #[test]
    fn select_candidate_takes_the_longest_transcript() {
        let request = hashes(&["one", "two", "three"]);
        let request_pins = pins("sonnet", "system", &[]);
        let sessions = vec![
            summary("short", None, &request[..1], past(30)),
            summary("long", None, &request[..2], past(20)),
        ];
        let candidate =
            select_candidate(&request, &request_pins, None, &sessions).expect("a candidate");
        assert_eq!(candidate.id, "long");
    }

    #[test]
    fn select_candidate_takes_the_most_recently_used_on_a_tie() {
        let request = hashes(&["one", "two", "three"]);
        let request_pins = pins("sonnet", "system", &[]);
        let sessions = vec![
            summary("older", None, &request[..2], past(30)),
            summary("newer", None, &request[..2], past(10)),
        ];
        let candidate =
            select_candidate(&request, &request_pins, None, &sessions).expect("a candidate");
        assert_eq!(candidate.id, "newer");
    }

    #[test]
    fn select_candidate_needs_equal_pins() {
        let request = hashes(&["one", "two"]);
        let request_pins = pins("sonnet", "system", &[]);
        // The transcript is a prefix, but the model differs: no candidate.
        let mut other_model = summary("s1", None, &request, past(10));
        other_model.pins = pins("opus", "system", &[]);
        let sessions = vec![other_model];
        assert!(select_candidate(&request, &request_pins, None, &sessions).is_none());
        // Equal pins are a candidate.
        let sessions = vec![summary("s2", None, &request, past(10))];
        assert!(select_candidate(&request, &request_pins, None, &sessions).is_some());
    }

    #[test]
    fn select_candidate_with_a_hint_needs_the_same_hint() {
        let request = hashes(&["one", "two"]);
        let request_pins = pins("sonnet", "system", &[]);
        // A session without a hint is not a candidate for a request with
        // one: the header narrows the set, it never widens it.
        let sessions = vec![summary("s1", None, &request[..2], past(10))];
        assert!(select_candidate(&request, &request_pins, Some("conv-a"), &sessions).is_none());
        // A foreign session id continues nothing.
        let sessions = vec![summary("s2", Some("conv-b"), &request[..2], past(10))];
        assert!(select_candidate(&request, &request_pins, Some("conv-a"), &sessions).is_none());
        // The same hint is a candidate.
        let sessions = vec![summary("s3", Some("conv-a"), &request[..2], past(10))];
        assert!(select_candidate(&request, &request_pins, Some("conv-a"), &sessions).is_some());
        // A request without a hint: every session is a candidate, and the
        // longest transcript wins.
        let sessions = vec![
            summary("s4", Some("conv-a"), &request[..1], past(20)),
            summary("s5", Some("conv-b"), &request[..2], past(10)),
        ];
        let candidate =
            select_candidate(&request, &request_pins, None, &sessions).expect("a candidate");
        assert_eq!(candidate.id, "s5");
    }

    #[test]
    fn classify_tail_tool_results() {
        let tail = vec![
            Message {
                role: "user".to_string(),
                content: json!([
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": "42" },
                    { "type": "tool_result", "tool_use_id": "toolu_2", "is_error": true,
                      "content": [{ "type": "text", "text": "failed" }] }
                ]),
            },
            Message {
                role: "user".to_string(),
                content: json!([{ "type": "tool_result", "tool_use_id": "toolu_3", "content": "" }]),
            },
        ];
        let shape = classify_tail(&tail);
        let TailShape::ToolResults(blocks) = shape else {
            panic!("expected tool results, got {shape:?}");
        };
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].tool_use_id, "toolu_1");
        // An absent `is_error` is `false`.
        assert!(!blocks[0].is_error);
        assert_eq!(blocks[0].content, json!("42"));
        assert!(blocks[1].is_error);
        assert_eq!(blocks[2].tool_use_id, "toolu_3");
    }

    #[test]
    fn classify_tail_new_user() {
        let tail = vec![
            Message {
                role: "user".to_string(),
                content: json!([
                    { "type": "text", "text": "first" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png",
                      "data": "" } }
                ]),
            },
            // A string content counts as one `text` block.
            Message {
                role: "user".to_string(),
                content: json!("second"),
            },
        ];
        let shape = classify_tail(&tail);
        let TailShape::NewUser(blocks) = shape else {
            panic!("expected a new user turn, got {shape:?}");
        };
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0], json!({ "type": "text", "text": "first" }));
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[2], json!({ "type": "text", "text": "second" }));
    }

    #[test]
    fn classify_tail_other_shapes() {
        // An assistant message in the tail.
        let assistant = vec![Message {
            role: "assistant".to_string(),
            content: json!([{ "type": "text", "text": "hi" }]),
        }];
        assert_eq!(classify_tail(&assistant), TailShape::Other);
        // A `tool_result` next to a `text` block.
        let mixed = vec![Message {
            role: "user".to_string(),
            content: json!([
                { "type": "tool_result", "tool_use_id": "toolu_1", "content": "ok" },
                { "type": "text", "text": "and also" }
            ]),
        }];
        assert_eq!(classify_tail(&mixed), TailShape::Other);
        // An empty tail.
        assert_eq!(classify_tail(&[]), TailShape::Other);
        // A `document` block is neither `text`, nor `image`, nor
        // `tool_result`.
        let document = vec![Message {
            role: "user".to_string(),
            content: json!([
                { "type": "document", "source": { "type": "base64",
                  "media_type": "application/pdf", "data": "" } }
            ]),
        }];
        assert_eq!(classify_tail(&document), TailShape::Other);
        // A message of another role.
        let system = vec![Message {
            role: "system".to_string(),
            content: json!("hi"),
        }];
        assert_eq!(classify_tail(&system), TailShape::Other);
    }

    #[test]
    fn tool_results_match_in_any_order() {
        let expected = vec!["toolu_1".to_string(), "toolu_2".to_string()];
        let block = |id: &str| ToolResultBlock {
            tool_use_id: id.to_string(),
            is_error: false,
            content: json!("ok"),
        };
        // Each id one time, in any order.
        assert!(tool_results_match(
            &[block("toolu_1"), block("toolu_2")],
            &expected
        ));
        assert!(tool_results_match(
            &[block("toolu_2"), block("toolu_1")],
            &expected
        ));
        // A missing id.
        assert!(!tool_results_match(&[block("toolu_1")], &expected));
        // A doubled id.
        assert!(!tool_results_match(
            &[block("toolu_1"), block("toolu_1")],
            &expected
        ));
        // An unknown id.
        assert!(!tool_results_match(
            &[block("toolu_1"), block("toolu_3")],
            &expected
        ));
    }

    #[test]
    fn tail_hash_is_stable_under_key_order() {
        // The two tails differ in the key order of the block, and one
        // carries a `cache_control` key: both differences leave the hash.
        let tail_a = vec![Message {
            role: "user".to_string(),
            content: serde_json::from_str(
                r#"[{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]"#,
            )
            .expect("valid JSON"),
        }];
        let tail_b = vec![Message {
            role: "user".to_string(),
            content: serde_json::from_str(
                r#"[{"cache_control": {"type": "ephemeral"}, "text": "hello", "type": "text"}]"#,
            )
            .expect("valid JSON"),
        }];
        assert_eq!(tail_hash(&tail_a), tail_hash(&tail_b));
    }

    // ---- 2.2.3: the session header ----

    #[test]
    fn hint_prefers_litellm_session_id() {
        let mut headers = HeaderMap::new();
        headers.insert("x-litellm-session-id", HeaderValue::from_static("aaaaaaaa"));
        headers.insert("x-session-id", HeaderValue::from_static("bbbbbbbb"));
        headers.insert("x-acme-session-id", HeaderValue::from_static("cccccccc"));
        assert_eq!(session_hint(&headers).as_deref(), Some("aaaaaaaa"));
    }

    #[test]
    fn hint_accepts_a_vendor_session_id() {
        let mut headers = HeaderMap::new();
        headers.insert("x-zulu-session-id", HeaderValue::from_static("aaaaaaaa"));
        headers.insert("x-acme-session-id", HeaderValue::from_static("bbbbbbbb"));
        // The alphabetical order of the names decides, not the order of the
        // headers in the request.
        assert_eq!(session_hint(&headers).as_deref(), Some("bbbbbbbb"));
    }

    #[test]
    fn hint_accepts_x_session_id() {
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static("aaaaaaaa"));
        assert_eq!(session_hint(&headers).as_deref(), Some("aaaaaaaa"));
    }

    #[test]
    fn hint_accepts_a_short_value_and_other_characters() {
        // The plan gives the value no rule: any non-empty value is a hint.
        // A proxy rule would read `hint=no` in the log for a header that
        // arrived (the finding of O3).
        for value in ["abc1234", "abcd efgh", "abcd.efg", "!"] {
            let mut headers = HeaderMap::new();
            headers.insert(
                "x-session-id",
                HeaderValue::from_str(value).expect("a header value"),
            );
            assert_eq!(
                session_hint(&headers).as_deref(),
                Some(value),
                "value: {value}"
            );
        }
    }

    #[test]
    fn hint_of_an_empty_value_is_none() {
        // `x-session-id:` sends an empty value: the client sent nothing to
        // compare, so the request carries no hint.
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", HeaderValue::from_static(""));
        assert_eq!(session_hint(&headers), None);
    }

    #[test]
    fn hint_ignores_the_case_of_the_name() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Session-Id", HeaderValue::from_static("aaaaaaaa"));
        assert_eq!(session_hint(&headers).as_deref(), Some("aaaaaaaa"));
    }

    #[test]
    fn hint_without_a_header_is_none() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("aaaaaaaa"));
        assert_eq!(session_hint(&headers), None);
        assert_eq!(session_hint(&HeaderMap::new()), None);
    }

    // ---- D33: the selection of a repeated request ----

    #[test]
    fn select_repeat_takes_the_running_request() {
        let request = hashes(&["one", "two"]);
        let sessions = vec![repeat_summary(
            "a",
            None,
            Some(request.clone()),
            None,
            past(5),
        )];
        let selected = select_repeat(&request, &pins("sonnet", "system", &[]), None, &sessions)
            .expect("the running request repeats");
        assert_eq!(selected.id, "a");
    }

    #[test]
    fn select_repeat_takes_the_stored_request() {
        let request = hashes(&["one", "two"]);
        let sessions = vec![repeat_summary(
            "a",
            None,
            None,
            Some(request.clone()),
            past(5),
        )];
        let selected = select_repeat(&request, &pins("sonnet", "system", &[]), None, &sessions)
            .expect("the stored request repeats");
        assert_eq!(selected.id, "a");
    }

    #[test]
    fn select_repeat_needs_equal_pins() {
        let request = hashes(&["one", "two"]);
        let sessions = vec![repeat_summary(
            "a",
            None,
            Some(request.clone()),
            None,
            past(5),
        )];
        // Another system prompt: other pins.
        let other_pins = pins("sonnet", "another system", &[]);
        assert!(select_repeat(&request, &other_pins, None, &sessions).is_none());
    }

    #[test]
    fn select_repeat_with_a_hint_needs_the_same_hint() {
        let request = hashes(&["one", "two"]);
        let sessions = vec![repeat_summary(
            "a",
            Some("conv-a"),
            Some(request.clone()),
            None,
            past(5),
        )];
        // The same hint: a match.
        let selected = select_repeat(
            &request,
            &pins("sonnet", "system", &[]),
            Some("conv-a"),
            &sessions,
        );
        assert_eq!(selected.expect("the same hint repeats").id, "a");
        // Another hint: no match.
        assert!(
            select_repeat(
                &request,
                &pins("sonnet", "system", &[]),
                Some("conv-b"),
                &sessions
            )
            .is_none()
        );
        // A request without a hint takes every session.
        assert!(select_repeat(&request, &pins("sonnet", "system", &[]), None, &sessions).is_some());
    }

    #[test]
    fn select_repeat_needs_matching_hashes() {
        let request = hashes(&["one", "two"]);
        let sessions = vec![repeat_summary(
            "a",
            None,
            Some(hashes(&["other", "request"])),
            Some(hashes(&["stored", "elsewhere"])),
            past(5),
        )];
        assert!(select_repeat(&request, &pins("sonnet", "system", &[]), None, &sessions).is_none());
    }

    #[test]
    fn select_repeat_takes_the_most_recently_used_on_a_tie() {
        let request = hashes(&["one", "two"]);
        let sessions = vec![
            repeat_summary("old", None, Some(request.clone()), None, past(10)),
            repeat_summary("new", None, None, Some(request.clone()), past(2)),
        ];
        let selected = select_repeat(&request, &pins("sonnet", "system", &[]), None, &sessions)
            .expect("both repeat");
        assert_eq!(selected.id, "new", "the most recently used wins");
    }

    // ---- the `match fail` diagnostic ----

    /// The full hashes and the parts of a message list, in order.
    fn hashes_and_parts(messages: &[Message]) -> (Vec<MessageHash>, Vec<MessageParts>) {
        (
            messages.iter().map(message_hash).collect(),
            messages.iter().map(message_parts).collect(),
        )
    }

    /// A user message whose content is the given JSON value.
    fn user_message_content(content: Value) -> Message {
        Message {
            role: "user".to_string(),
            content,
        }
    }

    /// An assistant message whose content is the given JSON value.
    fn assistant_message_content(content: Value) -> Message {
        Message {
            role: "assistant".to_string(),
            content,
        }
    }

    /// A `tool_use` block with the given id.
    fn tool_use_block(id: &str) -> Value {
        json!({ "type": "tool_use", "id": id, "name": "read", "input": {} })
    }

    /// A `tool_result` block with the given id and content.
    fn tool_result_block(id: &str, content: &str) -> Value {
        json!({ "type": "tool_result", "tool_use_id": id, "content": content })
    }

    #[test]
    fn match_fail_names_a_role_difference() {
        // The smallest messages that differ only in the role.
        let transcript = [user_message_content(json!("a"))];
        let request = [assistant_message_content(json!("a"))];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), Some((0, "role")));
    }

    #[test]
    fn match_fail_names_a_content_difference() {
        // The smallest messages that differ only in the content: a text.
        let transcript = [user_message_content(json!("a"))];
        let request = [user_message_content(json!("b"))];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), Some((0, "content")));
    }

    #[test]
    fn match_fail_names_a_content_difference_of_a_tool_result() {
        // The ids are equal, the content of the `tool_result` differs.
        let transcript = [
            user_message_content(json!("a")),
            user_message_content(json!([tool_result_block("toolu_1", "old")])),
        ];
        let request = [
            user_message_content(json!("a")),
            user_message_content(json!([tool_result_block("toolu_1", "new")])),
        ];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), Some((1, "content")));
    }

    #[test]
    fn match_fail_names_a_tool_use_id_difference() {
        // The role and the content without the ids are equal; only the id
        // of the `tool_use` block differs (a client that writes its own
        // ids).
        let transcript = [assistant_message_content(json!([tool_use_block(
            "toolu_1"
        )]))];
        let request = [assistant_message_content(json!([tool_use_block(
            "toolu_9"
        )]))];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), Some((0, "tool_use_id")));
    }

    #[test]
    fn match_fail_names_a_tool_result_id_difference() {
        // Only the `tool_use_id` of the `tool_result` differs, at the
        // second message.
        let transcript = [
            user_message_content(json!("a")),
            user_message_content(json!([tool_result_block("toolu_1", "x")])),
        ];
        let request = [
            user_message_content(json!("a")),
            user_message_content(json!([tool_result_block("toolu_2", "x")])),
        ];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), Some((1, "tool_use_id")));
    }

    #[test]
    fn match_fail_is_none_for_a_prefix() {
        let transcript = [user_message_content(json!("a"))];
        let request = [
            user_message_content(json!("a")),
            user_message_content(json!("b")),
        ];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), None);
    }

    #[test]
    fn match_fail_is_none_for_a_longer_transcript() {
        // The transcript is longer than the request and equal up to the
        // length of the request: an older request of the session (a
        // repeat), not a match fail.
        let transcript = [
            user_message_content(json!("a")),
            user_message_content(json!("b")),
        ];
        let request = [user_message_content(json!("a"))];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), None);
    }

    #[test]
    fn match_fail_reports_the_first_differing_message() {
        // Two messages differ: the line names the first one.
        let transcript = [
            user_message_content(json!("a")),
            user_message_content(json!("b")),
        ];
        let request = [
            user_message_content(json!("x")),
            user_message_content(json!("y")),
        ];
        let (t, tp) = hashes_and_parts(&transcript);
        let (r, rp) = hashes_and_parts(&request);
        assert_eq!(match_fail(&t, &tp, &r, &rp), Some((0, "content")));
    }

    #[test]
    fn message_parts_normalize_like_the_full_hash() {
        // Two messages of one conversation hash equal in the parts: the
        // same normalization as the full hash — the key order, a string
        // against a `text` block, `cache_control` at every depth, and
        // `is_error` absent against `false`.
        let first = user_message_content(json!([
            { "type": "tool_result", "tool_use_id": "toolu_1", "content": [{ "type": "text", "text": "x" }], "cache_control": { "type": "ephemeral" } },
        ]));
        let second = user_message_content(json!([
            { "content": "x", "is_error": false, "tool_use_id": "toolu_1", "type": "tool_result" },
        ]));
        assert_eq!(message_parts(&first), message_parts(&second));
        // And the roles: a missing role hashes as `user`, the default of
        // the API.
        let no_role = Message {
            role: String::new(),
            content: json!("a"),
        };
        assert_eq!(
            message_parts(&no_role),
            message_parts(&user_message_content(json!("a")))
        );
        // A role difference shows in the parts.
        assert_ne!(
            message_parts(&user_message_content(json!("a"))),
            message_parts(&assistant_message_content(json!("a")))
        );
    }

    #[test]
    fn message_parts_blind_only_the_ids() {
        // The parts keep every difference the full hash keeps, except the
        // ids: a text difference shows, an id difference does not.
        let first = user_message_content(json!([tool_result_block("toolu_1", "x")]));
        let other_text = user_message_content(json!([tool_result_block("toolu_1", "y")]));
        let other_id = user_message_content(json!([tool_result_block("toolu_2", "x")]));
        assert_ne!(message_parts(&first), message_parts(&other_text));
        assert_eq!(message_parts(&first), message_parts(&other_id));
        // The full hash still sees the id (the id is load-bearing).
        assert_ne!(message_hash(&first), message_hash(&other_id));
    }
}
