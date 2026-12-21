//! Integration tests of the live request flow: the first request of a
//! conversation starts a session (2.4.1), a new user message continues it,
//! requests without tools or with `PROXY_SESSION_MODE=flat` run flat, a
//! pin change and a foreign session header start a new session (2.2.3),
//! the `hint=<yes|no>` flag is in the log while the header value is not,
//! the `match fail` debug line names why a request did not continue a
//! session (P2, O6), the second empty reply runs flat without a retry
//! (D29), `/health` counts the registry, the shutdown closes the sessions
//! (D18), and the stale sockets are removed at boot (2.1.1).
//!
//! The stand-in CLI is a `/bin/sh` script as `CLAUDE_BIN`: it prints the
//! `system/init` line once and answers every stdin line with the events of
//! one arm — the pattern of the unit tests of `src/session.rs`. A script
//! cannot connect to the relay socket, so tool results never reach it: the
//! three-turn scenario with tool results waits for the live protocol of
//! the stub CLI and is not in this batch. The scenarios here use either a
//! relay response (the session waits for results) or a final answer (the
//! session goes idle) as their first turn.
//!
//! The common lock is held across the awaits of a request on purpose: the
//! log buffer is process-wide, so the tests of this binary run one after
//! the other, and every log assertion reads only its own lines (the
//! `new_lines` helper slices the buffer since the test started).
#![allow(clippy::await_holding_lock)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use common::{
    TOKEN, assistant_line, bearer_header, credential_key_of, get, install_log_capture,
    log_contains, log_lines, message_start, message_stop, post_json, proxy_bin,
    rejected_rate_limit_line, request, result_line, spawn_server, test_config, text_block,
    tool_use_block, tool_use_stream_events, wait_until_healthy,
};

// ---------- the stand-in CLI: a `/bin/sh` script

/// Quote a string for the single quotes of the shell.
///
/// * `text` - the string to quote.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Write the stand-in script as an executable file. The flags of the argv
/// builder are ignored: the kernel runs the shebang script.
///
/// * `directory` - the temporary directory of the test.
/// * `script` - the script text.
fn write_stub(directory: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = directory.join("live-stub.sh");
    std::fs::write(&path, script).expect("the stub script must write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("the stub must be executable");
    path
}

/// The stand-in script: the init line once at the start, then one arm per
/// stdin line, numbered by the order of the lines. One CLI process serves
/// the turns of one session, so the arms follow the turns.
///
/// * `init` - the `system/init` line the script prints once.
/// * `arms` - the events of each stdin line, in order.
fn stub_script(init: &str, arms: &[String]) -> String {
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!("printf '%s\\n' {}\n", sh_quote(init)));
    script.push_str("n=0\nwhile IFS= read -r line; do\n  n=$((n+1))\n  case \"$n\" in\n");
    for (index, arm) in arms.iter().enumerate() {
        script.push_str(&format!(
            "    {}) printf '%s\\n' {} ;;\n",
            index + 1,
            sh_quote(arm)
        ));
    }
    script.push_str("  esac\ndone\n");
    script
}

/// The stand-in script that picks its answer by the content of the stdin
/// line: one CLI process per session starts at its own first user line, so
/// the content tells the sessions apart where arms by number cannot.
///
/// * `init` - the `system/init` line the script prints once.
/// * `default_events` - the events for a line that matches no rule.
/// * `rules` - the `(needle, events)` pairs, tried in order. The needle
///   rides raw into the `case` pattern: it must not carry shell syntax.
fn stub_script_for(init: &str, default_events: &str, rules: &[(&str, String)]) -> String {
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!("printf '%s\\n' {}\n", sh_quote(init)));
    script.push_str("while IFS= read -r line; do\n  case \"$line\" in\n");
    for (needle, events) in rules {
        script.push_str(&format!(
            "    *{needle}*) printf '%s\\n' {} ;;\n",
            sh_quote(events)
        ));
    }
    script.push_str(&format!(
        "    *) printf '%s\\n' {} ;;\n",
        sh_quote(default_events)
    ));
    script.push_str("  esac\ndone\n");
    script
}

/// One RAW case arm that sleeps, then prints the events: the turn stays in
/// flight while another request of the test arrives. The raw arms go
/// through `stub_script_raw` or `stub_script_raw_for` — the printing
/// helpers put their argument into a `printf` verbatim, so shell code in
/// them would be PRINTED, not run.
///
/// * `seconds` - the sleep, in the form `sleep` accepts (`2`, `0.5`).
/// * `events` - the event lines.
fn slow_answer(seconds: &str, events: &str) -> String {
    format!("sleep {seconds}; printf '%s\\n' {}", sh_quote(events))
}

/// The stand-in script with RAW case arms, numbered by the order of the
/// stdin lines: each arm is shell code of the test — a slow answer sleeps
/// before it prints (`slow_answer`), a death exits.
///
/// * `init` - the `system/init` line the script prints once.
/// * `arms` - the shell code of each stdin line, in order.
fn stub_script_raw(init: &str, arms: &[String]) -> String {
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!("printf '%s\\n' {}\n", sh_quote(init)));
    script.push_str("n=0\nwhile IFS= read -r line; do\n  n=$((n+1))\n  case \"$n\" in\n");
    for (index, arm) in arms.iter().enumerate() {
        script.push_str(&format!("    {}) {} ;;\n", index + 1, arm));
    }
    script.push_str("  esac\ndone\n");
    script
}

/// The stand-in script that picks its RAW case arm by the content of the
/// stdin line: the rules carry shell code (see `stub_script_raw`), the
/// needle rides raw into the `case` pattern.
///
/// * `init` - the `system/init` line the script prints once.
/// * `default_events` - the events for a line that matches no rule.
/// * `rules` - the `(needle, raw arm)` pairs, tried in order.
fn stub_script_raw_for(init: &str, default_events: &str, rules: &[(&str, String)]) -> String {
    let mut script = String::from("#!/bin/sh\n");
    script.push_str(&format!("printf '%s\\n' {}\n", sh_quote(init)));
    script.push_str("while IFS= read -r line; do\n  case \"$line\" in\n");
    for (needle, arm) in rules {
        script.push_str(&format!("    *{needle}*) {arm} ;;\n"));
    }
    script.push_str(&format!(
        "    *) printf '%s\\n' {} ;;\n",
        sh_quote(default_events)
    ));
    script.push_str("  esac\ndone\n");
    script
}

