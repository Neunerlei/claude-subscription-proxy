# 4.4. Session lifecycle examples

These examples show the declaration shape of the session types. They are not
complete implementations. The types compile as shown. The names are the names
of the plan.

## The state of a session

`src/session.rs`. An enum with data: each variant is one state, and a variant
can hold values.

```rust
/// The state of a session. One variant is active at a time.
#[derive(Debug)]
pub enum SessionState {
    /// The CLI starts. `system/init` did not arrive.
    Starting,
    /// The CLI works on a model response. No relay call waits.
    Turning,
    /// The CLI waits at relay calls. Each expected call gets one result.
    AwaitingResults { expected: Vec<ExpectedCall> },
    /// The CLI turn ended. The process reads stdin.
    Idle,
    /// The proxy stops the CLI. The session leaves the registry.
    Closing,
}

/// One relay call that the proxy returned to the caller.
#[derive(Debug)]
pub struct ExpectedCall {
    /// The `id` of the `tool_use` block. The result buffer uses this id as key.
    pub tool_use_id: String,
    /// The tool name without the `mcp__relay__` prefix.
    pub sanitized_name: String,
    /// The `input` of the block as canonical JSON.
    pub canonical_input: String,
}
```

`AwaitingResults { expected: Vec<ExpectedCall> }` is load-bearing: the state
holds the list of the expected calls. A `match` on the state gives access to
the list only in that variant. The compiler then makes sure that no other
state reads the list.

## The fallback reason

The reason is an enum without data. The method `as_str` gives the text of the
log line. `match` must cover each variant. A new variant is a compile error
until it has a text.

```rust
/// Why a request did not continue the session that it related to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    Mismatch,
    Dead,
    Timeout,
    Cap,
    Memory,
    Shape,
    Oversize,
    Compacted,
    Aborted,
    HeldTtl,
    Unrelayed,
}

impl FallbackReason {
    /// The text of the `reason=` field of the log lines.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mismatch => "mismatch",
            Self::Dead => "dead",
            Self::Timeout => "timeout",
            Self::Cap => "cap",
            Self::Memory => "memory",
            Self::Shape => "shape",
            Self::Oversize => "oversize",
            Self::Compacted => "compacted",
            Self::Aborted => "aborted",
            Self::HeldTtl => "held_ttl",
            Self::Unrelayed => "unrelayed",
        }
    }
}
```

`&'static str` is a string that lives for the complete run of the program. The
enum derives `Copy`: a value is some bytes without a heap part, so the code
can pass it by copy.

## The continuation of a request

```rust
/// One `tool_result` block of a request.
#[derive(Debug, PartialEq)]
pub struct ToolResultBlock {
    /// The `id` of the `tool_use` block that this block answers.
    pub tool_use_id: String,
    /// `is_error` of the block. `false` when the field is absent.
    pub is_error: bool,
    /// A string, or an array of `text` and `image` blocks.
    pub content: serde_json::Value,
}

/// The messages of a request after the transcript of the session.
#[derive(Debug, PartialEq)]
pub enum Continuation {
    /// The tail holds `tool_result` blocks for exactly the expected calls.
    ToolResults(Vec<ToolResultBlock>),
    /// The tail holds new user messages, and the session is `Idle`.
    NewUser(Vec<serde_json::Value>),
    /// The tail is equal to the last continuation of the session.
    Repeat,
    /// Any other shape. The session is stale.
    Other,
}
```

The function that classifies a request returns one `Continuation`. The
handler then decides with a `match`. The data of the kind is in the variant:
the tool results or the content blocks.

## Messages between a handler and the session loop

The session loop is the only code that touches the CLI process. A request
handler sends a command to the loop. The loop sends the outcome back.

```rust
/// The end of a turn, sent to the request handler.
#[derive(Debug)]
pub enum TurnOutcome {
    /// The response is complete. The handler sends it to the caller.
    Response(serde_json::Value),
    /// The request makes a fresh start or runs in flat mode.
    FallBack(FallbackReason),
    /// The turn failed. The handler sends the HTTP error to the caller.
    Failed(crate::error::ApiError),
}

/// A command of a request handler to the session loop.
#[derive(Debug)]
pub enum SessionCommand {
    /// Continue the session with the messages in `tail`.
    Continue {
        tail: Vec<serde_json::Value>,
        reply: tokio::sync::oneshot::Sender<TurnOutcome>,
    },
    /// End the session. `reason` goes to the log.
    Close { reason: FallbackReason },
}

/// A `tools/call` of the shim, with the id of its JSON-RPC request.
#[derive(Debug)]
pub struct RelayCall {
    /// The `id` of the JSON-RPC request. The answer uses the same id.
    pub json_rpc_id: serde_json::Value,
    /// The `name` field of `params`.
    pub name: String,
    /// The `arguments` field of `params`.
    pub arguments: serde_json::Value,
}
```

`tokio::sync::oneshot::Sender` is a channel for one value. The handler keeps
the `Receiver` and waits on it. The loop sends the outcome once. `mpsc` is the
channel for many values: one `Sender` for each handler and for the socket
task, one `Receiver` in the loop.

## The session loop

The loop reads five sources and handles one event at a time. `tokio::select!`
waits on all five and runs the arm of the first event.

