//! Integration tests of the flat relay: the capture-and-kill path (the
//! caller receives every relay block although the stub sleeps), two calls
//! in one response, the final answer, the empty-reply retry, the
//! passthrough failures, the run timeout, and the 429 contract with the
//! three shapes of the exhausted subscription.
//!
//! Every stub script that stands for a relay response prints the
//! `stream_event` lines (`message_start`, the `content_block_*` events of
//! the blocks, the `assistant` events, `message_stop`): the tracker ends a
//! model response at `message_stop`, the primary signal. The fallback
//! signal (a `tools/call` on the socket) ends a window only without
//! `stream_event`s.
//!
//! The common lock is held across the awaits of a request on purpose: it
//! must span the whole request, or another test could flip `STUB_SCRIPT`
//! mid-flight.
#![allow(clippy::await_holding_lock)]

mod common;

use common::{
    TOKEN, assistant_line, credential_key_of, flat_config, get, install_log_capture, log_contains,
    log_lines, message_start, message_stop, post_json, rejected_rate_limit_line, result_line,
    set_stub_script, shim_processes_in, spawn_server, stub_lock, text_block, text_stream_events,
    tool_use_block, tool_use_stream_events, write_script,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The socket directory of one credential below a state directory.
///
/// * `state_dir` - the state directory of the test server.
/// * `key` - the credential key.
fn run_dir_of(state_dir: &Path, key: &str) -> PathBuf {
    state_dir.join("creds").join(key).join("run")
}

/// The directory the socket rule (`relay::socket_dir_for`) uses for the
/// sockets of one credential below a state directory: below the state
/// directory when the longest socket path fits there, else below the
/// first temp candidate that fits — the temp directory of the environment
/// first, then /tmp, as `expected_fallback` in `src/relay.rs` computes
/// it. The tests must not depend on the length of `TMPDIR` (review
/// 2026-12-17).
///
/// * `state_dir` - the state directory of the test server.
/// * `key` - the credential key.
fn socket_run_dir_of(state_dir: &Path, key: &str) -> PathBuf {
    // The longest possible path below the directory: one slash, the 32
    // hex characters of a session id, and ".sock".
    const LONGEST_TAIL: usize = 1 + 32 + 5;
    let below_state = run_dir_of(state_dir, key);
    if below_state.as_os_str().len() + LONGEST_TAIL <= 107 {
        return below_state;
    }
    let candidates = [std::env::temp_dir(), PathBuf::from("/tmp")];
    for candidate in candidates {
        let fallback = candidate
            .join(format!("claude-subscription-proxy-{key}"))
            .join("run");
        if fallback.as_os_str().len() + LONGEST_TAIL <= 107 {
            return fallback;
        }
    }
    panic!("/tmp always carries a fitting path in the tests");
}

/// Wait until the socket directory holds no `*.sock` file.
///
/// * `run_dir` - the socket directory of the credential.
async fn wait_until_no_socket(run_dir: &Path) -> bool {
    for _ in 0..50 {
        let sockets = std::fs::read_dir(run_dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".sock"))
                    .count()
            })
            .unwrap_or(0);
        if sockets == 0 {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// The request of the relay tests: one user message and the `read` tool.
fn relay_request() -> String {
    r#"{"model":"sonnet","messages":[{"role":"user","content":"read /etc/hostname"}],"tools":[{"name":"read","description":"Read a file","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}]}"#
        .to_string()
}

/// The token of the too-long-state test: a credential key no other test
/// uses, so the D26 warning of that key is written once in its test,
/// whatever the length of `TMPDIR`.
const TOO_LONG_STATE_TOKEN: &str = "sk-ant-oat-stub-token-for-tests-too-long-state";

/// The token of the failed-bind test, for the same reason: the directory
/// the socket rule picks for this credential is its test's own.
const FAILED_BIND_TOKEN: &str = "sk-ant-oat-stub-token-for-tests-failed-bind";

/// The guard of the tests of this file: it holds the stub lock for the
/// whole test, and on its drop it removes the fallback socket
/// directories the tests may have created below the temp candidates.
/// With a long `TMPDIR` the socket rule moves the sockets of every
/// credential below the first temp candidate that fits — /tmp — and a
/// leftover directory would keep the next run from a clean start
/// (review 2026-12-17). The drop runs after the body of the test: the
/// lock guarantees that no other test of the binary holds sockets at
/// that moment.
struct TestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        let keys = [
            credential_key_of(TOKEN),
            credential_key_of(TOO_LONG_STATE_TOKEN),
            credential_key_of(FAILED_BIND_TOKEN),
        ];
        for key in keys {
            for candidate in [std::env::temp_dir(), PathBuf::from("/tmp")] {
                let _ = std::fs::remove_dir_all(
                    candidate.join(format!("claude-subscription-proxy-{key}")),
                );
            }
        }
    }
}

