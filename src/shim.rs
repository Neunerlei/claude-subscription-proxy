//! The plumbing of the relay channel: the `relay` subcommand that pipes
//! JSON-RPC lines between the stdio of the CLI and the socket of a session,
//! the bind of that socket, and the line-level JSON-RPC answers of the MCP
//! handshake (`initialize`, `ping`, `tools/list`).
//!
//! Two worlds meet in this module. The shim process runs `run_shim`:
//! synchronous code with no thread and no tokio runtime, because the shim
//! does no other work while it waits for a line. The proxy process owns the other
//! end of the socket: `bind_socket` opens it, and `handle_json_rpc_line` and
//! `parse_tools_call` read one line of the channel. The shim itself never
//! reads the JSON it pipes - all MCP logic stays in the proxy process.
//!
//! Rust concept: one loop over two file descriptors with `poll` (the
//! standard library has no wait on two blocking readers; a second thread
//! would need a second socket handle — the shape of a leak). Pattern
//! matching on `serde_json::Value` for the answers.

use crate::relay::{MCP_SERVER_NAME, RelayTools};
use serde_json::{Value, json};
use std::os::fd::AsRawFd;
use std::path::Path;

/// The decision for one `poll` result. The code does not read `errno`
/// directly: the `io::Error` of `last_os_error` carries it.
#[derive(Debug)]
enum PollDecision {
    /// `EINTR`: the wait was interrupted by a signal. Not the end of a
    /// side; the loop starts again.
    Retry,
    /// `poll` returned a ready count — one of the descriptors has news.
    Ready,
    /// The wait was bounded (the drain phase) and the bound is over.
    DrainBoundOver,
    /// Any other poll error: not readable as an end of a side, so the
    /// shim ends with it. The caller prints one line on stderr and exits
    /// with code 1.
    Fail(std::io::Error),
}

/// Classify one `poll` result.
///
/// * `error` - `std::io::Error::last_os_error()`, read after the call.
/// * `ready` - the return value of `poll`.
fn poll_decision(error: std::io::Error, ready: libc::c_int) -> PollDecision {
    match ready {
        n if n > 0 => PollDecision::Ready,
        0 => PollDecision::DrainBoundOver,
        _ => {
            if error.raw_os_error() == Some(libc::EINTR) {
                PollDecision::Retry
            } else {
                PollDecision::Fail(error)
            }
        }
    }
}

/// The failure of one shim run. Both cases end the shim with exit code 1,
/// and `main` prints one line on stderr for each, per the plan row "Shim
/// exit code" (04-03-live-sessions.md): `relay: cannot connect <path>:
/// <error>` when the socket cannot be connected, and `relay: poll failed:
/// <error>` when `poll` fails with an error other than `EINTR` — a poll
/// failure is not a connect failure, and the line must say which one
/// happened.
#[derive(Debug)]
pub enum ShimError {
    /// The socket of the session cannot be connected: the run or the
    /// session is gone, or the path is wrong.
    Connect(std::io::Error),
    /// `poll` failed with an error other than `EINTR`.
    Poll(std::io::Error),
}

impl std::fmt::Display for ShimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(error) => write!(f, "cannot connect: {error}"),
            Self::Poll(error) => write!(f, "poll failed: {error}"),
        }
    }
}

impl std::error::Error for ShimError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect(error) | Self::Poll(error) => Some(error),
        }
    }
}

