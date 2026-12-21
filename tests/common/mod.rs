//! Shared helpers of the integration tests: the test server on a free
//! port, the stub CLI as `CLAUDE_BIN`, a raw HTTP/1.1 client (no HTTP
//! client crate is in the manifest), and the builders for the stub
//! scripts. The stub is a real child process: `STUB_SCRIPT` is one
//! process-wide variable, so every test that sets it — or sends a request
//! that reaches the stub — holds the one lock of this module.
//!
//! `#![allow(dead_code)]`: this module is compiled once per test binary,
//! and each binary uses only part of it.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use claude_subscription_proxy::config::Config;
use claude_subscription_proxy::credentials::CredentialRegistry;
use claude_subscription_proxy::routes::{AppState, router};
use claude_subscription_proxy::session::SessionRegistry;

/// The subscription token of the tests. The prefix decides the acceptance;
/// the key below is its SHA-256 prefix.
pub const TOKEN: &str = "sk-ant-oat-stub-token-for-tests";

/// The path of the stub CLI binary.
pub fn stub_bin() -> &'static str {
    env!("CARGO_BIN_EXE_stub-claude")
}

/// The path of the proxy binary (the `relay` subcommand tests use it too).
pub fn proxy_bin() -> &'static str {
    env!("CARGO_BIN_EXE_claude-subscription-proxy")
}

/// The credential key of a token, as the proxy computes it.
///
/// * `token` - the subscription token.
pub fn credential_key_of(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))[..16].to_string()
}

/// The one lock for `STUB_SCRIPT` and for every request that reaches the
/// stub: the tests of one binary share the process and the variable.
static STUB_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Hold the stub lock for the current test.
pub fn stub_lock() -> std::sync::MutexGuard<'static, ()> {
    STUB_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Point `STUB_SCRIPT` at the script of the current test.
///
/// * `path` - the path of the script (`write_script`).
pub fn set_stub_script(path: &Path) {
    // SAFETY: the only writer is a test that holds `stub_lock()`, and the
    // only reader on another thread is `build_env(std::env::vars())` at
    // request time — which also happens under the same lock, because every
    // request that spawns a CLI runs in a locked test.
    unsafe {
        std::env::set_var("STUB_SCRIPT", path);
    }
}

/// The guard of the tests of a live or endpoint binary: it holds the stub
/// lock for the whole test, and on its drop it removes the fallback
/// socket directory of the test credential below the temp candidates.
/// With a long `TMPDIR` the socket rule (D26) moves the sockets of every
/// credential below the first temp candidate that fits — `/tmp` — and a
/// leftover directory would keep the next run from a clean start (review
/// 2026-12-17). The drop runs after the body of the test: the lock
/// guarantees that no other test of the binary holds sockets at that
/// moment.
pub struct TestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        let key = credential_key_of(TOKEN);
        for candidate in [std::env::temp_dir(), PathBuf::from("/tmp")] {
            let _ =
                std::fs::remove_dir_all(candidate.join(format!("claude-subscription-proxy-{key}")));
        }
    }
}

/// Hold the guard of the tests of this binary: the stub lock, plus the
/// cleanup of the fallback socket directory on the drop. Drop-in
/// replacement for `stub_lock()` in every test that runs a request.
pub fn stub_guard() -> TestGuard {
    TestGuard { _lock: stub_lock() }
}

/// Write one stub script into the directory of the test; its path goes
/// into `STUB_SCRIPT`.
///
/// * `dir` - the temporary directory of the test.
/// * `name` - the file name of the script.
/// * `script` - the script as JSON.
pub fn write_script(dir: &Path, name: &str, script: &Value) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, script.to_string()).expect("write the stub script");
    path
}

