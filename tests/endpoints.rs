//! Integration tests of the endpoints: every status of the contract in the
//! order of the checks, the open endpoints, a flat request without tools,
//! the passthrough stream, and the SIGTERM shutdown of the real binary.
//!
//! The stub CLI runs as `CLAUDE_BIN`; `STUB_SCRIPT` is one process-wide
//! variable, so every test that reaches the stub holds the common lock.
//! The lock is the standard-library mutex, and it is held across the
//! awaits of the request on purpose: it must span the whole request, or
//! another test could flip `STUB_SCRIPT` mid-flight.
#![allow(clippy::await_holding_lock)]

mod common;

use common::{
    TOKEN, allowed_rate_limit_line, assistant_line, flat_config, get, health_answers,
    past_reset_rate_limit_line, post_json, proxy_bin, rejected_rate_limit_line, result_line,
    set_stub_script, spawn_server, stub_bin, text_block, wait_until_healthy, write_script,
};

#[tokio::test]
async fn messages_401_without_a_credential() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    // No header at all: no credential.
    let response = common::request(
        &base,
        "POST",
        "/v1/messages",
        Vec::new(),
        br#"{"messages":[{"role":"user","content":"hi"}]}"#.to_vec(),
    )
    .await;
    assert_eq!(response.status, 401, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "authentication_error");
    assert_eq!(
        body["error"]["message"],
        "missing credential: send the subscription token as 'Authorization: Bearer <token>' (or 'x-api-key') - an sk-ant-oat* OAuth token (claude setup-token)"
    );
}

#[tokio::test]
async fn messages_401_with_another_prefix() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        // The metered API-key prefix of the old deployments: rejected.
        "sk-ant-api04-placeholder-from-the-gateway",
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 401, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "authentication_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("credential rejected"),
        "body: {}",
        response.body
    );
}

#[tokio::test]
async fn messages_400_for_a_body_that_is_not_json() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(&base, "/v1/messages", TOKEN, "not json".to_string()).await;
    assert_eq!(response.status, 400, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["message"], "invalid JSON body");
}

#[tokio::test]
async fn messages_400_for_empty_messages() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 400, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["message"], "messages array required");
}

#[tokio::test]
async fn messages_413_above_the_limit() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The limit of the test is low, so the test body stays small.
    let base = spawn_server(flat_config(
        dir.path(),
        &[("PROXY_MAX_REQUEST_BODY", "100")],
    ))
    .await;
    // The limit plus exactly one byte over: the body below is 100 bytes
    // of content in a JSON envelope that pushes it to 101 over the limit.
    // A body above the limit answers 413 even when it stops at the cap.
    let over = format!(
        r#"{{"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(120)
    );
    assert!(over.len() > 100, "the body must be over the limit");
    let response = post_json(&base, "/v1/messages", TOKEN, over).await;
    assert_eq!(response.status, 413, "body: {}", response.body);
    let body = response.json();
    // The contract gives the 413 an Anthropic-style body, not the plain
    // text of the web server.
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "request_too_large");
    assert_eq!(body["error"]["message"], "request body exceeds 100 bytes");
}

#[tokio::test]
async fn a_body_under_the_limit_that_is_not_json_is_400() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The same low limit, but the failing case here is not a size
    // problem: an empty body under the limit is a JSON parse failure,
    // and a read error of the body must not turn into a 413.
    let base = spawn_server(flat_config(
        dir.path(),
        &[("PROXY_MAX_REQUEST_BODY", "100")],
    ))
    .await;
    let response = post_json(&base, "/v1/messages", TOKEN, String::new()).await;
    assert_eq!(response.status, 400, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["message"], "invalid JSON body");
}

#[tokio::test]
async fn models_require_the_credential_shape_only() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = get(&base, "/v1/models", None).await;
    assert_eq!(response.status, 401, "the list demands a credential");
}