/// Run the shim: pipe JSON-RPC lines between the stdio of the CLI and the
/// socket of the session. The proxy process holds all MCP logic.
///
/// The shim ends at whichever end comes first: the end of stdin (the CLI
/// died) or the end of the socket (the proxy ended the run or the
/// session). It must not wait for the other end — a second handle of the
/// socket would keep the connection open after a plain `drop`, the shim
/// would stay alive, and every flat request with tools would leak a
/// process and wait for the stderr reader.
///
/// At the end of stdin the shim stops its writing to the socket
/// (`shutdown(Write)`), so the proxy sees the end, and keeps writing what
/// the proxy still sends to stdout — for at most 2 seconds, then it exits
/// with code 0. At the end of the socket it exits with code 0 at once,
/// also while stdin is open.
///
/// What the proxy side receives at the end of stdin: every complete line
/// as it was written, then a trailing partial line — a last output of the
/// CLI without its newline — as ONE line with the newline added, so the
/// proxy's `read_until(b'\n')` returns it as a complete line.
///
/// `EINTR` from `poll` starts the wait again; it is not the end of a
/// side. Any other `poll` error ends the shim with
/// `ShimError::Poll`: the caller prints the `relay: poll failed: <error>`
/// line on stderr and exits with code 1 — the connect failure of the
/// answer carries its own line (`relay: cannot connect <path>: <error>`),
/// so the operator reads which of the two failed.
///
/// One loop over both descriptors with `poll`: the standard library has no
/// wait on two blocking readers, and a second thread would need a second
/// socket handle — the shape of the leak above. No thread.
///
/// * `socket_path` - the path of the session socket to connect to.
///
/// Returns `ShimError::Connect` when the socket cannot be connected, and
/// `ShimError::Poll` for a `poll` failure other than `EINTR`. The I/O
/// errors of the loop itself end their side like an end of stream does
/// and answer with `Ok(())`: the run is over, there is nothing left to
/// serve.
pub fn run_shim(socket_path: &str) -> Result<(), ShimError> {
    use std::io::{Read, Write};
    let mut socket =
        std::os::unix::net::UnixStream::connect(socket_path).map_err(ShimError::Connect)?;
    let mut stdin = std::io::stdin();
    let stdout = std::io::stdout();

    // The line buffers of the two directions: reads arrive in chunks, the
    // protocol speaks whole lines, so a chunk's tail waits for the rest.
    let mut stdin_line: Vec<u8> = Vec::new();
    let mut socket_line: Vec<u8> = Vec::new();
    // stdin is polled until its end; after it, only the socket is.
    let mut stdin_open = true;
    // The bound of the drain phase: from the end of stdin, what the proxy
    // still sends reaches stdout for at most 2 seconds.
    let mut drain_until: Option<std::time::Instant> = None;

    loop {
        // One descriptor per direction; `-1` means "not polled" (the
        // documented way to skip a slot of the array).
        let mut fds = [
            libc::pollfd {
                fd: if stdin_open { 0 } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout: libc::c_int = match drain_until {
            // During the drain the wait is bounded; when the bound is over,
            // `poll` returns 0 and the loop ends below.
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                remaining.as_millis().min(libc::c_int::MAX as u128) as libc::c_int
            }
            // Without a deadline the wait has no limit: an end of either
            // side wakes the loop.
            None => -1,
        };
        // SAFETY: `fds` is a valid array of `pollfd` in memory for the
        // whole call, and its length is the array length. `poll` writes
        // only the `revents` fields.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        match poll_decision(std::io::Error::last_os_error(), ready) {
            // A signal interrupted the wait: `EINTR` is not the end of a
            // side, the loop starts again.
            PollDecision::Retry => continue,
            // Every other poll error cannot be read as an end of a side:
            // the shim ends with the error: the caller prints the
            // `relay: poll failed` line on stderr and answers with exit
            // code 1.
            PollDecision::Fail(error) => return Err(ShimError::Poll(error)),
            // The drain bound is over (only reachable with a deadline).
            PollDecision::DrainBoundOver => break,
            // A descriptor has news: the two arms below read it.
            PollDecision::Ready => {}
        }

        // stdin of the shim: the CLI writes the turns here. POLLNVAL means
        // the descriptor is not open at all — treated as the end of stdin.
        if stdin_open
            && fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
        {
            let mut chunk = [0u8; 8192];
            match stdin.read(&mut chunk) {
                // The end of stdin, or a read error — an error ends the
                // side like the end of the stream does: the CLI is gone,
                // there is nothing left to forward from it.
                Ok(0) | Err(_) => {
                    stdin_open = false;
                    // The last line without a newline goes out as one
                    // line: the newline is added, so the proxy reads a
                    // complete line.
                    if !stdin_line.is_empty() {
                        stdin_line.push(b'\n');
                        if socket.write_all(&stdin_line).is_err() {
                            return Ok(());
                        }
                        stdin_line.clear();
                    }
                    // Then the proxy sees the end of this side.
                    if socket.shutdown(std::net::Shutdown::Write).is_err() {
                        return Ok(());
                    }
                    drain_until =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                }
                Ok(n) => {
                    stdin_line.extend_from_slice(&chunk[..n]);
                    while let Some(position) = stdin_line.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = stdin_line.drain(..=position).collect();
                        if socket.write_all(&line).is_err() {
                            // The proxy is gone: the run is over.
                            return Ok(());
                        }
                    }
                }
            }
        }

        // The socket: the proxy answers the handshake and (live mode) the
        // calls. POLLHUP with data still readable drains first — the read
        // below returns the rest, then the end.
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let mut chunk = [0u8; 8192];
            match socket.read(&mut chunk) {
                // The socket ended, or a read error — an error ends the
                // side like the end does: the proxy ended the run or the
                // session. Exit at once, while stdin may still be open.
                Ok(0) | Err(_) => return Ok(()),
                Ok(n) => {
                    socket_line.extend_from_slice(&chunk[..n]);
                    while let Some(position) = socket_line.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = socket_line.drain(..=position).collect();
                        let mut output = stdout.lock();
                        if output.write_all(&line).is_err() || output.flush().is_err() {
                            // The CLI is gone: nothing left to serve.
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// The MCP protocol version of the answer when the request carries none.
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// The version string of the relay server in `serverInfo`.
const SERVER_VERSION: &str = "2.0";

/// The JSON-RPC code for a method the server does not know.
const METHOD_NOT_FOUND: i64 = -32601;

/// Bind the socket of a session. The parent directory (the `run/` directory
/// of the credential) is created when it does not exist, because a fresh
/// credential gets its directories at first use. The proxy binds before it
/// starts the CLI, so the shim of the CLI finds the socket.
///
/// * `path` - the socket path `<STATE_DIR>/creds/<key>/run/<session-id>.sock`.
pub fn bind_socket(path: &Path) -> std::io::Result<tokio::net::UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    tokio::net::UnixListener::bind(path)
}

/// One `tools/call` of the CLI: the id to answer with, the sanitized tool
/// name, and the arguments. The live logic of a later phase matches the call
/// against the relay blocks of the model response and answers from the
/// result buffer.
#[derive(Debug)]
pub struct RelayCall {
    /// The `id` of the JSON-RPC request; the answer carries the same value.
    pub json_rpc_id: Value,
    /// The sanitized tool name, without the `mcp__relay__` prefix.
    pub name: String,
    /// The arguments of the call, as the CLI sent them.
    pub arguments: Value,
}

/// Read a `tools/call` request from one line of the channel. `None` for
/// every other line, and for a call without an `id` (a call without an id
/// cannot be answered).
///
/// * `line` - one line of newline-delimited JSON-RPC 2.0.
pub fn parse_tools_call(line: &str) -> Option<RelayCall> {
    let value: Value = serde_json::from_str(line).ok()?;
    let request = value.as_object()?;
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    // A missing `params` reads with defaults instead of failing, like
    // today's shim reads its request.
    let params = request.get("params").and_then(Value::as_object);
    Some(RelayCall {
        json_rpc_id: request.get("id").cloned()?,
        name: params
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        arguments: params
            .and_then(|params| params.get("arguments"))
            .cloned()
            // An absent or null field is an empty object, as today.
            .filter(|arguments| !arguments.is_null())
            .unwrap_or_else(|| json!({})),
    })
}

/// The answer to one line of the MCP channel, as one line of JSON, or `None`
/// when the line gets no answer.
///
/// The function runs in the proxy process, which holds the other end of the
/// socket; the shim forwards the answer to the CLI untouched. Flat mode
/// never answers a `tools/call`: the proxy stops the CLI when the response
/// is complete and returns the calls to the caller. The live logic of a
/// later phase answers from the result buffer.
///
/// * `line` - one line the shim forwarded: newline-delimited JSON-RPC 2.0.
/// * `tools` - the relay view of the request's tools, for `tools/list`.
pub fn handle_json_rpc_line(line: &str, tools: &RelayTools) -> Option<String> {
    // Tolerant like a stdio server: a line that is not JSON, a blank line,
    // or a JSON value that is not an object gets no answer.
    let value: Value = serde_json::from_str(line).ok()?;
    let request = value.as_object()?;
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let id = request.get("id");
    match method {
        "initialize" => {
            // The requested version is echoed when present and non-empty;
            // an absent or empty version gets the default, as today's shim
            // answers with Python's `or`.
            let version = request
                .get("params")
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Value::as_str)
                .filter(|version| !version.is_empty())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            answer(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": MCP_SERVER_NAME, "version": SERVER_VERSION },
                }),
            )
        }
        // The notification that closes the handshake: no answer.
        "notifications/initialized" => None,
        "ping" => answer(id, json!({})),
        "tools/list" => answer(id, json!({ "tools": tools.entries() })),
        // No answer in this batch: flat mode stops the CLI instead of
        // answering, and the live logic of a later phase answers.
        "tools/call" => None,
        _ => match id {
            // A notification without an id gets no answer; a request gets
            // the JSON-RPC "method not found" error.
            Some(id) => error_answer(
                Some(id),
                METHOD_NOT_FOUND,
                format!("method not found: {method}"),
            ),
            None => None,
        },
    }
}