// ---------- the event lines of the stand-in

/// The `system/init` line with a connected relay server (D3).
fn init_line() -> String {
    json!({
        "type": "system", "subtype": "init",
        "mcp_servers": [{ "name": "relay", "status": "connected" }],
    })
    .to_string()
}

/// The lines of a final answer: one `assistant` event with text, then the
/// `result` event that ends the CLI turn (the last model response is
/// complete at the `result`).
///
/// * `id` - the id of the model response.
/// * `text` - the text of the answer.
fn final_answer_events(id: &str, text: &str) -> String {
    [assistant_line(id, &[text_block(text)]), result_line()].join("\n")
}

/// The lines of a relay response: `message_start`, the stream events of the
/// `tool_use` block, the `assistant` event with the block, `message_stop`.
/// The response goes out at the `message_stop`; the session waits for the
/// results afterwards.
///
/// * `id` - the id of the model response.
/// * `tool_id` - the `tool_use` id of the call.
/// * `tool_name` - the tool name as the CLI writes it (with the prefix).
fn relay_answer_events(id: &str, tool_id: &str, tool_name: &str) -> String {
    let mut lines = vec![message_start(id)];
    lines.extend(tool_use_stream_events(
        0,
        tool_id,
        &format!("mcp__relay__{tool_name}"),
    ));
    lines.push(assistant_line(
        id,
        &[tool_use_block(
            tool_id,
            &format!("mcp__relay__{tool_name}"),
            json!({}),
        )],
    ));
    lines.push(message_stop());
    lines.join("\n")
}

/// The lines of an empty reply: an `assistant` event without blocks, then
/// the `result` event.
///
/// * `id` - the id of the model response.
fn empty_reply_events(id: &str) -> String {
    [assistant_line(id, &[]), result_line()].join("\n")
}

// ---------- the requests

/// The tool definitions of the tests: one `read` tool.
fn tools() -> Value {
    json!([{
        "name": "read",
        "description": "Read a file",
        "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } },
    }])
}

/// A `/v1/messages` body with the tools of the tests.
///
/// * `messages` - the messages of the conversation.
/// * `model` - the model of the request.
fn request_with_tools(messages: Value, model: &str) -> String {
    json!({ "model": model, "messages": messages, "tools": tools() }).to_string()
}

// ---------- the log helpers

/// The captured log lines since `before`: the buffer is process-wide, so a
/// test asserts only on the lines of its own requests.
///
/// * `before` - the buffer length at the start of the test.
fn new_lines(before: usize) -> Vec<String> {
    log_lines().into_iter().skip(before).collect()
}

/// The value of one `name=value` field of a log line.
///
/// * `line` - the log line.
/// * `name` - the field name.
fn field(line: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    line.split(' ')
        .find_map(|token| token.strip_prefix(&prefix))
        .map(str::to_string)
}

/// The `turn ok mode=live` line of one turn number among the new lines.
///
/// * `new` - the lines since the test started.
/// * `turn` - the turn number as its text form.
fn turn_line_of(new: &[String], turn: &str) -> String {
    new.iter()
        .find(|line| {
            line.contains("turn ok mode=live") && field(line, "turn").as_deref() == Some(turn)
        })
        .cloned()
        .unwrap_or_else(|| panic!("the turn {turn} line must be in the log: {new:?}"))
}

/// Wait until a line carrying `needle` arrives among the NEW lines since
/// `before`. The log buffer is process-wide and the tests of this binary
/// run one after the other, so only the new lines are this test's — a wait
/// on the whole buffer would pass on a line of an earlier test.
///
/// * `before` - the buffer length at the start of the test.
/// * `needle` - the text the new line must contain.
/// * `secs` - the bound of the wait.
async fn wait_for_line(before: usize, needle: &str, secs: u64) {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            if new_lines(before).iter().any(|line| line.contains(needle)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the line '{needle}' did not arrive within {secs}s"));
}

// ---------- the tests

#[tokio::test]
async fn a_first_request_starts_a_live_session_and_returns_the_relay_call() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[relay_answer_events("msg_1", "toolu_1", "read")],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-relay-first" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    // The relay call is translated back to the name of the request, and
    // `stop_reason` says `tool_use`.
    let body = response.json();
    let content = body["content"].as_array().expect("a content array");
    assert_eq!(content.len(), 1, "body: {}", response.body);
    assert_eq!(content[0]["type"], "tool_use");
    assert_eq!(content[0]["name"], "read");
    assert_eq!(body["stop_reason"], "tool_use");

    // The log: the request opened a session without a header and served
    // the turn live, with the relay line for the call.
    let new = new_lines(before);
    let turn = turn_line_of(&new, "1");
    assert_eq!(
        field(&turn, "sess").map(|sess| sess.len()),
        Some(8),
        "the turn line shows the first 8 characters: {turn}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("session open sess=") && line.contains("hint=no")),
        "the session opened without a header: {new:?}"
    );
    assert!(
        new.iter().any(|line| line.contains("relay sess=")
            && line.contains("calls=1")
            && line.contains("names=read")),
        "the relay line names the call: {new:?}"
    );
}

#[tokio::test]
async fn a_new_user_message_continues_the_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[
            final_answer_events("msg_1", "flow-continue-answer"),
            final_answer_events("msg_2", "flow-continue-second"),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-continue-first" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "flow-continue-answer");

    // The second request carries the conversation back — the assistant
    // message exactly as turn 1 returned it — and one new user message.
    let answer = first.json()["content"].clone();
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([
                { "role": "user", "content": "flow-continue-first" },
                { "role": "assistant", "content": answer },
                { "role": "user", "content": "flow-continue-next" },
            ]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "flow-continue-second",
        "body: {}",
        second.body
    );

    // Turn 2 runs in the same session, as a new-user continuation.
    let new = new_lines(before);
    let turn1 = turn_line_of(&new, "1");
    let turn2 = turn_line_of(&new, "2");
    assert_eq!(
        field(&turn1, "sess"),
        field(&turn2, "sess"),
        "turn 2 continues the session of turn 1: {turn1} | {turn2}"
    );
    let sess = field(&turn2, "sess").expect("the sess field");
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("session continue sess={sess} kind=user"))),
        "the continuation line names the session and the kind: {new:?}"
    );
}