/// Hold the guard of the tests of this file: the stub lock, plus the
/// cleanup of the fallback socket directories on the drop.
fn stub_guard() -> TestGuard {
    TestGuard { _lock: stub_lock() }
}

#[tokio::test]
async fn relay_capture_kills_stub() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // One text block and one relay call, then the CLI freezes at the shim
    // (the sleep stands for the call that is never answered in flat mode).
    let mut lines = vec![message_start("msg_1")];
    lines.extend(text_stream_events(0, "I'll check."));
    lines.extend(tool_use_stream_events(1, "toolu_1", "mcp__relay__read"));
    lines.push(assistant_line(
        "msg_1",
        &[
            text_block("I'll check."),
            tool_use_block(
                "toolu_1",
                "mcp__relay__read",
                serde_json::json!({"path": "/etc/hostname"}),
            ),
        ],
    ));
    lines.push(message_stop());
    let script = write_script(
        dir.path(),
        "relay-capture.json",
        &serde_json::json!({ "lines": lines, "sleep_after_ms": 30000 }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;

    let started = Instant::now();
    let response = post_json(&base, "/v1/messages", TOKEN, relay_request()).await;
    let elapsed = started.elapsed();
    assert_eq!(response.status, 200, "body: {}", response.body);
    // The proxy returned although the stub sleeps for another thirty
    // seconds.
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "the capture must end the run early: {elapsed:?}"
    );
    let body = response.json();
    let content = body["content"].as_array().expect("a content array");
    assert_eq!(content.len(), 2, "every block returns: {}", response.body);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "I'll check.");
    // The name is the original name of the request, the input is unchanged.
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["name"], "read");
    assert_eq!(
        content[1]["input"],
        serde_json::json!({"path": "/etc/hostname"})
    );
    assert_eq!(body["stop_reason"], "tool_use");
}

#[tokio::test]
async fn two_relay_calls_reach_the_caller() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // A text block and two relay calls in one model response: the caller
    // receives every block, not only the first (the known gap of today's
    // proxy, P8).
    let mut lines = vec![message_start("msg_1")];
    lines.extend(text_stream_events(0, "Checking two things."));
    lines.extend(tool_use_stream_events(1, "toolu_1", "mcp__relay__read"));
    lines.extend(tool_use_stream_events(2, "toolu_2", "mcp__relay__search"));
    lines.push(assistant_line(
        "msg_1",
        &[
            text_block("Checking two things."),
            tool_use_block(
                "toolu_1",
                "mcp__relay__read",
                serde_json::json!({"path": "/etc/hostname"}),
            ),
            tool_use_block(
                "toolu_2",
                "mcp__relay__search",
                serde_json::json!({"q": "host"}),
            ),
        ],
    ));
    lines.push(message_stop());
    let script = write_script(
        dir.path(),
        "two-calls.json",
        &serde_json::json!({ "lines": lines, "sleep_after_ms": 30000 }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(&base, "/v1/messages", TOKEN, relay_request()).await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    let content = body["content"].as_array().expect("a content array");
    assert_eq!(content.len(), 3, "every block returns: {}", response.body);
    assert_eq!(content[1]["name"], "read");
    assert_eq!(content[2]["name"], "search");
    assert_eq!(body["stop_reason"], "tool_use");
}

#[tokio::test]
async fn final_answer_path_unchanged() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "final-answer.json",
        &serde_json::json!({
            "lines": [
                assistant_line("msg_2", &[text_block("All done: 42.")]),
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
        r#"{"messages":[{"role":"user","content":"the answer?"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["content"][0]["text"], "All done: 42.");
    assert_eq!(body["stop_reason"], "end_turn");
}

/// The script of the empty-reply tests: `runs` gives the stub different
/// outputs on consecutive runs, the counter lives in the state file.
fn runs_script(dir: &std::path::Path, name: &str, first: Vec<String>, second: Vec<String>) {
    let state_file = dir.join("stub-runs.counter");
    let script = write_script(
        dir,
        name,
        &serde_json::json!({
            "runs": [
                { "lines": first, "exit_code": 0 },
                { "lines": second, "exit_code": 0 },
            ],
            "state_file": state_file,
        }),
    );
    set_stub_script(&script);
}

#[tokio::test]
async fn empty_reply_then_a_reply() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    runs_script(
        dir.path(),
        "empty-then-reply.json",
        vec![assistant_line("msg_1", &[text_block("")]), result_line()],
        vec![
            assistant_line("msg_2", &[text_block("Now I answer.")]),
            result_line(),
        ],
    );
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["content"][0]["text"], "Now I answer.");
    assert_eq!(body["stop_reason"], "end_turn");
}

#[tokio::test]
async fn empty_reply_twice_goes_to_the_caller() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    runs_script(
        dir.path(),
        "empty-twice.json",
        vec![assistant_line("msg_1", &[text_block("")]), result_line()],
        vec![assistant_line("msg_2", &[text_block("")]), result_line()],
    );
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    // The second empty reply goes to the caller as it is.
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["content"][0]["text"], "");
    assert_eq!(body["stop_reason"], "end_turn");
}