/// A `Config` for one test: the state directory below a temporary
/// directory, the stub CLI as `CLAUDE_BIN`, and the real binary as
/// `PROXY_RELAY_BIN`. Overrides ride on top; the port is replaced by the
/// bound one in `spawn_server`.
///
/// * `state_dir` - the temporary state directory of the test.
/// * `overrides` - `PROXY_*` variable names and values for this test.
pub fn test_config(state_dir: &Path, overrides: &[(&str, &str)]) -> Config {
    let mut values = HashMap::new();
    values.insert(
        "PROXY_STATE_DIR".to_string(),
        state_dir.display().to_string(),
    );
    values.insert("PROXY_HOST".to_string(), "127.0.0.1".to_string());
    values.insert("CLAUDE_BIN".to_string(), stub_bin().to_string());
    values.insert("PROXY_RELAY_BIN".to_string(), proxy_bin().to_string());
    for (name, value) in overrides {
        values.insert(name.to_string(), value.to_string());
    }
    Config::from_map(&values).expect("the test configuration must parse")
}

/// A `Config` for one test that stands for flat mode: `test_config` with
/// `PROXY_SESSION_MODE=flat` pinned. The production default of the mode is
/// `live`, and since the live flow of 2.4.1 the proxy routes every request
/// that carries tools into a live session — a test that wants the flat
/// path of phase 1 must pin the mode, or its request holds a session open
/// (the stub reads stdin to the end, so against the open stdin of a live
/// session it never answers and the test wedges). The live-flow tests set
/// `live` explicitly on top of this helper's flat default.
///
/// * `state_dir` - the temporary state directory of the test.
/// * `overrides` - `PROXY_*` variable names and values for this test; they
///   win over the mode, so a test of the `flat` switch pins it itself.
pub fn flat_config(state_dir: &Path, overrides: &[(&str, &str)]) -> Config {
    let mut pinned = vec![("PROXY_SESSION_MODE", "flat")];
    pinned.extend_from_slice(overrides);
    test_config(state_dir, &pinned)
}

/// Start the server of one test in this process, on a free port (the port
/// of the config is replaced by the bound one). The server dies with the
/// runtime of the test.
///
/// * `config` - the configuration of the test (`test_config`).
pub async fn spawn_server(mut config: Config) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a free port");
    let port = listener.local_addr().expect("an address").port();
    config.port = port;
    let state = Arc::new(AppState {
        config: config.clone(),
        credentials: CredentialRegistry::new(),
        sessions: Arc::new(SessionRegistry::new()),
    });
    let app: Router = router(state);
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("the test server must serve");
    });
    format!("http://127.0.0.1:{port}")
}

/// Start the server of one test on a free port with a state the test built
/// itself. A memory scenario builds the `AppState` with a registry whose
/// cgroup root is a temporary directory
/// (`SessionRegistry::with_cgroup_root`) and passes the state here;
/// everything else is what `spawn_server` does.
///
/// * `state` - the shared state of the test server.
pub async fn spawn_server_with(state: Arc<AppState>) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a free port");
    let port = listener.local_addr().expect("an address").port();
    let app: Router = router(state);
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("the test server must serve");
    });
    format!("http://127.0.0.1:{port}")
}

// ---------- the raw HTTP/1.1 client

/// One response of the test client: the status, the lower-cased headers,
/// and the decoded body.
pub struct TestResponse {
    /// The HTTP status code.
    pub status: u16,
    /// The headers, as lower-cased name and value pairs.
    pub headers: Vec<(String, String)>,
    /// The body as text.
    pub body: String,
}

impl TestResponse {
    /// The value of one header, when present.
    ///
    /// * `name` - the lower-cased header name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name == name)
            .map(|(_, value)| value.as_str())
    }

    /// The body as JSON.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("the body is valid JSON")
    }
}

/// The Bearer header of the tests.
///
/// * `token` - the subscription token.
pub fn bearer_header(token: &str) -> (String, String) {
    ("authorization".to_string(), format!("Bearer {token}"))
}