#[tokio::test]
async fn a_request_without_tools_runs_flat() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[final_answer_events("msg_1", "flow-no-tools")],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    // No `tools` in the body: the request runs flat, whatever the mode.
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        json!({
            "model": "sonnet",
            "messages": [{ "role": "user", "content": "flow-no-tools" }],
        })
        .to_string(),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["content"][0]["text"], "flow-no-tools");

    let new = new_lines(before);
    assert!(
        !new.iter().any(|line| line.contains("session open")),
        "a flat run holds no session: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat turn line: {new:?}"
    );
}

#[tokio::test]
async fn flat_mode_runs_flat() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[relay_answer_events("msg_1", "toolu_1", "read")],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
            ("PROXY_SESSION_MODE", "flat"),
        ],
    ))
    .await;
    let before = log_lines().len();

    // The request carries tools, but the mode is flat: no session opens.
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-mode-flat" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let content = response.json()["content"]
        .as_array()
        .expect("a content array")
        .clone();
    assert_eq!(content.len(), 1, "body: {}", response.body);
    assert_eq!(content[0]["name"], "read");

    let new = new_lines(before);
    assert!(
        !new.iter().any(|line| line.contains("session open")),
        "flat mode holds no session: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat turn line: {new:?}"
    );
}

#[tokio::test]
async fn a_pin_change_starts_a_new_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[
            final_answer_events("msg_1", "flow-pin-answer"),
            final_answer_events("msg_2", "flow-pin-second"),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-pin-first" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);

    // Another model is another pin: the session cannot continue, the
    // request is a fresh start.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([
                { "role": "user", "content": "flow-pin-first" },
                { "role": "user", "content": "flow-pin-next" },
            ]),
            "haiku",
        ),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);

    let new = new_lines(before);
    let opens: Vec<String> = new
        .iter()
        .filter(|line| line.contains("session open sess="))
        .filter_map(|line| field(line, "sess"))
        .collect();
    assert_eq!(opens.len(), 2, "two sessions opened: {new:?}");
    assert_ne!(opens[0], opens[1], "the pin change starts a new session");
    assert!(
        !new.iter().any(|line| line.contains("session continue")),
        "no continuation happened: {new:?}"
    );
    // The second request is turn 1 of the new session.
    let turn_lines: Vec<&String> = new
        .iter()
        .filter(|line| line.contains("turn ok mode=live"))
        .collect();
    assert_eq!(turn_lines.len(), 2, "two live turns: {new:?}");
    assert_eq!(
        field(turn_lines[1], "sess"),
        Some(opens[1].clone()),
        "the second turn belongs to the new session: {new:?}"
    );
    assert_eq!(field(turn_lines[1], "turn").as_deref(), Some("1"));
}