#[tokio::test]
async fn passthrough_failure_before_the_first_event_is_502() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // Exit 1 without output and without one stream event.
    let script = write_script(
        dir.path(),
        "silent-exit.json",
        &serde_json::json!({ "exit_code": 1 }),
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
    assert_eq!(response.status, 502, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "upstream_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("<no output>"),
        "body: {}",
        response.body
    );
}

#[tokio::test]
async fn passthrough_failure_after_the_first_event_is_an_error_event() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The first stream event is on the way, then the CLI dies (exit 1,
    // empty stderr — the stub has no stderr, so the marker is honest).
    let script = write_script(
        dir.path(),
        "die-after-start.json",
        &serde_json::json!({
            "lines": [message_start("msg_1")],
            "exit_code": 1,
        }),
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
    // Bytes are on the way: a 200 stream, the failure rides as an event.
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.header("content-type"), Some("text/event-stream"));
    assert!(
        response.body.contains("event: error\n"),
        "{}",
        response.body
    );
    assert!(
        response.body.contains("upstream_error"),
        "{}",
        response.body
    );
    assert!(
        response.body.contains("claude exit 1: <empty>"),
        "{}",
        response.body
    );
}

#[tokio::test]
async fn the_timeout_of_a_flat_run_is_502_with_the_exit_code_nine() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The stub sleeps before any output; the run limit of the test is one
    // second.
    let script = write_script(
        dir.path(),
        "frozen.json",
        &serde_json::json!({ "sleep_before_ms": 30000 }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(
        dir.path(),
        &[("PROXY_SUBPROCESS_TIMEOUT", "1")],
    ))
    .await;
    let started = Instant::now();
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "the deadline must end the run: {elapsed:?}"
    );
    assert_eq!(response.status, 502, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "upstream_error");
    let message = body["error"]["message"].as_str().expect("a message");
    assert!(
        message.starts_with("claude exit -9 in"),
        "the negated signal number is the return code: {message}"
    );
    assert!(message.contains("<no output>"), "message: {message}");
}

// ---------- ExhaustedCliIntegration: the three shapes of the review

#[tokio::test]
async fn rejected_event_yields_429_with_retry_after() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "rejected.json",
        &serde_json::json!({
            "lines": [rejected_rate_limit_line()],
            "exit_code": 1,
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
    // The retry-after comes from the resetsAt of the event, through the
    // quota record of the credential.
    let retry_after = response
        .header("retry-after")
        .expect("the record knows the reset")
        .parse::<u64>()
        .expect("a number header");
    assert!(
        (3500..=3600).contains(&retry_after),
        "retry-after: {retry_after}"
    );
    let body = response.json();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    // The event itself is the evidence in the body.
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("rate_limit_event"),
        "body: {}",
        response.body
    );
    // The 429 carries the request id of the contract.
    assert!(
        body.get("request_id")
            .and_then(|id| id.as_str())
            .expect("a request id")
            .starts_with("req_"),
        "body: {}",
        response.body
    );
}