/// Quote a string for the single quotes of the shell: the stand-in
/// scripts print their event lines with `printf '%s\n' <quoted>`.
///
/// * `text` - the string to quote.
pub fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Write one stand-in script as an executable file and return its path.
/// The kernel runs the shebang script; the flags of the argv builder are
/// ignored. The caller composes the body (`#!/bin/sh` first).
///
/// * `directory` - the temporary directory of the test.
/// * `script` - the script text, shebang line first.
pub fn write_sh(directory: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = directory.join("stand-in.sh");
    std::fs::write(&path, script).expect("the stand-in script must write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("the stand-in must be executable");
    path
}

/// The `system/init` line with a connected relay server (D3): the init
/// event the live stand-ins write once at the start.
pub fn init_line() -> String {
    json!({
        "type": "system", "subtype": "init",
        "mcp_servers": [{ "name": "relay", "status": "connected" }],
    })
    .to_string()
}

/// One `rate_limit_event` line with the status `allowed` and a future
/// reset — the event the real CLI 2.1.345 writes after every healthy
/// response (the raw captures of 2026-12-17). It arms nothing and holds
/// no limit.
pub fn allowed_rate_limit_line() -> String {
    let resets_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock must run")
        .as_secs()
        + 3600;
    json!({
        "type": "rate_limit_event",
        "rate_limit_info": {"status": "allowed", "resetsAt": resets_at},
    })
    .to_string()
}

/// One `rate_limit_event` line with the status `rejected` and the PAST
/// reset of the capture of 2026-12-17 (`resetsAt` 17:50 UTC, over): the
/// 429 goes out without a `retry-after`, because the window is over.
pub fn past_reset_rate_limit_line() -> String {
    json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "rejected", "resetsAt": 1797529800, "rateLimitType": "five_hour",
            "overageStatus": "rejected", "overageDisabledReason": "org_level_disabled_until",
            "isUsingOverage": false,
        },
    })
    .to_string()
}

/// One HTTP request over a raw connection. `Connection: close` makes the
/// server close after the response, so reading to the end is the whole
/// answer. A stream body arrives chunked and is decoded here.
///
/// * `base` - the base URL of the test server.
/// * `method` - the HTTP method.
/// * `path` - the path with the query.
/// * `headers` - the request headers.
/// * `body` - the request body (may be empty).
pub async fn request(
    base: &str,
    method: &str,
    path: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> TestResponse {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let authority = base.strip_prefix("http://").expect("an http base");
    let mut stream = tokio::net::TcpStream::connect(authority)
        .await
        .expect("connect to the test server");
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nhost: {authority}\r\nconnection: close\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (name, value) in &headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .await
        .expect("write the request head");
    stream
        .write_all(&body)
        .await
        .expect("write the request body");
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .expect("read the response");
    parse_response(&raw)
}

/// A `GET` with an optional credential.
///
/// * `base` - the base URL of the test server.
/// * `path` - the path.
/// * `token` - the subscription token, when the endpoint demands one.
pub async fn get(base: &str, path: &str, token: Option<&str>) -> TestResponse {
    let headers = token.map(bearer_header).into_iter().collect();
    request(base, "GET", path, headers, Vec::new()).await
}

/// A `POST` of a JSON body with the test credential.
///
/// * `base` - the base URL of the test server.
/// * `path` - the path.
/// * `token` - the subscription token.
/// * `body` - the JSON body as text.
pub async fn post_json(base: &str, path: &str, token: &str, body: String) -> TestResponse {
    request(
        base,
        "POST",
        path,
        vec![bearer_header(token)],
        body.into_bytes(),
    )
    .await
}

/// Split one raw response into the status, the headers and the body; a
/// chunked body is decoded.
///
/// * `raw` - the bytes of the whole response.
fn parse_response(raw: &[u8]) -> TestResponse {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("the response has a header block");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.lines();
    let status_line = lines.next().expect("a status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("a status code")
        .parse()
        .expect("a numeric status");
    let mut headers = Vec::new();
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "transfer-encoding" && value.contains("chunked") {
                chunked = true;
            }
            headers.push((name, value));
        }
    }
    let mut body = raw[split + 4..].to_vec();
    if chunked {
        body = dechunk(&body);
    }
    TestResponse {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// Decode a chunked body: the transfer encoding of a stream without a
/// length.
///
/// * `raw` - the chunked bytes.
fn dechunk(raw: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut rest = raw;
    while let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") {
        let size_text = String::from_utf8_lossy(&rest[..line_end]).into_owned();
        let size = usize::from_str_radix(size_text.trim().split(';').next().unwrap_or("0"), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        rest = &rest[line_end + 2..];
        let take = size.min(rest.len());
        body.extend_from_slice(&rest[..take]);
        rest = &rest[take..];
        // One empty line follows the data of each chunk.
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
    body
}

// ---------- the log capture

/// The captured log lines of the test binary. The server runs in this
/// process, so its `tracing` lines land here when a test installs the
/// capture.
static LOG_BUFFER: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

/// A writer that appends every formatted line into `LOG_BUFFER`.
struct LogBufferWriter;

impl std::io::Write for LogBufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let buffer = LOG_BUFFER.get_or_init(|| Mutex::new(Vec::new()));
        buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(String::from_utf8_lossy(buf).into_owned());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBufferWriter {
    type Writer = LogBufferWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogBufferWriter
    }
}

/// Install the log capture of the test binary, once. The capture runs at
/// DEBUG level: the repeated-request rule (D33) reports itself on the
/// debug line `session repeat sess=<id8> running=<true|false>`, and the
/// tests of the repeated request assert it — the subscriber is
/// process-wide, so the level is one decision for the whole binary. A test
/// that asserts a log line calls this first; the lines then land in the
/// buffer instead of nowhere (a test process has no subscriber by
/// default).
pub fn install_log_capture() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        // The default filter of the fmt subscriber shows the INFO and WARN
        // lines of the contract; the DEBUG level adds the repeat, the
        // response-end and the match-fail lines.
        tracing_subscriber::fmt()
            .with_writer(|| LogBufferWriter)
            .with_ansi(false)
            .with_target(false)
            .with_max_level(tracing::Level::DEBUG)
            .init();
    });
}