#[tokio::test]
async fn a_foreign_session_header_does_not_continue_a_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[
            final_answer_events("msg_1", "flow-foreign-answer"),
            final_answer_events("msg_2", "flow-foreign-other"),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    // The first conversation announces itself with a session header.
    let first = request(
        &base,
        "POST",
        "/v1/messages",
        vec![
            bearer_header(TOKEN),
            ("x-session-id".to_string(), "conv-alpha-1".to_string()),
        ],
        request_with_tools(
            json!([{ "role": "user", "content": "flow-foreign-first" }]),
            "sonnet",
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);

    // A request with the session id of ANOTHER conversation and other
    // content: the header narrows the candidate set to the sessions that
    // hold the value — none — so the request is a fresh start, and the
    // old session stays untouched.
    let second = request(
        &base,
        "POST",
        "/v1/messages",
        vec![
            bearer_header(TOKEN),
            ("x-session-id".to_string(), "conv-beta-22".to_string()),
        ],
        request_with_tools(
            json!([{ "role": "user", "content": "flow-foreign-second" }]),
            "sonnet",
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);

    let new = new_lines(before);
    let opens: Vec<String> = new
        .iter()
        .filter(|line| line.contains("session open sess="))
        .filter_map(|line| field(line, "sess"))
        .collect();
    assert_eq!(
        opens.len(),
        2,
        "the second request started its own session: {new:?}"
    );
    assert_ne!(opens[0], opens[1], "two conversations: {new:?}");
    assert!(
        !new.iter().any(|line| line.contains("session continue")),
        "a foreign session id continues nothing: {new:?}"
    );
    // Both sessions are alive: the old one was not closed.
    let health = get(&base, "/health", None).await;
    assert_eq!(health.json()["live_sessions"], 2, "body: {}", health.body);
}

#[tokio::test]
async fn the_hint_flag_is_in_the_log_and_the_value_is_not() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[
            final_answer_events("msg_1", "flow-hint-answer"),
            final_answer_events("msg_2", "flow-hint-second"),
            final_answer_events("msg_3", "flow-hint-third"),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    // Turn 1 with a session header.
    let first = request(
        &base,
        "POST",
        "/v1/messages",
        vec![
            bearer_header(TOKEN),
            (
                "x-litellm-session-id".to_string(),
                "hintflag-xyz-1".to_string(),
            ),
        ],
        request_with_tools(
            json!([{ "role": "user", "content": "flow-hint-first" }]),
            "sonnet",
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);

    // Turn 2 with the same header: the session continues with `hint=yes`.
    let answer = first.json()["content"].clone();
    let second = request(
        &base,
        "POST",
        "/v1/messages",
        vec![
            bearer_header(TOKEN),
            (
                "x-litellm-session-id".to_string(),
                "hintflag-xyz-1".to_string(),
            ),
        ],
        request_with_tools(
            json!([
                { "role": "user", "content": "flow-hint-first" },
                { "role": "assistant", "content": answer },
                { "role": "user", "content": "flow-hint-next" },
            ]),
            "sonnet",
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);

    // Turn 3 without the header: the content match still continues the
    // session, with `hint=no`.
    let answer2 = second.json()["content"].clone();
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([
                { "role": "user", "content": "flow-hint-first" },
                { "role": "assistant", "content": answer },
                { "role": "user", "content": "flow-hint-next" },
                { "role": "assistant", "content": answer2 },
                { "role": "user", "content": "flow-hint-last" },
            ]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);

    // The flag is in the session lines of this test — `yes` for the two
    // requests with the header, `no` for the third — and the value itself
    // is in no line at all.
    let new = new_lines(before);
    let open_line = new
        .iter()
        .find(|line| line.contains("session open sess="))
        .expect("the session opened");
    assert!(open_line.contains("hint=yes"), "open line: {open_line}");
    let continues: Vec<&String> = new
        .iter()
        .filter(|line| line.contains("session continue sess="))
        .collect();
    assert_eq!(continues.len(), 2, "two continuations: {new:?}");
    assert!(
        continues[0].contains("kind=user") && continues[0].contains("hint=yes"),
        "the second request had the header: {}",
        continues[0]
    );
    assert!(
        continues[1].contains("kind=user") && continues[1].contains("hint=no"),
        "the third request had none: {}",
        continues[1]
    );
    assert!(
        !new.iter().any(|line| line.contains("hintflag-xyz-1")),
        "the header value is never logged: {new:?}"
    );
    let turn3 = turn_line_of(&new, "3");
    assert_eq!(field(&turn3, "turn").as_deref(), Some("3"));
}

/// The `match fail` diagnostic: a request that does not continue a session
/// of its credential writes one debug line per such session — the first
/// message whose hash differs, and why. A changed text in the history is
/// `why=content`, a rewritten `tool_use` id is `why=tool_use_id`, and a
/// request that matches nothing fresh-starts.
#[tokio::test]
async fn a_request_that_does_not_continue_logs_the_match_fail_line() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // (a) The first session answered with a final answer; a request with
    //     the same first message and a changed text in the history differs
    //     at the assistant message: `why=content`.
    let script = stub_script(&init_line(), &[final_answer_events("msg_1", "the answer")]);
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "match-fail-first" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let new = new_lines(before);
    let turn = turn_line_of(&new, "1");
    let sess = field(&turn, "sess").expect("the turn line shows the session");
    // The changed text rides in the assistant message of the history.
    let changed = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([
                { "role": "user", "content": "match-fail-first" },
                { "role": "assistant", "content": "a changed answer" },
            ]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(changed.status, 200, "body: {}", changed.body);
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("match fail sess={sess} at=1 why=content"))),
        "the content match fail of the first session: {new:?}"
    );
    // The request that matches nothing is a fresh session.
    assert_eq!(
        new.iter()
            .filter(|line| line.contains("session open sess="))
            .count(),
        2,
        "the changed request fresh-started: {new:?}"
    );

    // (b) The `tool_use` id rewritten: `why=tool_use_id`. The first
    //     session of (a) went idle; a relay response keeps a `tool_use`
    //     block in the history, so this session starts with one.
    let before = log_lines().len();
    let relay_script = stub_script(
        &init_line(),
        &[relay_answer_events("msg_1", "toolu_1", "read")],
    );
    let relay_bin = write_stub(dir.path(), &relay_script);
    let relay_base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", relay_bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let relay = post_json(
        &relay_base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "match-fail-relay" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(relay.status, 200, "body: {}", relay.body);
    let relay_turn = turn_line_of(&new_lines(before), "1");
    let relay_sess = field(&relay_turn, "sess").expect("the turn line shows the session");
    // The history carries the tool_use block with a rewritten id.
    let mut content = relay.json()["content"].clone();
    content[0]["id"] = json!("toolu_rewritten");
    let rewritten = post_json(
        &relay_base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([
                { "role": "user", "content": "match-fail-relay" },
                { "role": "assistant", "content": content },
            ]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(rewritten.status, 200, "body: {}", rewritten.body);
    let new = new_lines(before);
    assert!(
        new.iter().any(
            |line| line.contains(&format!("match fail sess={relay_sess} at=1"))
                && line.contains("why=tool_use_id")
        ),
        "the tool_use_id match fail of the relay session: {new:?}"
    );
}

#[tokio::test]
async fn a_fallback_goes_to_a_fresh_start_then_to_flat() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The first reply is empty; the corrective turn answers empty too.
    // The outcome is `RunFlat` (D29), and the flat run answers what its
    // one run gives — the empty reply, without a retry of its own.
    let script = stub_script(
        &init_line(),
        &[empty_reply_events("msg_1"), empty_reply_events("msg_2")],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-empty-twice" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);

    // The live part: the corrective turn, then the flat retry.
    assert!(
        log_contains("empty reply - corrective turn"),
        "the first empty reply sends the corrective turn"
    );
    assert!(
        log_contains("reply still empty - flat retry"),
        "the second empty reply sends the request flat"
    );
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session lost sess=") && line.contains("reason=empty_twice")),
        "the session ended with the reason of the second empty reply: {new:?}"
    );
    // The flat run: one CLI run, no empty-reply retry, no failure.
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the request: {new:?}"
    );
    assert!(
        !new.iter()
            .any(|line| line.contains("empty reply - retrying once")),
        "the flat run after a second empty reply has no retry of its own (D29): {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("turn fail")),
        "the empty reply is a 200, not a failure: {new:?}"
    );
}

#[tokio::test]
async fn health_counts_the_sessions() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The sessions tell themselves apart by the text of the first user
    // line: the first conversation gets a relay response (the session
    // waits for results), the second a final answer (the session idles).
    let script = stub_script_for(
        &init_line(),
        &final_answer_events("msg_default", "flow-health-answer"),
        &[(
            "flow-health-first",
            relay_answer_events("msg_1", "toolu_1", "read"),
        )],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-health-first" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let health = get(&base, "/health", None).await;
    assert_eq!(health.status, 200);
    let body = health.json();
    assert_eq!(body["live_sessions"], 1, "body: {}", health.body);
    assert_eq!(body["awaiting_results"], 1, "body: {}", health.body);

    // The second conversation: its session idles after the final answer.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-health-second" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    let health = get(&base, "/health", None).await;
    let body = health.json();
    assert_eq!(body["live_sessions"], 2, "body: {}", health.body);
    assert_eq!(body["awaiting_results"], 1, "body: {}", health.body);
}

#[tokio::test]
async fn shutdown_closes_the_sessions() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script_for(
        &init_line(),
        "",
        &[(
            "flow-shutdown-first",
            relay_answer_events("msg_1", "toolu_1", "read"),
        )],
    );
    let bin = write_stub(dir.path(), &script);
    // A port for the child; the listener is dropped before the child binds.
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a free port");
    let port = probe.local_addr().expect("an address").port();
    drop(probe);
    let mut child = tokio::process::Command::new(proxy_bin())
        .env("PROXY_HOST", "127.0.0.1")
        .env("PROXY_PORT", port.to_string())
        .env("PROXY_STATE_DIR", dir.path())
        .env("CLAUDE_BIN", &bin)
        .env("PROXY_RELAY_BIN", proxy_bin())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        // A test that fails before the SIGTERM must not leave a server.
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the real binary");
    // The log lines of the child ride on its stdout; a task collects them
    // until the pipe ends (the process exited).
    let log = Arc::new(Mutex::new(String::new()));
    let reader_log = Arc::clone(&log);
    let stdout = child.stdout.take().expect("the stdout is piped");
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stdout = stdout;
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer).await;
        *reader_log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            String::from_utf8_lossy(&buffer).into_owned();
    });

    let base = format!("http://127.0.0.1:{port}");
    wait_until_healthy(&base).await;
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            json!([{ "role": "user", "content": "flow-shutdown-first" }]),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);

    // SIGTERM: the shutdown closes every live session (D18), the flat
    // requests keep their 60 seconds, and the process exits with 0.
    let pid = child.id().expect("the child has a pid");
    // SAFETY: `kill` with the pid of the live child process; the signal is
    // a constant.
    unsafe {
        assert_eq!(libc::kill(pid as libc::c_int, libc::SIGTERM), 0);
    }
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("the shutdown must end the process")
        .expect("wait for the exit");
    assert_eq!(status.code(), Some(0), "the exit code of SIGTERM is 0");

    // The session loop of the closed session wrote its line.
    for _ in 0..40 {
        if log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains("reason=shutdown")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let text = log
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert!(
        text.contains("session lost sess=") && text.contains("reason=shutdown"),
        "the shutdown closes the session: {text}"
    );
}