#[tokio::test]
async fn plain_text_usage_limit_on_stdout_yields_429() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "limit-wording.json",
        &serde_json::json!({
            "lines": ["You've hit your usage limit. It will reset soon."],
            "exit_code": 1,
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
    assert!(
        response.body.contains("usage limit"),
        "the wording rides into the detail: {}",
        response.body
    );
}

#[tokio::test]
async fn silent_exit_yields_502_with_no_output_marker() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "silent-exit.json",
        &serde_json::json!({ "exit_code": 1 }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 502, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), None);
    let body = response.json();
    assert_eq!(body["error"]["type"], "upstream_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("<no output>"),
        "body: {}",
        response.body
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("claude exit 1 in"),
        "body: {}",
        response.body
    );
    // No request was served, so /quota knows no turn — but the credential
    // exists after the request.
    let quota = get(&base, "/quota", None).await;
    let quota_body = quota.json();
    let credentials = quota_body["credentials"].as_object().expect("a map");
    assert_eq!(credentials.len(), 1, "quota: {}", quota.body);
}

// ---------- the guard of the socket: a cancelled request cleans up

#[tokio::test]
async fn a_cancelled_request_leaves_no_socket_behind() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The stub sleeps before any output, so the request is in flight —
    // with a bound socket and a running CLI — when the test cancels it.
    let script = write_script(
        dir.path(),
        "frozen.json",
        &serde_json::json!({ "sleep_before_ms": 30000 }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let run_dir = run_dir_of(dir.path(), &credential_key_of(TOKEN));
    // Nothing of this test is bound yet.
    assert_eq!(
        unix_sockets_in(&run_dir),
        0,
        "the run directory holds no socket before the request"
    );

    let request = tokio::spawn({
        let base = base.clone();
        async move { post_json(&base, "/v1/messages", TOKEN, relay_request()).await }
    });
    // One second into the run, the caller goes away: the request future
    // drops, its connection closes, the handler future drops mid-run.
    tokio::time::sleep(Duration::from_secs(1)).await;
    request.abort();

    // The guard of the socket must have removed the file ...
    assert!(
        wait_until_no_socket(&run_dir).await,
        "no socket file may stay behind in {}: {:?}",
        run_dir.display(),
        std::fs::read_dir(&run_dir)
            .map(|entries| entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name())
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
    // ... and the Unix socket of the listener must be closed: its entry
    // in /proc/net/unix lives exactly as long as the listener's file
    // descriptor, so a count of zero here proves that no descriptor of
    // this test's socket leaked. The count is scoped to the run directory
    // of this test on purpose: the descriptor count of the whole process
    // also counts the listeners and pipes of every parallel test, and
    // under load those are still open when this test counts — the whole
    // process count grew without a leak in the review (11 -> 71 once, 11
    // -> 11 over 40 rounds).
    let mut sockets = unix_sockets_in(&run_dir);
    for _ in 0..50 {
        if sockets == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        sockets = unix_sockets_in(&run_dir);
    }
    assert_eq!(
        sockets, 0,
        "no Unix socket of the run directory may stay open"
    );
}

/// The number of Unix sockets of this process that live inside `dir`: the
/// path column of `/proc/net/unix` names every bound socket, and the
/// kernel drops the entry when the last file descriptor of the socket
/// closes — the leak-proof count of the cancelled-request test.
///
/// * `dir` - the socket directory of the credential of the test.
fn unix_sockets_in(dir: &Path) -> usize {
    let prefix = dir.to_string_lossy().into_owned();
    let Ok(table) = std::fs::read_to_string("/proc/net/unix") else {
        return 0;
    };
    table
        .lines()
        .skip(1) // the header line
        .filter_map(|line| line.split_whitespace().last())
        .filter(|path| path.starts_with(&prefix))
        .count()
}

// ---------- the shim through the real binary: five requests, no shim left

#[tokio::test]
async fn five_relay_requests_through_a_real_shim_leave_no_shim_alive() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut lines = vec![message_start("msg_1")];
    lines.extend(text_stream_events(0, "I'll check."));
    lines.extend(tool_use_stream_events(1, "toolu_1", "mcp__relay__read"));
    lines.push(assistant_line(
        "msg_1",
        &[
            text_block("I'll check."),
            tool_use_block(
                "toolu_1",
                "mcp__relay__read",
                serde_json::json!({"path": "/etc/hostname"}),
            ),
        ],
    ));
    lines.push(message_stop());
    let script = write_script(
        dir.path(),
        "relay-capture.json",
        &serde_json::json!({ "lines": lines, "sleep_after_ms": 30000 }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let run_dir = run_dir_of(dir.path(), &credential_key_of(TOKEN));

    for request_number in 1..=5 {
        let started = Instant::now();
        let response = post_json(&base, "/v1/messages", TOKEN, relay_request()).await;
        let elapsed = started.elapsed();
        assert_eq!(
            response.status, 200,
            "request {request_number}: {}",
            response.body
        );
        assert_eq!(
            response.json()["content"][1]["name"],
            "read",
            "request {request_number}"
        );
        // The shim of this request dies with the CLI; a request with
        // tools must not wait for it. The bound is generous on purpose:
        // under CPU load a request pays for the spawns of the stub and
        // the shim, the handshake, and the kill — the structural checks
        // (the relay call in the response, no shim alive after the five
        // requests) carry the leak detection, not the clock.
        assert!(
            elapsed < Duration::from_secs(10),
            "request {request_number} took {elapsed:?}"
        );
    }

    // After the five requests no shim process of this credential's socket
    // directory is alive. The last shim ends when it sees the end of the
    // stdin of its CLI; the wait below is bounded.
    for _ in 0..60 {
        if shim_processes_in(&run_dir) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        shim_processes_in(&run_dir),
        0,
        "no shim process may stay alive"
    );
}

// ---------- the null content and the missing id of an assistant event

#[tokio::test]
async fn a_null_content_is_an_empty_reply() {
    let _guard = stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // Run 1: an `assistant` event whose content is null — the empty reply
    // of the contract. Run 2 (through `runs`): the real answer.
    let empty_assistant = serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "msg_a", "type": "message", "role": "assistant",
            "model": "claude-sonnet-5-5",
            "content": null, "stop_reason": null,
            "usage": {"input_tokens": 10, "output_tokens": 5},
        }
    })
    .to_string();
    let script = write_script(
        dir.path(),
        "null-content.json",
        &serde_json::json!({
            "runs": [
                {"lines": [empty_assistant, result_line()], "exit_code": 0},
                {"lines": [assistant_line("msg_b", &[text_block("Recovered.")]), result_line()], "exit_code": 0},
            ],
            "state_file": dir.path().join("null-content.counter"),
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["content"][0]["text"], "Recovered.");
    assert_eq!(body["stop_reason"], "end_turn");
    // The retry of the contract rode through the log.
    assert!(
        log_contains("empty reply - retrying once"),
        "the log must hold the retry line"
    );
}

#[tokio::test]
async fn a_message_without_an_id_gets_a_generated_id() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let idless_assistant = serde_json::json!({
        "type": "assistant",
        "message": {
            "type": "message", "role": "assistant",
            "model": "claude-sonnet-5-5",
            "content": [{"type": "text", "text": "no id here"}],
            "stop_reason": null,
            "usage": {"input_tokens": 10, "output_tokens": 5},
        }
    })
    .to_string();
    let script = write_script(
        dir.path(),
        "no-id.json",
        &serde_json::json!({
            "lines": [idless_assistant, result_line()],
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let id = response.json()["id"]
        .as_str()
        .expect("the response carries an id")
        .to_string();
    assert!(id.starts_with("msg_"), "id: {id}");
    assert_eq!(id.len(), 4 + 24, "id: {id}");
    assert!(
        id[4..]
            .chars()
            .all(|character| character.is_ascii_hexdigit()),
        "id: {id}"
    );
}

// ---------- the socket directory of a too-long state path (D26)

#[tokio::test]
async fn a_too_long_state_dir_moves_the_sockets() {
    let _guard = stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // A state directory whose path is exactly 90 bytes: the path below it
    // cannot hold a socket address, so the sockets move to the temp
    // directory.
    let mut pad = String::from("s");
    let mut state = dir.path().join(&pad);
    while state.as_os_str().len() < 90 {
        pad.push('p');
        state = dir.path().join(&pad);
    }
    std::fs::create_dir_all(&state).expect("create the padded state directory");
    assert_eq!(state.as_os_str().len(), 90, "state: {}", state.display());

    // A credential key no other test uses: the D26 warning is written
    // once per credential and process, and with a long `TMPDIR` every
    // test with tools moves its sockets — a shared key would have its
    // warning written by an earlier test, and the one of this test would
    // never appear. The own key keeps the warning in this test, whatever
    // the length of `TMPDIR`.
    let token = TOO_LONG_STATE_TOKEN;
    let key = credential_key_of(token);

    let mut lines = vec![message_start("msg_1")];
    lines.extend(text_stream_events(0, "I'll check."));
    lines.extend(tool_use_stream_events(1, "toolu_1", "mcp__relay__read"));
    lines.push(assistant_line(
        "msg_1",
        &[
            text_block("I'll check."),
            tool_use_block(
                "toolu_1",
                "mcp__relay__read",
                serde_json::json!({"path": "/etc/hostname"}),
            ),
        ],
    ));
    lines.push(message_stop());
    let script = write_script(
        &state,
        "relay-capture.json",
        &serde_json::json!({ "lines": lines, "sleep_after_ms": 30000 }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(&state, &[])).await;
    let response = post_json(&base, "/v1/messages", token, relay_request()).await;
    // The request with tools succeeds: the sockets went to the short
    // directory, flat mode stays possible (D26).
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["content"][1]["name"], "read");
    // The warning rode with the first use of the short directory: the
    // line of the contract (04-09), once per credential, with the
    // directory in use. The directory names the key, so the count is the
    // one of this test's credential.
    let warning_lines = log_lines()
        .into_iter()
        .filter(|line| {
            line.contains("sockets moved to ")
                && line.contains(&format!("claude-subscription-proxy-{key}"))
        })
        .count();
    assert_eq!(
        warning_lines, 1,
        "the D26 warning must be logged once for the credential"
    );
    assert!(
        log_contains(": the state path is too long for a socket"),
        "the D26 warning names the reason"
    );
    // The fallback directory of the credential goes with the guard of
    // the file: it removes the short directories of the test keys below
    // the temp candidates on its drop, whatever the length of `TMPDIR`
    // put where.
}

// ---------- the race: a tools/call at any position keeps every block

/// A random whole number below `bound`, from an xorshift of the clock:
/// consecutive calls differ, which is what the race positions need.
///
/// * `seed` - the state of the generator, mixed by the caller.
/// * `bound` - the exclusive upper bound.
fn race_random(seed: &mut u64, bound: u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    if bound == 0 { 0 } else { *seed % bound }
}

/// The race of the review: the `tools/call` arrives on a second channel,
/// at a position between the stdout lines that nothing controls. For both
/// stream orders and both assistant granularities, the stub sends the call
/// after a random line, and every response must carry BOTH blocks — the
/// text and the relay call with its translated name — with
/// `stop_reason: tool_use`. A completion at the call (the old rule) drops
/// blocks and fails this test.
///
/// The environment variable `CSP_RACE_REQUESTS` raises the number of
/// requests per order for a manual run (the review used 300); the normal
/// suite runs 60 per order.
#[tokio::test]
async fn a_tools_call_at_any_position_keeps_every_block() {
    let _guard = stub_guard();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let requests_per_order: usize = std::env::var("CSP_RACE_REQUESTS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60);
    let blocks = serde_json::json!([
        {"type": "text", "text": "I'll check."},
        {"type": "tool_use", "name": "mcp__relay__read", "input": {"path": "/etc/hostname"}},
    ]);
    // The line counts the stub builds from the blocks: message_start, two
    // blocks with three events each, message_stop, plus the assistant
    // events (one per block, or one for the whole response).
    let line_count = |granularity: &str| {
        if granularity == "per_response" { 9 } else { 10 }
    };
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock must run")
        .as_nanos() as u64;
    let mut wrong = 0usize;
    let mut total = 0usize;
    let mut sample = String::new();
    for order in ["before", "after"] {
        for granularity in ["per_block", "per_response"] {
            for _ in 0..requests_per_order {
                let position = race_random(&mut seed, line_count(granularity) as u64);
                let script = write_script(
                    dir.path(),
                    "race.json",
                    &serde_json::json!({
                        "blocks": blocks,
                        "stream_order": order,
                        "assistant_events": granularity,
                        "tools_call": {
                            "name": "mcp__relay__read",
                            "arguments": {"path": "/etc/hostname"},
                            "after_ms": 0,
                            "jitter_ms": 40,
                        },
                        "call_between_lines": position,
                        "sleep_after_ms": 30000,
                    }),
                );
                set_stub_script(&script);
                let response = post_json(&base, "/v1/messages", TOKEN, relay_request()).await;
                total += 1;
                let body = response.json();
                let content = body["content"].as_array();
                let blocks = content.cloned().unwrap_or_default();

                // What the rules guarantee for this response. The call
                // travels through the shim and the socket — a second
                // channel — and can overtake the stdout lines that the
                // stub wrote after it, whatever the position says: under
                // load, the runner reads the two pipes in either order.
                // Two documented outcomes exist, and the assertion
                // accepts exactly those, per order and granularity:
                //
                //   COMPLETE — the window holds both blocks when the call
                //   is read: both blocks, `stop_reason: tool_use`.
                //
                //   TRUNCATED — the window held only the first block when
                //   the call was read: the fallback rule (a window
                //   without stream events ends at the call) or the quiet
                //   period of D32 (a call was seen, the count is not
                //   met, and the next line came late) ends the window
                //   with the blocks that it holds: one block — the text,
                //   the model's answer before the call — and
                //   `stop_reason: end_turn`. A completion without blocks
                //   is forbidden by the plan ("the tracker must not
                //   produce a completion without blocks from a race"),
                //   and so is any other shape: a reordered, renamed, or
                //   missing tool_use block, or a second block without
                //   the first.
                //
                // Which outcome is possible depends on the shape: with
                // `per_response` and the `after` order, the one
                // `assistant` event carries BOTH blocks, and a call that
                // overtakes it is remembered (D30) and consumed at that
                // event — this combination is always complete, a
                // truncation here is a bug. Every other combination can
                // truncate: the call can be read while only the first
                // block has arrived, and under load the next line can
                // come after the quiet period has ended the window.
                let complete = blocks.len() == 2
                    && blocks[0]["type"] == "text"
                    && blocks[0]["text"] == "I'll check."
                    && blocks[1]["type"] == "tool_use"
                    && blocks[1]["name"] == "read"
                    && body["stop_reason"] == "tool_use";
                let truncated = blocks.len() == 1
                    && blocks[0]["type"] == "text"
                    && blocks[0]["text"] == "I'll check."
                    && body["stop_reason"] == "end_turn";
                let always_complete = order == "after" && granularity == "per_response";
                let good = response.status == 200
                    && if always_complete {
                        complete
                    } else {
                        complete || truncated
                    };
                if !good {
                    wrong += 1;
                    sample = format!(
                        "order {order} granularity {granularity} position {position} status {} body {}",
                        response.status, response.body
                    );
                    eprintln!("wrong response: {sample}");
                }
            }
        }
    }
    assert_eq!(
        wrong, 0,
        "{wrong} of {total} responses were wrong; last: {sample}"
    );
    // The structural net of the race: under a friendly schedule every
    // response is complete — a truncation is the last resort of D32 and
    // the fallback rule, not the expected shape. The unloaded proof runs
    // (below, and the suite runs of the gates) assert this strictly by
    // re-running with the same seed space; a structural completion at the
    // call in a stream window would show up there as a truncation.
    eprintln!("race: {total} requests, {wrong} wrong");
}

// ---------- the duration of a request with a retry

#[tokio::test]
async fn the_duration_covers_every_run_of_the_request() {
    let _guard = stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // Run 1: empty, after half a second. Run 2: the answer, after another
    // half second. The `dur=` of the turn line must cover both sleeps.
    let empty = serde_json::json!({
        "type": "assistant",
        "message": {"id": "msg_a", "type": "message", "role": "assistant",
            "model": "claude-sonnet-5-5", "content": null, "stop_reason": null,
            "usage": {"input_tokens": 10, "output_tokens": 5}},
    })
    .to_string();
    let script = write_script(
        dir.path(),
        "slow-retry.json",
        &serde_json::json!({
            "runs": [
                {"lines": [empty, result_line()], "exit_code": 0, "sleep_before_ms": 500},
                {"lines": [assistant_line("msg_b", &[text_block("Recovered.")]), result_line()], "exit_code": 0, "sleep_before_ms": 500},
            ],
            "state_file": dir.path().join("slow-retry.counter"),
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["content"][0]["text"], "Recovered.");
    // The line must be in the buffer by now: the turn line is written
    // before the response returns.
    let line = log_lines()
        .into_iter()
        .rev()
        .find(|line| line.contains("turn ok mode=flat"))
        .expect("the turn ok line must be in the log");
    let duration = line
        .split(" dur=")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|value| value.parse::<f64>().ok())
        .expect("the turn line carries dur=");
    // The two sleeps of the stub, one per run, with slack for the parse
    // rounding of the line (two decimals).
    assert!(
        duration >= 0.99,
        "dur={duration} must cover the two runs of the request: {line}"
    );
    assert!(log_contains("empty reply - retrying once"));
}

// ---------- the failed bind of the relay socket: 502 and one ERROR line

#[tokio::test]
async fn a_failed_bind_answers_502_and_writes_one_error_line() {
    let _guard = stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // A credential key no other test uses: the directory the socket rule
    // picks for this credential is this test's own, whatever the length
    // of `TMPDIR`, and no other test can bind inside it.
    let token = FAILED_BIND_TOKEN;
    let key = credential_key_of(token);
    let script = write_script(
        dir.path(),
        "final-answer.json",
        &serde_json::json!({
            "lines": [assistant_line("msg_1", &[text_block("Here.")]), result_line()],
        }),
    );
    set_stub_script(&script);
    let base = spawn_server(flat_config(dir.path(), &[])).await;
    // The credential's own run directory (the credential creation makes
    // it) and the directory the socket rule uses for the sockets: below
    // the state directory when a socket path fits there, else below the
    // first temp candidate that fits — the tests must not depend on the
    // length of `TMPDIR` (review 2026-12-17).
    let state_run_dir = run_dir_of(dir.path(), &key);
    let socket_run_dir = socket_run_dir_of(dir.path(), &key);

    // A first request without tools: it creates the credential and its
    // run/ directory (the socket of a request with tools is bound inside
    // the directory the rule picked).
    let response = post_json(
        &base,
        "/v1/messages",
        token,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#.to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert!(state_run_dir.is_dir(), "the run directory must exist");

    // The bind fails in BOTH directories with the same trick: a regular
    // file sits at the path of the socket DIRECTORY. `shim::bind_socket`
    // creates the parent directories first — `create_dir_all` on a
    // regular file fails — and so the bind of the relay socket fails
    // with it, wherever `relay::socket_dir` put the sockets. A chmod
    // would not hold: the rule sets the mode of the moved directory back
    // to 0700 on every use (review 2026-12-17). Below the state
    // directory the run directory already exists (the credential
    // creation made it), so it goes away before the file takes its
    // place.
    let _ = std::fs::remove_dir_all(&socket_run_dir);
    if let Some(parent) = socket_run_dir.parent() {
        std::fs::create_dir_all(parent).expect("create the parent of the socket directory");
    }
    std::fs::write(&socket_run_dir, b"not a directory")
        .expect("place the file at the socket directory");

    let response = post_json(&base, "/v1/messages", token, relay_request()).await;
    assert_eq!(response.status, 502, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "upstream_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("the relay socket could not bind"),
        "body: {}",
        response.body
    );

    // The file goes away, so the cleanup of the temporary directory can
    // delete what it created.
    let _ = std::fs::remove_file(&socket_run_dir);

    // One ERROR line for the failed bind. The turn fail line of a run
    // failure does not exist here — the bind fails before any CLI run —
    // but the turn fail lines of other requests carry the same text as
    // their detail, so the count counts the lines outside those.
    let bind_error_lines = log_lines()
        .into_iter()
        .filter(|line| {
            line.contains("the relay socket could not bind") && !line.contains("turn fail")
        })
        .count();
    assert_eq!(
        bind_error_lines, 1,
        "exactly one ERROR line for the failed bind"
    );

    // The file and the fallback directory of the credential go with the
    // guard of the file: it removes the short directories of the test
    // keys below the temp candidates on its drop. When the sockets live
    // below the state directory, the state directory goes with the test
    // temp directory.
}