/// True when a captured log line contains `needle`.
///
/// * `needle` - the text to find.
pub fn log_contains(needle: &str) -> bool {
    let buffer = LOG_BUFFER.get_or_init(|| Mutex::new(Vec::new()));
    buffer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|line| line.contains(needle))
}

/// The captured log lines of the test binary, oldest first.
pub fn log_lines() -> Vec<String> {
    let buffer = LOG_BUFFER.get_or_init(|| Mutex::new(Vec::new()));
    buffer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The number of live shim processes whose socket path sits inside
/// `run_dir`: processes whose command line carries the proxy binary, the
/// `relay` subcommand, and a socket path below that directory. The run
/// directory prefix scopes the check to this test's credential — a parallel
/// test binary (or its own relay children) uses other paths.
///
/// * `run_dir` - the socket directory of the credential of the test.
pub fn shim_processes_in(run_dir: &Path) -> usize {
    let run_prefix = run_dir.to_string_lossy().into_owned();
    let mut count = 0;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.filter_map(|entry| entry.ok()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.chars().all(|character| character.is_ascii_digit()) {
                continue;
            }
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let args: Vec<String> = cmdline
                .split(|byte| *byte == 0)
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .filter(|arg| !arg.is_empty())
                .collect();
            if args.len() >= 3
                && args[0].contains("claude-subscription-proxy")
                && args[1] == "relay"
                && args[2].starts_with(&run_prefix)
            {
                count += 1;
            }
        }
    }
    count
}

/// The number of open file descriptors of this process, from
/// `/proc/self/fd`. The cancelled-request test uses it to check that the
/// socket of a dropped request did not leak a descriptor.
pub fn open_fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|entries| entries.count())
        .unwrap_or(0)
}

/// True when the server of the test answers `/health` with 200. One
/// connect attempt, no panic: the poll of a starting server uses it.
///
/// * `base` - the base URL of the test server.
pub async fn health_answers(base: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let authority = base.strip_prefix("http://").expect("an http base");
    let Ok(mut stream) = tokio::net::TcpStream::connect(authority).await else {
        return false;
    };
    let request_line =
        format!("GET /health HTTP/1.1\r\nhost: {authority}\r\nconnection: close\r\n\r\n");
    if stream.write_all(request_line.as_bytes()).await.is_err() {
        return false;
    }
    let mut raw = Vec::new();
    if stream.read_to_end(&mut raw).await.is_err() {
        return false;
    }
    String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 200")
}