#[tokio::test]
async fn cleanup_stale_sockets_runs_at_boot() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    // A socket file a previous run left behind (the watchdog exit of the
    // proxy can do this): the boot removes it before the first bind.
    let run_dir = dir
        .path()
        .join("creds")
        .join(credential_key_of(TOKEN))
        .join("run");
    std::fs::create_dir_all(&run_dir).expect("the run directory");
    let stale = run_dir.join("00010203-0405-0607-0809-0a0b0c0d0e0f.sock");
    std::fs::write(&stale, b"").expect("the stale socket file");

    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    wait_until_healthy(&base).await;
    assert!(
        !stale.exists(),
        "the stale socket file is removed at boot: {}",
        stale.display()
    );
}

// ---------- the fix round of the phase-2 review ----------

/// A conversation message list: one user text per entry.
///
/// * `texts` - the user texts, in conversation order.
fn user_messages(texts: &[&str]) -> Value {
    json!(
        texts
            .iter()
            .map(|text| json!({ "role": "user", "content": text }))
            .collect::<Vec<_>>()
    )
}

/// A conversation with the given user texts and assistant texts in between:
/// `["q1", "q2"]` and `["a1"]` is `[u q1, a a1, u q2]`.
///
/// * `questions` - the user texts.
/// * `answers` - the assistant texts between them (one fewer).
fn conversation(questions: &[&str], answers: &[Value]) -> Value {
    let mut messages = Vec::new();
    for (index, question) in questions.iter().enumerate() {
        if index > 0 {
            messages.push(json!({ "role": "assistant", "content": answers[index - 1].clone() }));
        }
        messages.push(json!({ "role": "user", "content": question }));
    }
    json!(messages)
}

/// The lines of the new logs that carry `needle`.
///
/// * `new` - the lines since the test started.
/// * `needle` - the text the line must contain.
fn lines_with(new: &[String], needle: &str) -> Vec<String> {
    new.iter()
        .filter(|line| line.contains(needle))
        .cloned()
        .collect()
}