```rust
/// The session loop reads five sources and handles one event at a time.
pub async fn run_session_loop(
    mut stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    mut calls_rx: tokio::sync::mpsc::Receiver<RelayCall>,
    mut commands_rx: tokio::sync::mpsc::Receiver<SessionCommand>,
    mut attached: tokio::sync::watch::Receiver<usize>,
) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tokio::select! {
            line = stdout.next_line() => {
                match line {
                    Ok(Some(line)) => handle_cli_line(&line),
                    Ok(None) | Err(_) => break, // the CLI ended its output
                }
            }
            Some(call) = calls_rx.recv() => handle_relay_call(call),
            Some(command) = commands_rx.recv() => handle_command(command),
            _ = interval.tick() => check_limits(),
            Ok(()) = attached.changed() => check_attached(*attached.borrow()),
        }
    }
}

fn handle_cli_line(_line: &str) { /* parse the event, update the state */ }
fn handle_relay_call(_call: RelayCall) { /* match the call, answer or hold */ }
fn handle_command(_command: SessionCommand) { /* continuation or close */ }
fn check_limits() { /* idle time, held time, maximum age, grace time */ }
fn check_attached(_requests: usize) { /* the grace time of "Caller gone" */ }
```

- `Ok(None)` from `next_line` is the end of stdout: the CLI process died.
- `Some(call) = calls_rx.recv()` waits for a relay call from the socket task.
  The pattern `Some(...)` makes the arm inactive when the channel is closed.
- `interval.tick()` wakes the loop each second for the limits.
- `attached.changed()` wakes the loop when the number of attached requests
  changes.

The session loop is an actor: one task owns the state of the session. No other
task needs a lock on the state.

## The attached requests

A request handler holds a guard. When the caller closes the connection, the
runtime drops the handler future. The drop of the guard tells the loop.

```rust
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::watch;

/// The requests that wait for the turn of one session.
#[derive(Clone)]
pub struct AttachedRequests {
    count: Arc<AtomicUsize>,
    /// Holds the number of attached requests. The session loop reads it.
    changes: watch::Sender<usize>,
}

impl Default for AttachedRequests {
    fn default() -> Self {
        Self::new()
    }
}

impl AttachedRequests {
    pub fn new() -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            changes,
        }
    }

    /// A receiver for the session loop. It reads the number of attached requests.
    pub fn subscribe(&self) -> watch::Receiver<usize> {
        self.changes.subscribe()
    }

    /// Register one request. The count decreases when the guard drops.
    pub fn attach(&self) -> AttachedGuard {
        let now = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        self.changes.send_replace(now);
        AttachedGuard(self.clone())
    }
}

/// One attached request. A dropped handler future drops the guard.
/// This is how the loop learns that the caller went away.
pub struct AttachedGuard(AttachedRequests);

impl Drop for AttachedGuard {
    fn drop(&mut self) {
        let now = self.0.count.fetch_sub(1, Ordering::SeqCst) - 1;
        self.0.changes.send_replace(now);
    }
}

pub async fn wait_for_change(attached: &mut watch::Receiver<usize>) -> Option<usize> {
    attached.changed().await.ok()?;
    Some(*attached.borrow_and_update())
}
```

- `Arc<AtomicUsize>` is a counter that many tasks share. `fetch_add` increases
  the counter and gives the old value in one step that no other thread can
  interrupt.
- `watch` is a channel with one value. Each `send_replace` wakes the loop.
- `impl Drop for AttachedGuard` is the ownership idea of Rust in one place:
  the owner of the guard goes away, and `drop` runs. The code that holds the
  guard needs no line for the cleanup.

## The match view of a message

`src/matching.rs`. The hash of a message covers `role` and `content` in
canonical JSON.

```rust
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// The value with every object key in sorted order, at every depth.
/// `serde_json` keeps the order of the input, so the sort must be explicit.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> =
                map.iter().map(|(k, v)| (k.clone(), sorted(v))).collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Canonical JSON: sorted keys, no whitespace. Two equal values always give
/// the same text, whatever the key order of the source was.
pub fn canonical_json(value: &Value) -> String {
    sorted(value).to_string()
}

/// The SHA-256 of the canonical JSON of `value`. A transcript is a list of
/// these hashes, one per message.
pub fn content_hash(value: &Value) -> [u8; 32] {
    Sha256::digest(canonical_json(value).as_bytes()).into()
}

/// The part of a message that takes part in the content match: `role` and
/// `content`. Every other field of the message is not compared.
pub fn match_view(message: &Value) -> Value {
    let role = message.get("role").cloned().unwrap_or(Value::Null);
    let content = message.get("content").cloned().unwrap_or(Value::Null);
    serde_json::json!({ "role": role, "content": content })
}

/// Drop every `cache_control` key, at every depth. The gateway and the clients
/// move these keys between requests; they are not part of the conversation.
pub fn without_cache_control(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| *k != "cache_control")
                .map(|(k, v)| (k.clone(), without_cache_control(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_cache_control).collect()),
        other => other.clone(),
    }
}
```

- `BTreeMap` is a map in key order. The collection into a `BTreeMap` and back
  sorts the keys.
- The other rules of the match view (string content, `is_error`, reasoning
  blocks) are functions of the same shape on `Value`.
- `*k != "cache_control"`: `k` is a reference to a `String`. The `*` removes
  one reference level for the comparison.