#[tokio::test]
async fn models_list_and_the_single_model() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = get(&base, "/v1/models", Some(TOKEN)).await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    let ids: Vec<&str> = body["data"]
        .as_array()
        .expect("a data array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("an id"))
        .collect();
    assert_eq!(ids, ["opus", "sonnet", "haiku"]);
    assert_eq!(body["has_more"], false);
    assert_eq!(body["first_id"], "opus");
    assert_eq!(body["last_id"], "haiku");
    for entry in body["data"].as_array().expect("a data array") {
        assert_eq!(entry["type"], "model");
        assert_eq!(entry["display_name"], entry["id"]);
        assert_eq!(entry["created_at"], "2026-01-01T00:00:00Z");
    }

    // The single model echoes the path parameter.
    let response = get(&base, "/v1/models/sonnet", Some(TOKEN)).await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["id"], "sonnet");
    assert_eq!(body["type"], "model");
    assert_eq!(body["display_name"], "sonnet");
    assert_eq!(body["created_at"], "2026-01-01T00:00:00Z");
}

#[tokio::test]
async fn health_shows_the_status() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = get(&base, "/health", None).await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["claude_bin"], stub_bin());
    assert_eq!(body["default_model"], "sonnet");
    // The effective mode of the configuration; the session registry of
    // phase 2 stays empty, so the numbers are 0. This file pins the flat
    // mode, so the health line reports it.
    assert_eq!(body["mode"], "flat");
    assert_eq!(body["live_sessions"], 0);
    assert_eq!(body["awaiting_results"], 0);
}