/// The second stale row of the continuation table (the finding A, probe
/// `r3b`): a new user message while a turn runs does NOT fresh-start — it
/// runs in flat mode with the `session fall back` line, the running turn
/// continues, and a later continuation still reaches the same session.
#[tokio::test]
async fn a_new_user_message_during_a_turn_runs_flat_and_the_session_stays() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The live session's first turn sleeps (the turn is in flight when the
    // second request arrives); the flat run of the staying request reads a
    // line that carries BOTH user texts, so the `second` rule catches it
    // first; the third continuation carries only its own text.
    let script = stub_script_raw_for(
        &init_line(),
        &final_answer_events("msg_default", "stays-default"),
        &[
            (
                "stays-q2",
                format!(
                    "printf '%s\\n' {}",
                    sh_quote(&final_answer_events("msg_flat", "stays-flat-answer"))
                ),
            ),
            (
                "stays-q3",
                format!(
                    "printf '%s\\n' {}",
                    sh_quote(&final_answer_events("msg_3", "stays-third-answer"))
                ),
            ),
            (
                "stays-q1",
                slow_answer("2", &final_answer_events("msg_1", "stays-first-answer")),
            ),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    // Request 1 starts the session; its turn sleeps.
    let first_task = tokio::spawn({
        let base = base.clone();
        async move {
            post_json(
                &base,
                "/v1/messages",
                TOKEN,
                request_with_tools(user_messages(&["stays-q1"]), "sonnet"),
            )
            .await
        }
    });
    wait_for_line(before, "session open sess=", 5).await;

    // Request 2 is a NEW user message while the turn runs: two consecutive
    // user messages of one conversation, as the API accepts them. The tail
    // is the new message; the running turn refuses it (rule 3), and the
    // request runs flat.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(user_messages(&["stays-q1", "stays-q2"]), "sonnet"),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "stays-flat-answer");

    // The first turn finishes, and a third request continues the session.
    let first = tokio::time::timeout(Duration::from_secs(10), first_task)
        .await
        .expect("in time")
        .expect("joined");
    assert_eq!(first.status, 200, "body: {}", first.body);
    // The caller echoes what it received in the history.
    let answer = first.json()["content"].clone();
    assert_eq!(answer[0]["text"], "stays-first-answer");
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(conversation(&["stays-q1", "stays-q3"], &[answer]), "sonnet"),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    assert_eq!(third.json()["content"][0]["text"], "stays-third-answer");

    let new = new_lines(before);
    // The `session fall back` line belongs to the staying request and
    // carries the id of the session that stayed.
    let fallbacks = lines_with(&new, "session fall back sess=");
    assert_eq!(fallbacks.len(), 1, "one staying request: {new:?}");
    assert!(
        fallbacks[0].contains("reason=mismatch"),
        "the reason of the rule-3 row: {}",
        fallbacks[0]
    );
    let id8 = field(&fallbacks[0], "sess").expect("the sess field");
    assert_eq!(id8.len(), 8, "the id8 of the session: {}", fallbacks[0]);
    // The request ran in flat mode, WITH the session line of the flat run.
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the staying request: {new:?}"
    );
    // Exactly one session: no fresh start opened a second one.
    let opens = lines_with(&new, "session open sess=");
    assert_eq!(opens.len(), 1, "no second session: {new:?}");
    assert_eq!(field(&opens[0], "sess").as_deref(), Some(id8.as_str()));
    // The running turn and the later continuation are the session's.
    let turn1 = turn_line_of(&new, "1");
    assert_eq!(field(&turn1, "sess").as_deref(), Some(id8.as_str()));
    let turn2 = turn_line_of(&new, "2");
    assert_eq!(field(&turn2, "sess").as_deref(), Some(id8.as_str()));
    assert!(
        new.iter()
            .any(|line| line.contains("session continue sess=") && line.contains("kind=user")),
        "the third request continued the session: {new:?}"
    );
    // The session is still in the registry.
    let health = get(&base, "/health", None).await;
    assert_eq!(health.json()["live_sessions"], 1, "body: {}", health.body);
}

/// The replay row of "Repeated request" (the finding A): a request whose
/// tail is an OLDER accepted continuation runs in flat mode with the
/// `session fall back` line, and the session stays.
#[tokio::test]
async fn a_replay_of_an_older_request_runs_flat_and_the_session_stays() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The flat run of the replay renders the whole history into one line,
    // so it carries the assistant answer `replay-a1`; no live stdin line
    // ever does. That needle serves the flat run; the continuations serve
    // their own turns.
    let script = stub_script_for(
        &init_line(),
        &final_answer_events("msg_default", "replay-default"),
        &[
            (
                "replay-a1",
                final_answer_events("msg_flat", "replay-flat-answer"),
            ),
            (
                "replay-q2",
                final_answer_events("msg_2", "replay-second-answer"),
            ),
            (
                "replay-q3",
                final_answer_events("msg_3", "replay-third-answer"),
            ),
            (
                "replay-q4",
                final_answer_events("msg_4", "replay-fourth-answer"),
            ),
            ("replay-q1", final_answer_events("msg_1", "replay-a1")),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    // Three accepted turns.
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(user_messages(&["replay-q1"]), "sonnet"),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let answer_one = first.json()["content"].clone();
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            conversation(
                &["replay-q1", "replay-q2"],
                std::slice::from_ref(&answer_one),
            ),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    let answer_two = second.json()["content"].clone();
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            conversation(
                &["replay-q1", "replay-q2", "replay-q3"],
                &[answer_one.clone(), answer_two.clone()],
            ),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    let answer_three = third.json()["content"].clone();

    // The replay: the conversation up to turn 2's continuation, with q2
    // appended AGAIN after turn 3 — the tail is an older accepted
    // continuation, a replay.
    let replay = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            conversation(
                &["replay-q1", "replay-q2", "replay-q3", "replay-q2"],
                &[answer_one.clone(), answer_two.clone(), answer_three.clone()],
            ),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(replay.status, 200, "body: {}", replay.body);
    assert_eq!(replay.json()["content"][0]["text"], "replay-flat-answer");

    // A later request still continues the session.
    let fourth = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            conversation(
                &["replay-q1", "replay-q2", "replay-q3", "replay-q4"],
                &[answer_one.clone(), answer_two.clone(), answer_three.clone()],
            ),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(fourth.status, 200, "body: {}", fourth.body);
    assert_eq!(fourth.json()["content"][0]["text"], "replay-fourth-answer");

    let new = new_lines(before);
    let fallbacks = lines_with(&new, "session fall back sess=");
    assert_eq!(
        fallbacks.len(),
        1,
        "the replay is the only fallback: {new:?}"
    );
    assert!(
        fallbacks[0].contains("reason=shape"),
        "the replay row's reason: {}",
        fallbacks[0]
    );
    let id8 = field(&fallbacks[0], "sess").expect("the sess field");
    // The replay ran flat; the session stayed and serves turn 4.
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the replay: {new:?}"
    );
    assert_eq!(lines_with(&new, "session open sess=").len(), 1);
    let turn4 = turn_line_of(&new, "4");
    assert_eq!(
        field(&turn4, "sess").as_deref(),
        Some(id8.as_str()),
        "the session served the fourth turn: {turn4}"
    );
    let health = get(&base, "/health", None).await;
    assert_eq!(health.json()["live_sessions"], 1, "body: {}", health.body);
}