/// Build the JSON-RPC response line with a `result`.
///
/// * `id` - the `id` of the request, whatever its JSON type. A missing id
///   becomes `null`, as today's shim answers.
/// * `result` - the result object of the answer.
fn answer(id: Option<&Value>, result: Value) -> Option<String> {
    let response = json!({
        "jsonrpc": "2.0",
        "id": id.cloned().unwrap_or(Value::Null),
        "result": result,
    });
    serde_json::to_string(&response).ok()
}

/// Build the JSON-RPC response line with an `error` object.
///
/// * `id` - the `id` of the request, whatever its JSON type.
/// * `code` - the JSON-RPC error code.
/// * `message` - the error message.
fn error_answer(id: Option<&Value>, code: i64, message: String) -> Option<String> {
    let response = json!({
        "jsonrpc": "2.0",
        "id": id.cloned().unwrap_or(Value::Null),
        "error": { "code": code, "message": message },
    });
    serde_json::to_string(&response).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::ToolDefinition;
    use crate::relay::RelayTools;

    /// The one tool of the `tools/list` example of
    /// `04-03-relay.example.md`.
    fn example_tools() -> RelayTools {
        RelayTools::new(&[ToolDefinition {
            name: "doc-lib_find_files".to_string(),
            description: Some("Find files by a glob.".to_string()),
            input_schema: json!({
                "type": "object",
                "properties": { "pattern": { "type": "string" } },
                "required": ["pattern"],
            }),
        }])
    }

    #[test]
    fn initialize_echoes_the_requested_version() {
        // The exact lines of the `initialize` example, byte for byte.
        let line = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"claude-code","version":"2.1.326"}}}"#;
        let answer =
            handle_json_rpc_line(line, &example_tools()).expect("initialize gets an answer");
        assert_eq!(
            answer,
            r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"relay","version":"2.0"}}}"#
        );
    }

    #[test]
    fn initialize_without_a_version() {
        let tools = example_tools();
        // Neither a `params` object nor a `protocolVersion` field: the
        // default version of the contract.
        for line in [
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize"}"#,
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#,
        ] {
            let answer = handle_json_rpc_line(line, &tools).expect("initialize gets an answer");
            assert_eq!(
                answer,
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"relay","version":"2.0"}}}"#
            );
        }
    }

    #[test]
    fn ping_answers_an_empty_object() {
        let answer = handle_json_rpc_line(
            r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
            &example_tools(),
        )
        .expect("ping gets an answer");
        assert_eq!(answer, r#"{"jsonrpc":"2.0","id":4,"result":{}}"#);
    }

    #[test]
    fn tools_list_returns_the_entries() {
        // The exact `tools/list` example, byte for byte: the sanitized
        // name, the description, the schema, and the size annotation.
        let answer = handle_json_rpc_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            &example_tools(),
        )
        .expect("tools/list gets an answer");
        assert_eq!(
            answer,
            concat!(
                r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"doc-lib_find_files","description":"Find files by a glob.","#,
                r#""inputSchema":{"type":"object","properties":{"pattern":{"type":"string"}},"required":["pattern"]},"#,
                r#""_meta":{"anthropic/maxResultSizeChars":500000}}]}}"#
            )
        );
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let answer = handle_json_rpc_line(
            r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#,
            &example_tools(),
        )
        .expect("a request with an id gets an answer");
        assert_eq!(
            answer,
            r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32601,"message":"method not found: resources/list"}}"#
        );
    }

    #[test]
    fn notification_has_no_answer() {
        let tools = example_tools();
        // The handshake notification of the CLI.
        assert_eq!(
            handle_json_rpc_line(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &tools
            ),
            None
        );
        // An unknown notification (no id) stays unanswered too.
        assert_eq!(
            handle_json_rpc_line(r#"{"jsonrpc":"2.0","method":"prompts/list"}"#, &tools),
            None
        );
    }

    #[test]
    fn a_line_that_is_not_json_has_no_answer() {
        let tools = example_tools();
        // Not JSON at all.
        assert_eq!(handle_json_rpc_line("not json", &tools), None);
        // A blank line.
        assert_eq!(handle_json_rpc_line("", &tools), None);
        assert_eq!(handle_json_rpc_line("   ", &tools), None);
        // JSON, but not an object.
        assert_eq!(handle_json_rpc_line("[1, 2]", &tools), None);
        assert_eq!(handle_json_rpc_line("null", &tools), None);
    }

    #[test]
    fn tools_call_has_no_answer_in_this_batch() {
        // The exact `tools/call` example: flat mode never answers a call,
        // the proxy stops the CLI when the response is complete. The live
        // logic of a later phase answers.
        let line = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"doc-lib_find_files","arguments":{"pattern":"**/*.md"}}}"#;
        assert_eq!(handle_json_rpc_line(line, &example_tools()), None);
    }

    #[test]
    fn parse_tools_call_reads_name_and_arguments() {
        let line = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"doc-lib_find_files","arguments":{"pattern":"**/*.md"}}}"#;
        let call = parse_tools_call(line).expect("the call parses");
        assert_eq!(call.json_rpc_id, json!(2));
        assert_eq!(call.name, "doc-lib_find_files");
        assert_eq!(call.arguments, json!({ "pattern": "**/*.md" }));
        // Another method is not a call.
        assert!(parse_tools_call(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).is_none());
    }

    #[test]
    fn the_answer_echoes_the_id_of_the_request() {
        // The id comes back whatever its JSON type is: here a string.
        let answer = handle_json_rpc_line(
            r#"{"jsonrpc":"2.0","id":"abc","method":"ping"}"#,
            &example_tools(),
        )
        .expect("ping gets an answer");
        assert_eq!(answer, r#"{"jsonrpc":"2.0","id":"abc","result":{}}"#);
    }

    #[tokio::test]
    async fn bind_socket_creates_the_parent_directory() {
        let directory = tempfile::tempdir().expect("temporary directory");
        // The `run` directory of the credential does not exist yet.
        let path = directory.path().join("run").join("session.sock");
        let listener = bind_socket(&path).expect("the bind creates the parent directory");
        assert!(path.exists(), "the socket file exists after the bind");
        drop(listener);
    }
}