/// Wait until the server of the test answers `/health`, or fail.
///
/// * `base` - the base URL of the test server.
pub async fn wait_until_healthy(base: &str) {
    for _ in 0..100 {
        if tokio::time::timeout(Duration::from_millis(300), health_answers(base))
            .await
            .unwrap_or(false)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the test server did not answer /health");
}

// ---------- the stub scripts

/// One `stream_event` line with the inner event of the CLI.
///
/// * `inner` - the inner event, as the CLI writes it.
pub fn stream_event(inner: Value) -> String {
    json!({ "type": "stream_event", "event": inner }).to_string()
}

/// The `message_start` stream event of one model response, with the usage
/// of the tests.
///
/// * `id` - the id of the model response.
pub fn message_start(id: &str) -> String {
    stream_event(json!({
        "type": "message_start",
        "message": {"id": id, "usage": {
            "input_tokens": 10, "output_tokens": 5,
            "cache_read_input_tokens": 100, "cache_creation_input_tokens": 200,
        }}
    }))
}

/// One `content_block_start` stream event.
///
/// * `index` - the position of the block in the content array.
/// * `block` - the content block, in its start shape.
pub fn content_block_start(index: usize, block: Value) -> String {
    stream_event(json!({
        "type": "content_block_start", "index": index, "content_block": block,
    }))
}

/// One `content_block_delta` stream event.
///
/// * `index` - the position of the block in the content array.
/// * `delta` - the delta of the block.
pub fn content_block_delta(index: usize, delta: Value) -> String {
    stream_event(json!({
        "type": "content_block_delta", "index": index, "delta": delta,
    }))
}

/// One `content_block_stop` stream event.
///
/// * `index` - the position of the block in the content array.
pub fn content_block_stop(index: usize) -> String {
    stream_event(json!({ "type": "content_block_stop", "index": index }))
}

/// The `message_stop` stream event: the primary end signal of a model
/// response.
pub fn message_stop() -> String {
    stream_event(json!({ "type": "message_stop" }))
}

/// One `assistant` event line: one model response slice with the usage of
/// the tests.
///
/// * `id` - the id of the model response (all slices share it).
/// * `blocks` - the content blocks of this event.
pub fn assistant_line(id: &str, blocks: &[Value]) -> String {
    json!({
        "type": "assistant",
        "message": {
            "id": id, "type": "message", "role": "assistant",
            "model": "claude-sonnet-5-5",
            "content": blocks, "stop_reason": null,
            "usage": {
                "input_tokens": 10, "output_tokens": 5,
                "cache_read_input_tokens": 100, "cache_creation_input_tokens": 200,
            }
        }
    })
    .to_string()
}

/// One `result` event line: the end of a CLI turn.
pub fn result_line() -> String {
    json!({"type": "result", "subtype": "success", "total_cost_usd": 0.0123}).to_string()
}

/// One `rate_limit_event` line with a rejection that resets in an hour.
pub fn rejected_rate_limit_line() -> String {
    let resets_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock must run")
        .as_secs()
        + 3600;
    json!({
        "type": "rate_limit_event",
        "rate_limit_info": {"status": "rejected", "resetsAt": resets_at},
    })
    .to_string()
}

/// One `text` content block.
///
/// * `text` - the text of the block.
pub fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// One `tool_use` content block.
///
/// * `id` - the id of the call.
/// * `name` - the name as the CLI wrote it (with the relay prefix).
/// * `input` - the input of the call.
pub fn tool_use_block(id: &str, name: &str, input: Value) -> Value {
    json!({ "type": "tool_use", "id": id, "name": name, "input": input })
}

/// The `tool_use` stream events of one block: start, delta, stop.
///
/// * `index` - the position of the block in the content array.
/// * `id` - the id of the call.
/// * `name` - the name as the CLI wrote it.
pub fn tool_use_stream_events(index: usize, id: &str, name: &str) -> Vec<String> {
    vec![
        content_block_start(
            index,
            json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
        ),
        content_block_delta(
            index,
            json!({"type": "input_json_delta", "partial_json": "{}"}),
        ),
        content_block_stop(index),
    ]
}

/// The `text` stream events of one block: start, delta, stop.
///
/// * `index` - the position of the block in the content array.
/// * `text` - the text of the block.
pub fn text_stream_events(index: usize, text: &str) -> Vec<String> {
    vec![
        content_block_start(index, json!({"type": "text", "text": ""})),
        content_block_delta(index, json!({"type": "text_delta", "text": text})),
        content_block_stop(index),
    ]
}