/// The security rule of 04-06 (the finding A/B of the probe `r5`): a
/// request with a session header whose session does not hold that value
/// any more still continues the session by the content match — the header
/// narrows, it never widens the checks.
#[tokio::test]
async fn a_flapping_header_still_continues_the_session_by_content() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[
            final_answer_events("msg_1", "flap-answer-one"),
            final_answer_events("msg_2", "flap-answer-two"),
            final_answer_events("msg_3", "flap-answer-three"),
            final_answer_events("msg_4", "flap-answer-four"),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();
    let header = ("x-session-id".to_string(), "conv-flap-0001".to_string());

    // Turn 1 with the header.
    let first = request(
        &base,
        "POST",
        "/v1/messages",
        vec![bearer_header(TOKEN), header.clone()],
        request_with_tools(user_messages(&["flap-q1"]), "sonnet").into_bytes(),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let answer_one = first.json()["content"].clone();
    // Turn 2 with the header again.
    let second = request(
        &base,
        "POST",
        "/v1/messages",
        vec![bearer_header(TOKEN), header.clone()],
        request_with_tools(
            conversation(&["flap-q1", "flap-q2"], std::slice::from_ref(&answer_one)),
            "sonnet",
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    let answer_two = second.json()["content"].clone();
    // Turn 3 WITHOUT the header: the content match continues the session,
    // and the accepted request clears the stored hint.
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            conversation(
                &["flap-q1", "flap-q2", "flap-q3"],
                &[answer_one.clone(), answer_two.clone()],
            ),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    let answer_three = third.json()["content"].clone();
    // Turn 4 with the header AGAIN: no session holds that value any more —
    // the selection runs again without the header and the content match
    // continues the session.
    let fourth = request(
        &base,
        "POST",
        "/v1/messages",
        vec![bearer_header(TOKEN), header],
        request_with_tools(
            conversation(
                &["flap-q1", "flap-q2", "flap-q3", "flap-q4"],
                &[answer_one, answer_two, answer_three],
            ),
            "sonnet",
        )
        .into_bytes(),
    )
    .await;
    assert_eq!(fourth.status, 200, "body: {}", fourth.body);

    let new = new_lines(before);
    assert_eq!(
        lines_with(&new, "session open sess=").len(),
        1,
        "one session for the whole conversation: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("session fall back")),
        "no request fell back: {new:?}"
    );
    for turn in ["1", "2", "3", "4"] {
        let line = turn_line_of(&new, turn);
        assert!(
            line.contains("mode=live"),
            "the turn {turn} was live: {line}"
        );
    }
    assert_eq!(
        lines_with(&new, "session continue sess=").len(),
        3,
        "three continuations: {new:?}"
    );
}

/// The security rule of 04-06 (the finding B, probe `r7`): a repeat that
/// carries the session header joins the turn of the copy that had none —
/// one session, one CLI turn, and the `session repeat` line.
#[tokio::test]
async fn a_repeat_with_a_header_joins_the_turn_of_the_copy_without_one() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The first turn sleeps, so the repeat arrives while it runs.
    let script = stub_script_raw(
        &init_line(),
        &[slow_answer(
            "2",
            &final_answer_events("msg_1", "repeat-header-answer"),
        )],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();
    let header = ("x-session-id".to_string(), "conv-repeat-001".to_string());
    let body = request_with_tools(user_messages(&["repeat-q1"]), "sonnet");

    // The first copy: no header. The stored hint of the session stays
    // empty, so the repeat's header matches no session.
    let first_task = tokio::spawn({
        let base = base.clone();
        let body = body.clone();
        async move { post_json(&base, "/v1/messages", TOKEN, body).await }
    });
    wait_for_line(before, "session open sess=", 5).await;

    // The repeat, with the header: the selection without the header finds
    // the running request, and the repeat joins the turn.
    let repeated = request(
        &base,
        "POST",
        "/v1/messages",
        vec![bearer_header(TOKEN), header],
        body.into_bytes(),
    )
    .await;
    assert_eq!(repeated.status, 200, "body: {}", repeated.body);
    let first = tokio::time::timeout(Duration::from_secs(10), first_task)
        .await
        .expect("in time")
        .expect("joined");
    assert_eq!(first.status, 200, "body: {}", first.body);

    let new = new_lines(before);
    assert_eq!(
        lines_with(&new, "session open sess=").len(),
        1,
        "one session: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("session repeat sess=") && line.contains("running=true")),
        "the repeat joined the running turn: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("session fall back")),
        "no fallback: {new:?}"
    );
    // One CLI turn, and both requests wrote their own `turn ok` line for
    // it.
    let turns: Vec<String> = new
        .iter()
        .filter(|line| line.contains("turn ok mode=live"))
        .cloned()
        .collect();
    assert_eq!(turns.len(), 2, "one turn line per request: {new:?}");
    let sess = field(&turns[0], "sess").expect("the sess field");
    for line in &turns {
        assert_eq!(field(line, "turn").as_deref(), Some("1"));
        assert_eq!(field(line, "sess").as_deref(), Some(sess.as_str()));
    }
    assert_eq!(
        first.json()["content"],
        repeated.json()["content"],
        "both requests receive the same response"
    );
}

/// Two identical first requests sent at the same instant (the finding E,
/// probe `race0`): the twin check inside the start lock gives ONE session
/// per pair, and both requests get the same response.
#[tokio::test]
async fn identical_first_requests_at_the_same_instant_open_one_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // Every pair is one session whose first turn sleeps a moment, so both
    // requests of the pair are in flight together; the answer is the same
    // for every round.
    let script = stub_script_raw(
        &init_line(),
        &[slow_answer(
            "0.5",
            &final_answer_events("msg_1", "race-answer"),
        )],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    for round in 0..20 {
        let body = request_with_tools(user_messages(&[&format!("race-q{round}")]), "sonnet");
        let one = tokio::spawn({
            let base = base.clone();
            let body = body.clone();
            async move { post_json(&base, "/v1/messages", TOKEN, body).await }
        });
        let two = tokio::spawn({
            let base = base.clone();
            async move { post_json(&base, "/v1/messages", TOKEN, body).await }
        });
        let (one, two) = (one.await.expect("joined"), two.await.expect("joined"));
        assert_eq!(one.status, 200, "round {round}: {}", one.body);
        assert_eq!(two.status, 200, "round {round}: {}", two.body);
        assert_eq!(
            one.json()["content"],
            two.json()["content"],
            "round {round}: equal responses"
        );
        // The count over the whole run grows by exactly one per pair: the
        // twin check of `start` gave the second request the first one's
        // session (or its stored response) instead of a second session.
        let opens_now = log_lines()
            .into_iter()
            .skip(before)
            .filter(|line| line.contains("session open sess="))
            .count();
        assert_eq!(
            opens_now,
            round + 1,
            "round {round}: one session per pair, total"
        );
    }

    let new = new_lines(before);
    assert_eq!(
        lines_with(&new, "session open sess=").len(),
        20,
        "one session per pair over twenty pairs: {new:?}"
    );
    assert_eq!(
        lines_with(&new, "session fall back").len(),
        0,
        "no request fell back: {new:?}"
    );
}

/// The repeat of the FIRST request while the first turn runs (the review
/// gap): the repeat joins the turn, each request writes its own `turn ok`
/// line for the same turn number, and no second CLI turn runs.
#[tokio::test]
async fn a_repeat_during_the_first_turn_joins_it() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script_raw(
        &init_line(),
        &[slow_answer(
            "2",
            &final_answer_events("msg_1", "first-turn-repeat-answer"),
        )],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();
    let body = request_with_tools(user_messages(&["repeat-first-q"]), "sonnet");

    let one = tokio::spawn({
        let base = base.clone();
        let body = body.clone();
        async move { post_json(&base, "/v1/messages", TOKEN, body).await }
    });
    wait_for_line(before, "session open sess=", 5).await;
    let two = post_json(&base, "/v1/messages", TOKEN, body).await;
    assert_eq!(two.status, 200, "body: {}", two.body);
    let one = tokio::time::timeout(Duration::from_secs(10), one)
        .await
        .expect("in time")
        .expect("joined");
    assert_eq!(one.status, 200, "body: {}", one.body);

    let new = new_lines(before);
    assert_eq!(lines_with(&new, "session open sess=").len(), 1);
    assert!(
        new.iter()
            .any(|line| line.contains("session repeat sess=") && line.contains("running=true")),
        "the repeat joined the running turn: {new:?}"
    );
    let turns: Vec<String> = new
        .iter()
        .filter(|line| line.contains("turn ok mode=live"))
        .cloned()
        .collect();
    assert_eq!(turns.len(), 2, "one `turn ok` line per request: {new:?}");
    for line in &turns {
        assert_eq!(field(line, "turn").as_deref(), Some("1"), "line: {line}");
    }
    assert_eq!(one.json()["content"], two.json()["content"]);
}

/// The corrective turn of an empty reply, and then a normal second turn
/// (the review gap): the corrective answer is the response of turn 1, and
/// the session continues with turn 2.
#[tokio::test]
async fn the_corrective_turn_is_followed_by_a_normal_second_turn() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = stub_script(
        &init_line(),
        &[
            // Turn 1: the empty reply that asks for the corrective turn.
            empty_reply_events("msg_1"),
            // The corrective turn's answer.
            final_answer_events("msg_2", "corrective-answer"),
            // Turn 2's answer.
            final_answer_events("msg_3", "second-turn-answer"),
        ],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(user_messages(&["corrective-q1"]), "sonnet"),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "corrective-answer");

    // The second request carries the corrective answer in the history:
    // the corrective exchange is not in the transcript, but the response
    // the caller received is.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(
            conversation(
                &["corrective-q1", "corrective-q2"],
                &[json!([{ "type": "text", "text": "corrective-answer" }])],
            ),
            "sonnet",
        ),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "second-turn-answer");

    let new = new_lines(before);
    assert!(
        log_contains("empty reply - corrective turn"),
        "the first empty reply sent the corrective turn: {new:?}"
    );
    assert!(
        !new.iter()
            .any(|line| line.contains("reply still empty - flat retry")),
        "the corrective answer was not empty: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("session lost")),
        "the session stayed: {new:?}"
    );
    assert_eq!(lines_with(&new, "session open sess=").len(), 1);
    let turn1 = turn_line_of(&new, "1");
    assert!(turn1.contains("mode=live"), "line: {turn1}");
    let turn2 = turn_line_of(&new, "2");
    assert!(
        turn2.contains("mode=live") && turn2.contains("sess=") && !turn2.contains("sess=-"),
        "the second turn was live on the session: {turn2}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("session continue sess=") && line.contains("kind=user")),
        "the second request continued the session: {new:?}"
    );
}