#[tokio::test]
async fn quota_shows_the_credential_after_a_request() {
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "final-answer.json",
        &serde_json::json!({
            "lines": [assistant_line("msg_1", &[text_block("Here.")]), result_line()],
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;

    // Before the first request no credential exists.
    let response = get(&base, "/quota", None).await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let before = response.json();
    let before = before["credentials"]
        .as_object()
        .expect("a credentials map")
        .len();
    assert_eq!(before, 0, "no credential served a request yet");

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);

    let response = get(&base, "/quota", None).await;
    let after = response.json();
    let credentials = after["credentials"].as_object().expect("a credentials map");
    assert_eq!(
        credentials.len(),
        1,
        "the credential of the request: {credentials:?}"
    );
    let snapshot = credentials.values().next().expect("one snapshot");
    assert_eq!(snapshot["status"], "allowed");
    assert_eq!(snapshot["config"]["session_window_s"], 18000);
    assert!(
        snapshot["session_turns"].as_u64().expect("a count") >= 1,
        "the served request is counted: {snapshot}"
    );
    // The key is the SHA-256 prefix of the token; no token is exposed.
    assert!(credentials.contains_key(common::credential_key_of(TOKEN).as_str()));
    assert!(
        !response.body.contains(TOKEN),
        "the token never reaches a response: {}",
        response.body
    );
}

#[tokio::test]
async fn a_flat_request_without_tools_answers_the_final_answer() {
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "final-answer.json",
        &serde_json::json!({
            "lines": [
                assistant_line("msg_1", &[text_block("All done: 42.")]),
                result_line(),
            ],
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[{"role":"user","content":"the answer?"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["id"], "msg_1");
    assert_eq!(body["model"], "claude-sonnet-5-5");
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["content"][0]["text"], "All done: 42.");
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["usage"]["input_tokens"], 10);
    assert_eq!(body["usage"]["output_tokens"], 5);
}

#[tokio::test]
async fn a_flat_run_with_tools_and_an_init_without_relay_is_502() {
    common::install_log_capture();
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The stand-in starts no relay server (`mcp: false`), so it writes
    // no init of its own — the script's raw `lines` carry one without the
    // relay entry: the shape of a CLI whose relay server did not start.
    // The run fails at that init line, before any response.
    let script = write_script(
        dir.path(),
        "init-without-relay.json",
        &serde_json::json!({
            "mcp": false,
            "lines": [
                serde_json::json!({"type":"system","subtype":"init","mcp_servers":[]}).to_string(),
                assistant_line("msg_1", &[text_block("I would call the relay tool.")]),
                result_line(),
            ],
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[{"role":"user","content":"call the tool"}],"tools":[{"name":"read","input_schema":{"type":"object"}}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 502, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "upstream_error");
    assert_eq!(
        body["error"]["message"],
        "relay MCP server not connected: missing"
    );
    // The turn line of the failed flat run (04-09-observability.md).
    assert!(
        common::log_contains("turn fail mode=flat sess=- turn=1 status=502"),
        "log: {:?}",
        common::log_lines()
            .iter()
            .filter(|line| line.contains("turn "))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_stream_without_tools_is_a_passthrough() {
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut lines = vec![common::message_start("msg_1")];
    lines.extend(common::text_stream_events(0, "Hello, caller."));
    lines.push(common::message_stop());
    lines.push(result_line());
    let script = write_script(
        dir.path(),
        "stream.json",
        &serde_json::json!({ "lines": lines }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    // The three headers of an SSE response.
    assert_eq!(response.header("content-type"), Some("text/event-stream"));
    assert_eq!(response.header("cache-control"), Some("no-cache"));
    // The server sets `connection: keep-alive`; the test client asked for
    // `connection: close`, so hyper appends it to the header value.
    assert!(
        response
            .header("connection")
            .is_some_and(|value| value.contains("keep-alive")),
        "connection: {:?}",
        response.header("connection")
    );
    // The stream events of the CLI ride as they arrive; the `assistant`
    // event does not.
    assert!(
        response.body.contains("event: message_start"),
        "{}",
        response.body
    );
    assert!(
        response.body.contains("event: content_block_delta"),
        "{}",
        response.body
    );
    assert!(
        response.body.contains("event: message_stop"),
        "{}",
        response.body
    );
    assert!(
        !response.body.contains("assistant"),
        "non-stream events do not ride: {}",
        response.body
    );
}

#[tokio::test]
async fn sigterm_ends_the_process_with_code_0() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    // A port for the child; the listener is dropped before the child binds.
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
    let port = probe.local_addr().expect("an address").port();
    drop(probe);
    let mut child = tokio::process::Command::new(proxy_bin())
        .env("PROXY_HOST", "127.0.0.1")
        .env("PROXY_PORT", port.to_string())
        .env("PROXY_STATE_DIR", dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // A test that fails before the SIGTERM must not leave a server.
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the real binary");
    let base = format!("http://127.0.0.1:{port}");
    wait_until_healthy(&base).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), health_answers(&base))
            .await
            .unwrap_or(false),
        "the server must be up"
    );

    // SIGTERM: the graceful shutdown of the contract, exit code 0.
    let pid = child.id().expect("the child has a pid");
    // SAFETY: `kill` with a pid of a live child process; the signal is a
    // constant.
    unsafe {
        assert_eq!(libc::kill(pid as libc::c_int, libc::SIGTERM), 0);
    }
    let status = child.wait().await.expect("wait for the exit");
    assert_eq!(status.code(), Some(0), "the exit code of SIGTERM is 0");
}

// ---------- the failure mapping of the classifier (04-02) ----------

/// A healthy flat run with the `rate_limit_event` (status `allowed`) that
/// CLI 2.1.345 writes after every response, then exit 3 before any
/// `result`. The type name of the event line matches the wording regex of
/// the classifier — the amendment of 2026-12-17 (04-02, "Failure
/// mapping") reads the stdout tail WITHOUT the `rate_limit_event` lines,
/// so the crash after a healthy response stays a 502 and never becomes a
/// 429.
#[tokio::test]
async fn a_healthy_response_then_exit_3_is_502_not_429() {
    common::install_log_capture();
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nexit 3\n",
        common::sh_quote(&assistant_line(
            "msg_1",
            &[text_block("the healthy answer")]
        )),
        common::sh_quote(&allowed_rate_limit_line()),
    );
    let bin = common::write_sh(dir.path(), &script);
    let base = spawn_server(flat_config(
        dir.path(),
        &[("CLAUDE_BIN", bin.to_str().expect("a utf-8 path"))],
    ))
    .await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[{"role":"user","content":"healthy-q"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 502, "body: {}", response.body);
    assert_eq!(
        response.json()["error"]["type"],
        "upstream_error",
        "body: {}",
        response.body
    );
    let body = response.json();
    let message = body["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("claude exit 3"),
        "the exit code names the failure: {message}"
    );
    assert!(common::log_contains(
        "turn fail mode=flat sess=- turn=1 status=502"
    ));
}

/// The same shape with a SIGKILL instead of an exit code: the classification
/// reads the negated signal number (-9), the tail keeps its
/// `rate_limit_event` with the status `allowed` — and stays no 429.
#[tokio::test]
async fn a_healthy_response_then_a_sigkill_is_502_not_429() {
    common::install_log_capture();
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nkill -9 $$\n",
        common::sh_quote(&assistant_line(
            "msg_1",
            &[text_block("the healthy answer")]
        )),
        common::sh_quote(&allowed_rate_limit_line()),
    );
    let bin = common::write_sh(dir.path(), &script);
    let base = spawn_server(flat_config(
        dir.path(),
        &[("CLAUDE_BIN", bin.to_str().expect("a utf-8 path"))],
    ))
    .await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[{"role":"user","content":"killed-q"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 502, "body: {}", response.body);
    assert_eq!(response.json()["error"]["type"], "upstream_error");
    let body = response.json();
    let message = body["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("claude exit -9"),
        "the killed process names the signal: {message}"
    );
}

/// The true 429 shapes stay 429 under the amendment: a rejected
/// `rate_limit_event` with exit 1 classifies through its status row, in
/// flat mode as in live mode.
#[tokio::test]
async fn a_rejected_rate_limit_event_with_exit_1_stays_a_429_in_flat() {
    common::install_log_capture();
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nexit 1\n",
        common::sh_quote(&rejected_rate_limit_line()),
    );
    let bin = common::write_sh(dir.path(), &script);
    let base = spawn_server(flat_config(
        dir.path(),
        &[("CLAUDE_BIN", bin.to_str().expect("a utf-8 path"))],
    ))
    .await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[{"role":"user","content":"rejected-q"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
    assert!(
        response.header("retry-after").is_some(),
        "the reset of the rejected window is in the future"
    );
}

/// The limit wording on the stdout tail (no `rate_limit_event` at all)
/// keeps its 429: the amendment removes only the event lines from the
/// wording input, not the wording of the CLI itself.
#[tokio::test]
async fn limit_wording_on_the_stdout_tail_stays_a_429() {
    common::install_log_capture();
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nexit 1\n",
        common::sh_quote(&assistant_line(
            "msg_1",
            &[text_block(
                "You've hit your usage limit — the limit will reset at 5pm (UTC)."
            )]
        )),
    );
    let bin = common::write_sh(dir.path(), &script);
    let base = spawn_server(flat_config(
        dir.path(),
        &[("CLAUDE_BIN", bin.to_str().expect("a utf-8 path"))],
    ))
    .await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[{"role":"user","content":"wording-q"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
}

/// The past reset of the capture of 2026-12-17 (`resetsAt` over): the 429
/// carries no `retry-after`, because the window is already over — in flat
/// mode.
#[tokio::test]
async fn the_past_reset_of_the_capture_is_a_429_without_retry_after_in_flat() {
    common::install_log_capture();
    let _guard = common::stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nexit 1\n",
        common::sh_quote(&past_reset_rate_limit_line()),
    );
    let bin = common::write_sh(dir.path(), &script);
    let base = spawn_server(flat_config(
        dir.path(),
        &[("CLAUDE_BIN", bin.to_str().expect("a utf-8 path"))],
    ))
    .await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"model":"sonnet","messages":[{"role":"user","content":"past-q"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
    assert!(
        response.header("retry-after").is_none(),
        "the past reset carries no retry-after: {:?}",
        response.header("retry-after")
    );
}