/// The classification of the poll results, for the test below: `EINTR`
/// retries, every other error fails, a ready count and the drain bound
/// are the two non-error outcomes.
#[cfg(test)]
mod poll_tests {
    use super::*;

    #[test]
    fn poll_errors_are_classified() {
        // `EINTR` starts the loop again: a signal is not the end of a
        // side.
        let interrupted = std::io::Error::from_raw_os_error(libc::EINTR);
        assert!(matches!(
            poll_decision(interrupted, -1),
            PollDecision::Retry
        ));

        // Every other poll error ends the shim with the error: the
        // caller prints one line on stderr and exits with code 1.
        for code in [libc::EINVAL, libc::ENOMEM, libc::EBADF] {
            let error = std::io::Error::from_raw_os_error(code);
            match poll_decision(error, -1) {
                PollDecision::Fail(error) => {
                    assert_eq!(error.raw_os_error(), Some(code))
                }
                other => panic!("errno {code} must fail, got {other:?}"),
            }
        }

        // An error without an errno is a failure too.
        let plain = std::io::Error::other("not a syscall error");
        assert!(matches!(poll_decision(plain, -1), PollDecision::Fail(_)));

        // A ready count and the drain bound are not errors; the stale
        // `last_os_error` of a successful call is never read.
        assert!(matches!(poll_decision(stale(), 1), PollDecision::Ready));
        assert!(matches!(
            poll_decision(stale(), 0),
            PollDecision::DrainBoundOver
        ));
    }

    /// A placeholder error for the non-error results: `poll` succeeded
    /// and the decision must not read the stale value.
    fn stale() -> std::io::Error {
        std::io::Error::from_raw_os_error(libc::EINVAL)
    }
}