/// A 429 in a live turn (the review gap): the caller gets the 429 with
/// `retry-after`, the turn line is `turn fail ... status=429`, and the
/// session ends with the exit code of the CLI.
#[tokio::test]
async fn a_rate_limited_live_turn_gives_429_and_ends_the_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The stand-in writes the rejected `rate_limit_event`, then the
    // `result`, then exits 1. The raw arm: a print of the two lines, then
    // the exit.
    let script = stub_script_raw(
        &init_line(),
        &[format!(
            "printf '%s\\n' {}; exit 1",
            sh_quote(&[rejected_rate_limit_line(), result_line()].join("\n"))
        )],
    );
    let bin = write_stub(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_with_tools(user_messages(&["rate-limited-q"]), "sonnet"),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    let retry_after = response
        .header("retry-after")
        .and_then(|value| value.parse::<u64>().ok())
        .expect("the 429 carries retry-after");
    assert!(
        (3000..=3600).contains(&retry_after),
        "the retry-after comes from the resetsAt of the event: {retry_after}"
    );

    let new = new_lines(before);
    let failures = lines_with(&new, "turn fail mode=live");
    assert_eq!(failures.len(), 1, "one failed turn: {new:?}");
    assert!(
        failures[0].contains("status=429"),
        "the status of the failure: {}",
        failures[0]
    );
    let losts = lines_with(&new, "session lost sess=");
    assert!(
        losts.len() == 1 && losts[0].contains("reason=exit 1"),
        "the session ended with the exit code: {new:?}"
    );
    let health = get(&base, "/health", None).await;
    assert_eq!(
        health.json()["live_sessions"],
        0,
        "the session left the registry: {}",
        health.body
    );
}
