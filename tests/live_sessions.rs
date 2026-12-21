//! Integration tests of the live sessions: the scenarios 7 to 21 of
//! 04-07-rust-shape.md, through the real server with the stub CLI.
//!
//! Scenario 20 is the memory line with a false cgroup directory in a
//! temporary directory, and the `memory` row of the fallback reasons
//! (scenario 10) rides in it: the registry reads its counters from a
//! temporary directory (`SessionRegistry::with_cgroup_root`). The stub CLI
//! speaks the live protocol of 2.6.1: one process per
//! session, stdin line by line, the `tools/call`s over the shim pipes and
//! the answers awaited, a `result` event at the end of every CLI turn.
//!
//! The common lock is held across the awaits of a request on purpose: the
//! log buffer and `STUB_SCRIPT` are process-wide, so the tests of this
//! binary run one after the other, and every log assertion reads only its
//! own lines (the `new_lines` helper slices the buffer since the test
//! started).
#![allow(clippy::await_holding_lock)]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use claude_subscription_proxy::credentials::CredentialRegistry;
use claude_subscription_proxy::routes::AppState;
use claude_subscription_proxy::session::SessionRegistry;

use common::{
    TOKEN, allowed_rate_limit_line, assistant_line, content_block_delta, content_block_start,
    content_block_stop, get, init_line, install_log_capture, log_contains, log_lines,
    message_start, message_stop, past_reset_rate_limit_line, post_json, rejected_rate_limit_line,
    result_line, spawn_server, spawn_server_with, test_config, text_block, tool_use_block,
    write_script,
};

// ---------- the requests ----------

/// The tool definitions of the tests: one `read` tool and one `search`
/// tool. The steps of the scripts call one of the two.
fn tools() -> Value {
    json!([
        { "name": "read", "description": "Read a file",
          "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } },
        { "name": "search", "description": "Search the web",
          "input_schema": { "type": "object", "properties": { "q": { "type": "string" } } } },
    ])
}

/// A `/v1/messages` body with the tools of the tests.
///
/// * `messages` - the messages of the conversation.
fn request_body(messages: Value) -> String {
    json!({ "model": "sonnet", "messages": messages, "tools": tools() }).to_string()
}

/// One user message with plain text.
///
/// * `text` - the text of the message.
fn user_msg(text: &str) -> Value {
    json!({ "role": "user", "content": text })
}

/// One assistant message with the content the caller received.
///
/// * `content` - the content array of a response.
fn assistant_msg(content: Value) -> Value {
    json!({ "role": "assistant", "content": content })
}

/// One user message that answers relay calls.
///
/// * `results` - the `(tool_use_id, content)` pairs, in block order.
fn tool_results_msg(results: &[(&str, Value)]) -> Value {
    json!({
        "role": "user",
        "content": results
            .iter()
            .map(|(id, content)| {
                json!({ "type": "tool_result", "tool_use_id": id, "content": content })
            })
            .collect::<Vec<_>>(),
    })
}

// ---------- the scripts ----------

/// A live script without `runs`: the steps of the one process.
///
/// * `steps` - the steps of the session, in order.
fn live_steps(steps: Vec<Value>) -> Value {
    json!({ "live": true, "steps": steps })
}

/// A step that answers with one relay call and dispatches it.
///
/// * `name` - the sanitized tool name the step calls.
/// * `arguments` - the arguments of the call (the block input carries the
///   same value).
fn relay_step(name: &str, arguments: Value) -> Value {
    json!({
        "blocks": [ { "type": "tool_use", "name": format!("mcp__relay__{name}"), "input": arguments } ],
        "tools_calls": [ { "name": name, "arguments": arguments } ],
    })
}

/// A step that answers with one text block: a final answer.
///
/// * `text` - the text of the answer.
fn text_step(text: &str) -> Value {
    json!({ "blocks": [ { "type": "text", "text": text } ] })
}

// ---------- the log helpers ----------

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

/// Wait until the log holds a line with `needle`. A session ends on its
/// own loop task, so the line can arrive after the response returned.
///
/// * `needle` - the text to find.
/// * `secs` - the bound of the wait, in seconds.
async fn wait_for_log(needle: &str, secs: u64) -> bool {
    for _ in 0..(secs * 10) {
        if log_contains(needle) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    log_contains(needle)
}

// ---------- scenario 7 ----------

/// A session over three turns: tool results, a new user message, a final
/// answer. Three requests; the same `sess=<id8>` in the three `turn ok`
/// lines with `turn=1`, `turn=2`, `turn=3`; `mode=live`.
#[tokio::test]
async fn a_session_over_three_turns() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "three-turns.json",
        &live_steps(vec![
            relay_step("read", json!({ "path": "a.txt" })),
            text_step("answered with the result"),
            text_step("third turn answer"),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    // Turn 1: the relay call comes back to the caller.
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("three-turn-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["name"], "read");

    // Turn 2: the tool results continue the session. The stub answered
    // the call over the shim pipes; the results never ride over stdin.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("three-turn-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("42"))]),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "answered with the result",
        "body: {}",
        second.body
    );

    // Turn 3: a new user message continues the same session.
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("three-turn-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("42"))]),
            assistant_msg(second.json()["content"].clone()),
            user_msg("third question"),
        ])),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    assert_eq!(third.json()["content"][0]["text"], "third turn answer");

    // The three turn lines carry the same session and the turn numbers.
    let new = new_lines(before);
    let turn1 = turn_line_of(&new, "1");
    let turn2 = turn_line_of(&new, "2");
    let turn3 = turn_line_of(&new, "3");
    assert_eq!(
        field(&turn1, "sess"),
        field(&turn2, "sess"),
        "{turn1} | {turn2}"
    );
    assert_eq!(
        field(&turn2, "sess"),
        field(&turn3, "sess"),
        "{turn2} | {turn3}"
    );
    assert_eq!(field(&turn1, "mode"), Some("live".to_string()));
    assert_eq!(field(&turn3, "mode"), Some("live".to_string()));
}

// ---------- scenario 8 ----------

/// A response with two relay calls, dispatched in parallel: both calls go
/// out before the first answer is read; the caller sends both results and
/// the second response is the final answer.
#[tokio::test]
async fn parallel_dispatch_of_two_calls() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let step = json!({
        "blocks": [
            { "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "a.txt" } },
            { "type": "tool_use", "name": "mcp__relay__search", "input": { "q": "rust" } },
        ],
        "tools_calls": [
            { "name": "read", "arguments": { "path": "a.txt" } },
            { "name": "search", "arguments": { "q": "rust" } },
        ],
        "parallel": true,
    });
    let script = write_script(
        dir.path(),
        "parallel.json",
        &live_steps(vec![step, text_step("both results in")]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("parallel-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let body = first.json();
    let content = body["content"].as_array().expect("a content array");
    assert_eq!(content.len(), 2, "two calls: {}", first.body);
    assert_eq!(content[0]["name"], "read");
    assert_eq!(content[1]["name"], "search");
    assert_eq!(body["stop_reason"], "tool_use");

    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("parallel-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("file body")), ("toolu_1", json!("hits"))]),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "both results in");

    let new = new_lines(before);
    let turn2 = turn_line_of(&new, "2");
    assert_eq!(
        field(&turn2, "sess"),
        field(&turn_line_of(&new, "1"), "sess")
    );
    assert!(
        new.iter()
            .any(|line| line.contains("relay sess=") && line.contains("calls=2")),
        "the relay line counts the two calls: {new:?}"
    );
}

/// The same two calls, dispatched one at a time: send, read the answer,
/// send the next.
#[tokio::test]
async fn sequential_dispatch_of_two_calls() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let step = json!({
        "blocks": [
            { "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "b.txt" } },
            { "type": "tool_use", "name": "mcp__relay__search", "input": { "q": "proxy" } },
        ],
        "tools_calls": [
            { "name": "read", "arguments": { "path": "b.txt" } },
            { "name": "search", "arguments": { "q": "proxy" } },
        ],
    });
    let script = write_script(
        dir.path(),
        "sequential.json",
        &live_steps(vec![step, text_step("sequential done")]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("sequential-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"].as_array().map(Vec::len), Some(2));

    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("sequential-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("text")), ("toolu_1", json!("found"))]),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "sequential done");
    let new = new_lines(before);
    turn_line_of(&new, "2");
}

// ---------- scenario 9 ----------

/// Two identical calls: the same name and the same arguments, dispatched
/// twice. Both results reach the model — the stub echoes two answers and
/// the step ends — whatever the known limit of the plan says about the
/// order of the results.
#[tokio::test]
async fn two_identical_calls() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let step = json!({
        "blocks": [
            { "type": "tool_use", "name": "mcp__relay__read", "input": {} },
            { "type": "tool_use", "name": "mcp__relay__read", "input": {} },
        ],
        "tools_calls": [ { "name": "read", "arguments": {} } ],
        "identical": true,
    });
    let script = write_script(
        dir.path(),
        "identical.json",
        &json!({
            "live": true,
            "record_answers": dir.path().join("answers.log").display().to_string(),
            "steps": [step, text_step("identical done")],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("identical-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"].as_array().map(Vec::len), Some(2));

    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("identical-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("first")), ("toolu_1", json!("second"))]),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "identical done");

    // Both answers reached the stub: two recorded JSON-RPC results, each
    // with one text content.
    let answers = std::fs::read_to_string(dir.path().join("answers.log"))
        .expect("the stub recorded the answers");
    let recorded: Vec<Value> = answers
        .lines()
        .map(|line| serde_json::from_str(line).expect("a recorded answer"))
        .collect();
    assert_eq!(recorded.len(), 2, "two answers: {answers}");
    for answer in &recorded {
        assert_eq!(
            answer["result"]["content"][0]["type"], "text",
            "a text result: {answer}"
        );
    }
    let new = new_lines(before);
    turn_line_of(&new, "2");
}

/// The chained tool task of the acceptance run: three steps, each a relay
/// call with OTHER arguments than the step before, each followed by the
/// tool results of the caller, then a final answer — and two follow-up
/// turns. One `session open`; the `turn ok mode=live` lines `turn=1` to
/// `turn=6` on the same `sess=`; no `unrelayed`; every recorded answer
/// holds the text of its step. This is the pattern of the acceptance task
/// of 01-goal.md; the round-2 local check lost the session at every step
/// with `unrelayed detail=late_call` (rule 7 of the result buffer). The
/// steps write the real order of CLI 2.1.345: the call goes out between
/// the stream events and the echoes, and a pause of 300 ms sits between
/// the two echoes — long enough that the call reaches the proxy while the
/// response of the step is not complete yet, whatever the load.
#[tokio::test]
async fn a_chained_tool_task_stays_in_one_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // One relay step of the chain: a text block and the relay call, the
    // call dispatched before the echoes, a pause between them. The
    // `tool_use` block sits at index 1, so its id is `toolu_1`.
    let chained_step = |path: &str| {
        json!({
            "blocks": [
                { "type": "text", "text": "Reading the file." },
                { "type": "tool_use", "name": "mcp__relay__read", "input": { "path": path } },
            ],
            "assistant_events": "per_block",
            "stream_order": "before",
            "tools_calls": [ { "name": "read", "arguments": { "path": path } } ],
            "calls_before_assistant_events": true,
            "pause_after_line_ms": { "index": 8, "ms": 300 },
        })
    };
    let script = write_script(
        dir.path(),
        "chained.json",
        &json!({
            "live": true,
            "record_answers": dir.path().join("answers.log").display().to_string(),
            "steps": [
                chained_step("step-1.txt"),
                chained_step("step-2.txt"),
                chained_step("step-3.txt"),
                text_step("chained done"),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    // Turn 1: the user message; the stub answers with the call of step 1.
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("chained-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let first_content = first.json()["content"].clone();
    assert_eq!(
        first_content.as_array().map(Vec::len),
        Some(2),
        "both blocks come back: {}",
        first.body
    );
    assert_eq!(first_content[0]["text"], "Reading the file.");
    assert_eq!(first_content[1]["name"], "read");
    assert_eq!(first_content[1]["input"]["path"], "step-1.txt");

    // Turns 2 to 4: the tool results of one step continue the session,
    // and the response is the call of the next step — until the results
    // of step 3 bring the final answer.
    let mut history = vec![user_msg("chained-first")];
    history.push(assistant_msg(first_content));
    for step in 1..=3 {
        history.push(tool_results_msg(&[(
            "toolu_1",
            json!(format!("the content of step {step}")),
        )]));
        let response = post_json(
            &base,
            "/v1/messages",
            TOKEN,
            request_body(json!(history.clone())),
        )
        .await;
        assert_eq!(response.status, 200, "body: {}", response.body);
        let body = response.json();
        if step < 3 {
            assert_eq!(body["content"][0]["text"], "Reading the file.");
            assert_eq!(
                body["content"][1]["name"], "read",
                "the call of the next step: {}",
                response.body
            );
            assert_eq!(
                body["content"][1]["input"]["path"],
                format!("step-{}.txt", step + 1),
                "the call of the next step: {}",
                response.body
            );
        } else {
            assert_eq!(
                body["content"][0]["text"], "chained done",
                "the final answer: {}",
                response.body
            );
        }
        history.push(assistant_msg(body["content"].clone()));
    }

    // Turns 5 and 6: two follow-up user turns in the same session.
    for follow_up in 1..=2 {
        let question = format!("follow-up {follow_up}");
        history.push(user_msg(&question));
        let response = post_json(
            &base,
            "/v1/messages",
            TOKEN,
            request_body(json!(history.clone())),
        )
        .await;
        assert_eq!(response.status, 200, "body: {}", response.body);
        assert_eq!(
            response.json()["content"][0]["text"],
            "chained done",
            "the repeated last step answers: {}",
            response.body
        );
        history.push(assistant_msg(response.json()["content"].clone()));
    }

    // One session carried all six turns.
    let new = new_lines(before);
    let opened = opened_sessions(&new);
    assert_eq!(opened.len(), 1, "one session: {opened:?}");
    let sess = opened[0].clone();
    for turn in 1..=6 {
        let line = turn_line_for(&new, &sess, &turn.to_string());
        assert_eq!(field(&line, "mode"), Some("live".to_string()));
    }
    assert!(
        !new.iter().any(|line| line.contains("unrelayed")),
        "nothing unrelayed: {new:?}"
    );

    // Every recorded answer holds the text of its step, in order.
    let answers = std::fs::read_to_string(dir.path().join("answers.log"))
        .expect("the stub recorded the answers");
    let recorded: Vec<Value> = answers
        .lines()
        .map(|line| serde_json::from_str(line).expect("a recorded answer"))
        .collect();
    assert_eq!(recorded.len(), 3, "one answer per step: {answers}");
    for (index, answer) in recorded.iter().enumerate() {
        assert_eq!(
            answer["result"]["content"][0]["text"],
            format!("the content of step {}", index + 1),
            "the answer of step {}: {answer}",
            index + 1
        );
    }
}

/// The order the real CLI 2.1.345 writes (the local check of 2026-12-17):
/// the call of a step goes out after the last `stream_event` line and
/// before the first `assistant` event, and a slow echo follows the
/// `message_stop`. The quiet period of D32 must not truncate the window
/// to the first block: the response holds both blocks, the end signal is
/// the `message_stop`, and nothing is `unrelayed`.
#[tokio::test]
async fn the_real_cli_order_with_a_slow_last_block_comes_back_whole() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The stream lines of the step: `message_start`, the three events of
    // each of the two blocks, `message_stop` — indices 0 to 7 — and the
    // assistant echoes at 8 and 9. The call goes out between the stream
    // events and the echoes; the pause sits between the two echoes.
    let step = json!({
        "blocks": [
            { "type": "text", "text": "Working on it." },
            { "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "slow.txt" } },
        ],
        "stream_order": "before",
        "assistant_events": "per_block",
        "tools_calls": [ { "name": "read", "arguments": { "path": "slow.txt" } } ],
        "calls_before_assistant_events": true,
        "pause_after_line_ms": { "index": 8, "ms": 300 },
    });
    let script = write_script(
        dir.path(),
        "real-order.json",
        &live_steps(vec![step, text_step("slow done")]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SUBPROCESS_TIMEOUT", "10"),
        ],
    ))
    .await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("real-order-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let body = first.json();
    let content = body["content"].as_array().expect("a content array");
    assert_eq!(content.len(), 2, "both blocks come back: {}", first.body);
    assert_eq!(content[0]["text"], "Working on it.");
    assert_eq!(content[1]["name"], "read");

    // The second turn: the results continue the session, and the final
    // answer comes back in the same one.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("real-order-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_1", json!("42"))]),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "slow done");

    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("response end") && line.contains("signal=message_stop")),
        "the response ended at its message_stop: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("unrelayed")),
        "nothing unrelayed: {new:?}"
    );
}

// ---------- the fallback reasons (scenario 10) ----------

/// The `sess` values of the `session open` lines among the new lines.
///
/// * `new` - the lines since the test started.
fn opened_sessions(new: &[String]) -> Vec<String> {
    new.iter()
        .filter(|line| line.contains("session open sess="))
        .filter_map(|line| field(line, "sess"))
        .collect()
}

/// The `turn ok mode=live` line of one turn of one session among the new
/// lines.
///
/// * `new` - the lines since the test started.
/// * `sess` - the first 8 characters of the session id.
/// * `turn` - the turn number as its text form.
fn turn_line_for(new: &[String], sess: &str, turn: &str) -> String {
    new.iter()
        .find(|line| {
            line.contains("turn ok mode=live")
                && field(line, "sess").as_deref() == Some(sess)
                && field(line, "turn").as_deref() == Some(turn)
        })
        .cloned()
        .unwrap_or_else(|| {
            panic!("the turn {turn} line of session {sess} must be in the log: {new:?}")
        })
}

/// The first request of every fallback scenario: it opens a session whose
/// stub answers with one relay call for `read`.
///
/// * `dir` - the temporary directory of the test.
/// * `first_run` - the script of the first session's stub.
///
/// Returns the base URL, the log length at the start, and the content of
/// the response the caller received.
async fn start_fallback_session(dir: &Path, first_run: Value) -> (String, usize, Value) {
    let script = write_script(
        dir,
        "fallback.json",
        &json!({
            "state_file": dir.join("stub-state").display().to_string(),
            "runs": [first_run],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir, &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("fallback-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["name"], "read");
    (base, before, first.json()["content"].clone())
}

/// The fresh start of a fallback scenario: a fresh session serves the
/// request that could not continue its session. The script gains the run
/// of the fresh session's stub; the assertions are the ones of D1 — the
/// `session fall back` line of the request, two sessions opened, and the
/// turn line of the new session.
///
/// * `base` - the base URL of the test server.
/// * `dir` - the temporary directory of the test.
/// * `before` - the log length at the start of the test.
/// * `fresh_text` - the final answer of the fresh session's stub.
/// * `second_body` - the body of the second request.
/// * `reason` - the reason text of the `session fall back` line.
async fn the_fresh_start_serves(
    base: &str,
    dir: &Path,
    before: usize,
    fresh_text: &str,
    second_body: String,
    reason: &str,
) {
    // The fresh session's stub: the script of the test gains its run. The
    // stub reads the file at start, so the rewrite reaches the processes
    // that start from here on.
    let script = write_script(
        dir,
        "fallback.json",
        &json!({
            "state_file": dir.join("stub-state").display().to_string(),
            "runs": [
                { "live": true, "steps": [ { "hang": true } ] },
                live_steps(vec![text_step(fresh_text)]),
            ],
        }),
    );
    common::set_stub_script(&script);
    let second = post_json(base, "/v1/messages", TOKEN, second_body).await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        fresh_text,
        "the fresh session served the request: {}",
        second.body
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 2, "two sessions opened: {new:?}");
    assert_ne!(opens[0], opens[1], "the fresh start is a new session");
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "session fall back sess={} reason={reason}",
                opens[0]
            ))
        }),
        "the fall back line names the stale session: {new:?}"
    );
    turn_line_for(&new, &opens[1], "1");
}

/// A new user message while results are expected: the right kind for the
/// wrong state. The session falls back with `mismatch` and a fresh session
/// serves the request.
#[tokio::test]
async fn a_new_user_message_while_results_are_expected_is_a_mismatch() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let (base, before, content) = start_fallback_session(
        dir.path(),
        live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
    )
    .await;
    let second_body = request_body(json!([
        user_msg("fallback-first"),
        assistant_msg(content),
        user_msg("just a question"),
    ]));
    the_fresh_start_serves(
        &base,
        dir.path(),
        before,
        "fresh after mismatch",
        second_body,
        "mismatch",
    )
    .await;
}

/// Text next to the tool results in the same user message: not a
/// continuation (04-03-live-sessions.md, "Conversion of a tool result").
/// The session falls back with `shape` and a fresh session serves the
/// request.
#[tokio::test]
async fn text_next_to_the_tool_results_is_a_shape() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let (base, before, content) = start_fallback_session(
        dir.path(),
        live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
    )
    .await;
    let second_body = request_body(json!([
        user_msg("fallback-first"),
        assistant_msg(content),
        json!({ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "toolu_0", "content": "42" },
            { "type": "text", "text": "and a note" },
        ]}),
    ]));
    the_fresh_start_serves(
        &base,
        dir.path(),
        before,
        "fresh after shape",
        second_body,
        "shape",
    )
    .await;
}

/// The stub dies during the turn of the tool results (the step after the
/// answers carries `exit_code: 1`): the request falls back with `dead`
/// and a fresh session serves it.
#[tokio::test]
async fn a_dead_cli_falls_back_and_a_fresh_session_serves() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let (base, before, content) = start_fallback_session(
        dir.path(),
        live_steps(vec![
            relay_step("read", json!({ "path": "a.txt" })),
            json!({ "exit_code": 1 }),
        ]),
    )
    .await;
    let second_body = request_body(json!([
        user_msg("fallback-first"),
        assistant_msg(content),
        tool_results_msg(&[("toolu_0", json!("42"))]),
    ]));
    the_fresh_start_serves(
        &base,
        dir.path(),
        before,
        "fresh after dead",
        second_body,
        "dead",
    )
    .await;
}

/// The stub hangs on a continuation turn and the turn limit (1 s) ends it:
/// the request falls back with `timeout` and a fresh session serves it.
/// (A timeout on the first request runs flat — a fresh start runs once,
/// D1 — so the hang sits on the second turn.)
#[tokio::test]
async fn a_hanging_cli_hits_the_turn_limit() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "hang.json",
        &json!({
            "state_file": dir.path().join("stub-state").display().to_string(),
            "runs": [
                live_steps(vec![text_step("first answer"), json!({ "hang": true })]),
                live_steps(vec![text_step("fresh after timeout")]),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SUBPROCESS_TIMEOUT", "1"),
        ],
    ))
    .await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("hang-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "first answer");

    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("hang-first"),
            assistant_msg(first.json()["content"].clone()),
            user_msg("hang-second"),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "fresh after timeout",
        "the fresh session served the request: {}",
        second.body
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 2, "two sessions opened: {new:?}");
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "session fall back sess={} reason=timeout",
                opens[0]
            ))
        }),
        "the turn limit is the fallback reason: {new:?}"
    );
    turn_line_for(&new, &opens[1], "1");
}

// ---------- the exhausted subscription (04-04, "Fallback reasons") ----------

/// The text of the synthetic notice of the capture of 2026-12-17 (CLI
/// 2.1.345): the monthly spend limit of the org.
fn limit_notice_text() -> String {
    "You've hit your org's monthly spend limit · ask your admin to raise it at \
     https://claude.ai/admin-settings/usage · your 5-hour limit resets 5:50pm (UTC)"
        .to_string()
}

/// The first turn of a session whose stub answers with the synthetic limit
/// notice of an exhausted subscription: the request is a hard
/// 429 — the official `rate_limit_error` body, `x-should-retry: true`, a
/// `retry-after` — so the gateway's fallback chain serves another
/// provider. The notice never rides to the caller as the answer: no
/// `turn ok` line, the log holds `turn fail mode=live ... status=429` and
/// `session lost ... reason=signal` — the proxy ends the CLI process of
/// the session at the `result` event of the failed turn, because in live
/// mode no exit would ever come on its own (04-04, "Fallback reasons") —
/// and the session is gone afterwards.
#[tokio::test]
async fn an_exhausted_subscription_is_a_hard_429_in_live_mode() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "limit-notice.json",
        &live_steps(vec![json!({ "limit_notice": limit_notice_text() })]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("limit-first")])),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(
        response.json()["error"]["type"],
        "rate_limit_error",
        "body: {}",
        response.body
    );
    assert_eq!(response.header("x-should-retry"), Some("true"));
    assert!(
        response.header("retry-after").is_some(),
        "the reset of the rejected window is in the future: {}",
        response.body
    );

    // The session closes with the 429 (not a fallback), and the notice
    // turn has no `turn ok` line.
    assert!(
        wait_for_log("session lost sess=", 5).await,
        "the proxy ends the process of the failed turn"
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let sess = &opens[0];
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "turn fail mode=live sess={sess} turn=1 status=429"
            ))
        }),
        "the turn fail line names the 429: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("session lost sess={sess} reason=signal"))),
        "the proxy ended the process of the failed turn: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("turn ok mode=live")),
        "the notice turn has no turn ok line: {new:?}"
    );

    // The registry holds no live session anymore.
    let mut health_sessions = 1;
    for _ in 0..50 {
        let health = get(&base, "/health", None).await;
        health_sessions = health.json()["live_sessions"].as_u64().unwrap_or(1);
        if health_sessions == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(health_sessions, 0, "the session left the registry");
}

/// The notice on a later turn: the first turn answers with one relay call,
/// and the step the tool results continue with carries `limit_notice`.
/// That request is the same hard 429 (`turn=2`), the session is gone — the
/// `turn ok` of the first turn stays untouched.
#[tokio::test]
async fn an_exhausted_subscription_on_a_later_turn_is_a_hard_429() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "limit-notice-later.json",
        &live_steps(vec![
            relay_step("read", json!({ "path": "a.txt" })),
            json!({ "limit_notice": limit_notice_text() }),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("limit-later-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["name"], "read");

    // The tool results continue the session; the stub chains into the
    // notice step the moment the results are delivered and writes the
    // three lines of the capture, staying alive on its open stdin as the
    // real CLI does after a failed turn.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("limit-later-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("42"))]),
        ])),
    )
    .await;
    assert_eq!(second.status, 429, "body: {}", second.body);
    assert_eq!(
        second.json()["error"]["type"],
        "rate_limit_error",
        "body: {}",
        second.body
    );
    assert_eq!(second.header("x-should-retry"), Some("true"));
    assert!(
        second.header("retry-after").is_some(),
        "the reset of the rejected window is in the future: {}",
        second.body
    );

    assert!(
        wait_for_log("session lost sess=", 5).await,
        "the proxy ends the process of the failed turn"
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let sess = &opens[0];
    turn_line_for(&new, sess, "1");
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "turn fail mode=live sess={sess} turn=2 status=429"
            ))
        }),
        "the second turn fails with the 429: {new:?}"
    );
    assert!(
        !new.iter().any(|line| {
            line.contains("turn ok mode=live") && field(line, "turn").as_deref() == Some("2")
        }),
        "the notice turn has no turn ok line: {new:?}"
    );

    let mut health_sessions = 1;
    for _ in 0..50 {
        let health = get(&base, "/health", None).await;
        health_sessions = health.json()["live_sessions"].as_u64().unwrap_or(1);
        if health_sessions == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(health_sessions, 0, "the session left the registry");
}

// ---------- the finding of the review: the hard 429 of a live turn ----------

/// The three captured lines with a CLI that STAYS ALIVE (stdin open, as
/// the real CLI of a live session does after a failed turn): the 429
/// arrives at once — within the two-second bound — because the proxy ends
/// the CLI process at the `result` event of the flagged error turn and
/// the exit classifies the turn with the buffers. The session closes with
/// `session lost ... reason=signal`, and the registry holds no session.
#[tokio::test]
async fn a_hard_429_arrives_while_the_cli_stays_alive() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "limit-notice-alive.json",
        &live_steps(vec![json!({ "limit_notice": limit_notice_text() })]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let started = std::time::Instant::now();
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("limit-alive")])),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
    assert!(
        response.header("retry-after").is_some(),
        "the reset of the rejected window is in the future: {}",
        response.body
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "the 429 waits for no exit the CLI does not make: {elapsed:?}"
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let sess = &opens[0];
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "turn fail mode=live sess={sess} turn=1 status=429"
            ))
        }),
        "the turn fail line names the 429: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("session lost sess={sess} reason=signal"))),
        "the proxy ended the process of the failed turn: {new:?}"
    );
    let health = get(&base, "/health", None).await;
    assert_eq!(
        health.json()["live_sessions"],
        0,
        "the session left the registry: {}",
        health.body
    );
}

/// A rejected `rate_limit_event` early in the turn, then a normal answer
/// and a `result` event that is NOT an error: the CLI recovered inside
/// the turn, and the held answer goes out as a normal turn — 200, one
/// `turn ok`, and the session stays for the next request.
#[tokio::test]
async fn a_recovered_turn_delivers_its_answer() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The step carries the rejected event and the ordinary answer as raw
    // lines; the stub appends the `result` event of the turn after them.
    let script = write_script(
        dir.path(),
        "rejected-then-answer.json",
        &live_steps(vec![json!({
            "lines": [
                rejected_rate_limit_line(),
                assistant_line("msg_1", &[text_block("Recovered.")]),
            ],
        })]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("recovered-q")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(
        response.json()["content"][0]["text"],
        "Recovered.",
        "body: {}",
        response.body
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let turn = turn_line_of(&new, "1");
    assert_eq!(field(&turn, "sess"), Some(opens[0].clone()));
    assert!(
        !new.iter().any(|line| line.contains("session lost sess=")),
        "the session stayed: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("turn fail")),
        "no turn failed: {new:?}"
    );

    // The session still serves requests.
    let follow_up = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("recovered-q"),
            assistant_msg(response.json()["content"].clone()),
            user_msg("again")
        ])),
    )
    .await;
    assert_eq!(follow_up.status, 200, "body: {}", follow_up.body);
}

/// The synthetic notice of an API error that is NO limit (a 500): with an
/// error `result` the flagged turn ends the same way — the proxy ends the
/// process, the exit classifies the buffers — and the caller gets the 502
/// `upstream_error` with the notice as the message, never a 200 with the
/// notice as the answer.
#[tokio::test]
async fn an_api_error_notice_with_an_error_result_is_a_502() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "api-error-notice.json",
        &live_steps(vec![json!({
            "api_error_notice": "API Error: 500 Internal Server Error",
        })]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("api-error-500")])),
    )
    .await;
    assert_eq!(response.status, 502, "body: {}", response.body);
    assert_eq!(
        response.json()["error"]["type"],
        "upstream_error",
        "body: {}",
        response.body
    );
    // The message carries the evidence of the run under the one cut of
    // the contract (300 characters of the stdout tail, the stderr being
    // empty): the tail holds the notice turn, so its synthetic marker
    // rides even where the cut ends before the notice text.
    let body = response.json();
    let message = body["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("claude exit") && message.contains("<synthetic>"),
        "the evidence of the failed turn is the message: {message}"
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let sess = &opens[0];
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "turn fail mode=live sess={sess} turn=1 status=502"
            ))
        }),
        "the turn fail line names the 502: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("session lost sess={sess} reason=signal"))),
        "the proxy ended the process of the failed turn: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("turn ok mode=live")),
        "the failed turn has no turn ok line: {new:?}"
    );
    let health = get(&base, "/health", None).await;
    assert_eq!(
        health.json()["live_sessions"],
        0,
        "the session left the registry: {}",
        health.body
    );
}

// ---------- scenario 11 ----------

/// A tool result above 500,000 characters: the proxy closes the session
/// with the reason `oversize` and the request is a fresh start (D1 — the
/// plan turned the idea's flat run into a fresh start; the caller receives
/// the same answer either way). This test covers the `oversize` row of
/// scenario 10 and the first row of scenario 11.
#[tokio::test]
async fn an_oversize_text_result_runs_flat() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let (base, before, content) = start_fallback_session(
        dir.path(),
        live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
    )
    .await;
    let second_body = request_body(json!([
        user_msg("fallback-first"),
        assistant_msg(content),
        tool_results_msg(&[("toolu_0", json!("x".repeat(500_001)))]),
    ]));
    the_fresh_start_serves(
        &base,
        dir.path(),
        before,
        "fresh after oversize",
        second_body,
        "oversize",
    )
    .await;
}

/// A result with more than 32 images is oversize (D9): the session closes
/// and the request is a fresh start.
#[tokio::test]
async fn too_many_images_run_flat() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let (base, before, content) = start_fallback_session(
        dir.path(),
        live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
    )
    .await;
    let images: Vec<Value> = (0..33)
        .map(|_| {
            json!({ "type": "image",
                "source": { "type": "base64", "media_type": "image/png", "data": "" } })
        })
        .collect();
    let second_body = request_body(json!([
        user_msg("fallback-first"),
        assistant_msg(content),
        tool_results_msg(&[("toolu_0", Value::Array(images))]),
    ]));
    the_fresh_start_serves(
        &base,
        dir.path(),
        before,
        "fresh after images",
        second_body,
        "oversize",
    )
    .await;
}

/// A `document` block in the tail is not a continuation: the request falls
/// back with `shape` and a fresh session serves it.
#[tokio::test]
async fn a_document_block_runs_flat() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let (base, before, content) = start_fallback_session(
        dir.path(),
        live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
    )
    .await;
    let second_body = request_body(json!([
        user_msg("fallback-first"),
        assistant_msg(content),
        json!({ "role": "user", "content": [
            { "type": "document", "source": { "type": "base64",
              "media_type": "application/pdf", "data": "" } },
        ]}),
    ]));
    the_fresh_start_serves(
        &base,
        dir.path(),
        before,
        "fresh after document",
        second_body,
        "shape",
    )
    .await;
}

// ---------- 2.5.3 ----------

/// A flat run whose `CLAUDE_BIN` does not exist: the run cannot start its
/// CLI, and the proxy answers the 503 of the contract with
/// `retry-after: 5` (04-05-capacity.md, "503").
#[tokio::test]
async fn a_flat_run_with_a_missing_claude_bin_answers_503() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "flat"),
            ("CLAUDE_BIN", "/nonexistent/claude-cli"),
        ],
    ))
    .await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("flat-503")])),
    )
    .await;
    assert_eq!(response.status, 503, "body: {}", response.body);
    assert_eq!(response.header("retry-after"), Some("5"));
    let body = response.json();
    assert_eq!(
        body["error"]["type"], "api_error",
        "body: {}",
        response.body
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("claude could not start:"),
        "the message names the cause: {}",
        response.body
    );
    let new = new_lines(before);
    assert!(
        new.iter().any(|line| {
            line.contains("turn fail mode=flat sess=-") && line.contains("status=503")
        }),
        "the failure line of the flat run: {new:?}"
    );
}

// ---------- scenario 12 ----------

/// An error result: the marker line rides first, `isError` stays false,
/// and the session continues with the next turn.
#[tokio::test]
async fn an_error_result_gets_the_marker_and_the_session_continues() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "error-result.json",
        &json!({
            "live": true,
            "record_answers": dir.path().join("answers.log").display().to_string(),
            "steps": [
                relay_step("read", json!({ "path": "a.txt" })),
                text_step("continued after error"),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("error-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);

    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("error-first"),
            assistant_msg(first.json()["content"].clone()),
            json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "toolu_0",
                  "content": "boom", "is_error": true },
            ]}),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "continued after error",
        "the session continued after the error result: {}",
        second.body
    );

    // The answer the stub received: the marker line is the first line of
    // the text, and the result is not an error result (D9 — the CLI cuts
    // an error result above 11,000 characters, a successful text result
    // arrives complete).
    let answers = std::fs::read_to_string(dir.path().join("answers.log"))
        .expect("the stub recorded the answer");
    let answer: Value = serde_json::from_str(answers.lines().next().expect("one answer"))
        .expect("a recorded answer");
    let text = answer["result"]["content"][0]["text"]
        .as_str()
        .expect("a text");
    assert!(
        text.starts_with("[tool error]\n"),
        "the marker line rides first: {text:?}"
    );
    assert!(
        text.contains("boom"),
        "the content follows the marker: {text:?}"
    );
    assert_eq!(answer["result"]["isError"], false, "isError stays false");
    // The session continued: turn 2 rode in the same session.
    let new = new_lines(before);
    let session = field(
        new.iter()
            .find(|line| line.contains("session open sess="))
            .expect("the session opened"),
        "sess",
    )
    .expect("the sess field");
    turn_line_for(&new, &session, "2");
}

// ---------- scenario 13 ----------

/// The corrective turn, and the flat retry after a second empty reply:
/// `empty reply - corrective turn`, `reply still empty - flat retry`,
/// `session lost ... reason=empty_twice`, then `turn ok mode=flat` —
/// without an empty-reply retry of the flat run's own (D29).
#[tokio::test]
async fn the_corrective_turn_then_the_flat_retry() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "empty-twice.json",
        &json!({
            "state_file": dir.path().join("stub-state").display().to_string(),
            "runs": [
                // Two empty replies in the live session: the corrective
                // turn answers empty too.
                live_steps(vec![json!({ "blocks": [] }), json!({ "blocks": [] })]),
                // The flat run answers what its one run gives.
                json!({
                    "lines": [
                        assistant_line("msg_flat", &[text_block("flat after empty")]),
                        result_line(),
                    ],
                }),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("empty-twice")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(
        response.json()["content"][0]["text"],
        "flat after empty",
        "the flat run served the request: {}",
        response.body
    );

    assert!(
        log_contains("empty reply - corrective turn"),
        "the first empty reply sent the corrective turn"
    );
    assert!(
        log_contains("reply still empty - flat retry"),
        "the second empty reply sent the request flat"
    );
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session lost sess=") && line.contains("reason=empty_twice")),
        "the session ended with the reason of the second empty reply: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the request: {new:?}"
    );
    assert!(
        !new.iter()
            .any(|line| line.contains("empty reply - retrying once")),
        "the flat run has no empty-reply retry of its own (D29): {new:?}"
    );
}

// ---------- scenario 14 ----------

/// The caller goes away during the turn: the grace time (1 s) ends with no
/// attached request, and the session closes with `aborted`.
#[tokio::test]
async fn caller_gone_closes_the_session_after_the_grace() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "caller-gone.json",
        &live_steps(vec![json!({
            "sleep_ms": 4000,
            "blocks": [ { "type": "text", "text": "too late" } ],
        })]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SESSION_ABORT_GRACE", "1"),
        ],
    ))
    .await;
    let before = log_lines().len();

    // The caller attaches, then goes away while the turn runs.
    let request = tokio::spawn({
        let base = base.clone();
        async move {
            post_json(
                &base,
                "/v1/messages",
                TOKEN,
                request_body(json!([user_msg("caller-gone")])),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !log_contains("session open sess=") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the request must open the session");
    // The abort lands while the turn runs: the `session open` line means
    // the request reached the loop, and a short fixed delay after that
    // event is enough — the stub sleeps 4000 ms before it answers.
    tokio::time::sleep(Duration::from_millis(100)).await;
    request.abort();

    assert!(
        wait_for_log("reason=aborted", 5).await,
        "the grace time ended the session: {:?}",
        new_lines(before)
    );
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session lost sess=") && line.contains("reason=aborted")),
        "the lost line: {new:?}"
    );
}

/// A request that arrives in the grace time attaches to the turn: the
/// timer stops, the response goes out, and the session survives.
#[tokio::test]
async fn a_request_in_the_grace_time_attaches_to_the_turn() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "grace-attach.json",
        &live_steps(vec![json!({
            "sleep_ms": 4000,
            "blocks": [ { "type": "text", "text": "attached answer" } ],
        })]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SESSION_ABORT_GRACE", "3"),
        ],
    ))
    .await;
    let before = log_lines().len();
    let body = request_body(json!([user_msg("grace-attach")]));

    // The caller goes away once the session is open (the log line means
    // the request reached the loop, and the turn runs); the retry of the
    // gateway arrives right after — within the wide grace time, long
    // before the stub answers.
    let request = tokio::spawn({
        let base = base.clone();
        let body = body.clone();
        async move { post_json(&base, "/v1/messages", TOKEN, body).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !log_contains("session open sess=") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the first request must open the session");
    tokio::time::sleep(Duration::from_millis(100)).await;
    request.abort();
    let retry = post_json(&base, "/v1/messages", TOKEN, body).await;
    assert_eq!(retry.status, 200, "body: {}", retry.body);
    assert_eq!(retry.json()["content"][0]["text"], "attached answer");

    // The session survived: one session opened, no abort, and the retry
    // continued it instead of starting a second one.
    let new = new_lines(before);
    assert_eq!(opened_sessions(&new).len(), 1, "one session: {new:?}");
    assert!(
        !new.iter().any(|line| line.contains("reason=aborted")),
        "the attach stopped the grace timer: {new:?}"
    );
}

// ---------- scenario 15 ----------

/// A repeated request during the turn attaches to the turn (D33): the
/// gateway sends the identical body again, and the proxy recognizes the
/// repeat by the hashes of the whole message list of the running turn.
/// Both requests receive the same response, the debug line names the
/// repeat, and the turn runs once.
#[tokio::test]
async fn a_repeated_request_during_the_turn_gets_the_same_response() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "repeat-turn.json",
        &live_steps(vec![
            text_step("one"),
            json!({
                "sleep_ms": 4000,
                "blocks": [ { "type": "text", "text": "two" } ],
            }),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[("PROXY_SESSION_MODE", "live"), ("PROXY_LOG_LEVEL", "debug")],
    ))
    .await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("repeat-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "one");

    // The continuation starts the turn; the stub sleeps 4000 ms before it
    // answers, so the identical retry of the gateway arrives while the
    // turn runs. The acceptance is visible in the log before the retry is
    // sent; the poll's cap is generous so heavy load cannot exhaust it.
    let body = request_body(json!([
        user_msg("repeat-first"),
        assistant_msg(first.json()["content"].clone()),
        user_msg("repeat-second"),
    ]));
    let request = tokio::spawn({
        let base = base.clone();
        let body = body.clone();
        async move { post_json(&base, "/v1/messages", TOKEN, body).await }
    });
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if log_lines()
                .iter()
                .skip(before)
                .any(|line| line.contains("session continue sess=") && line.contains("kind=user"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the continuation must be accepted");
    let repeated = post_json(&base, "/v1/messages", TOKEN, body).await;
    assert_eq!(repeated.status, 200, "body: {}", repeated.body);
    assert_eq!(repeated.json()["content"][0]["text"], "two");
    let attached = request.await.expect("the task joins");
    assert_eq!(attached.status, 200, "body: {}", attached.body);
    assert_eq!(
        attached.json()["content"][0]["text"],
        "two",
        "both requests received the same response"
    );

    let new = new_lines(before);
    // One session opened: the repeat joined it instead of a fresh start,
    // and no request fell back to a second CLI turn.
    assert_eq!(opened_sessions(&new).len(), 1, "one session: {new:?}");
    assert!(
        !new.iter().any(|line| line.contains("session fall back")),
        "the repeat attached to the turn: {new:?}"
    );
    // The debug line of D33 names the repeat of the running turn.
    let session = field(
        new.iter()
            .find(|line| line.contains("session open sess="))
            .expect("the session opened"),
        "sess",
    )
    .expect("the sess field");
    assert!(
        new.iter()
            .any(|line| { line.contains(&format!("session repeat sess={session} running=true")) }),
        "the repeat of the running turn is logged: {new:?}"
    );
    // One turn, one turn line per request, both in the same session.
    let turn2: Vec<&String> = new
        .iter()
        .filter(|line| {
            line.contains("turn ok mode=live") && field(line, "turn").as_deref() == Some("2")
        })
        .collect();
    assert_eq!(turn2.len(), 2, "one line per request: {new:?}");
    assert_eq!(
        field(turn2[0], "sess"),
        field(turn2[1], "sess"),
        "the same session: {:?} | {:?}",
        turn2[0],
        turn2[1]
    );
    // The repeat started no turn: one continuation line, and the count of
    // served turns grew by one.
    let continues = new
        .iter()
        .filter(|line| line.contains("session continue sess="))
        .count();
    assert_eq!(continues, 1, "the repeat started no turn: {new:?}");
}

/// A repeated request after the turn gets the stored response (D33): the
/// same body as the second request, sent after the turn ended — what a
/// retry of the gateway sends. The response is byte-equal, the debug line
/// says `running=false`, and no turn runs.
#[tokio::test]
async fn after_the_turn_gets_the_stored_response() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "repeat-stored.json",
        &live_steps(vec![text_step("one"), text_step("two")]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[("PROXY_SESSION_MODE", "live"), ("PROXY_LOG_LEVEL", "debug")],
    ))
    .await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("stored-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "one");
    let body = request_body(json!([
        user_msg("stored-first"),
        assistant_msg(first.json()["content"].clone()),
        user_msg("stored-second"),
    ]));
    let second = post_json(&base, "/v1/messages", TOKEN, body.clone()).await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "two");

    // The same request again: the stored response of the second turn,
    // without a second CLI turn.
    let repeated = post_json(&base, "/v1/messages", TOKEN, body).await;
    assert_eq!(repeated.status, 200, "body: {}", repeated.body);
    assert_eq!(
        repeated.json(),
        second.json(),
        "the stored response is byte-equal: {}",
        repeated.body
    );
    let new = new_lines(before);
    let session = field(
        new.iter()
            .find(|line| line.contains("session open sess="))
            .expect("the session opened"),
        "sess",
    )
    .expect("the sess field");
    assert!(
        new.iter()
            .any(|line| { line.contains(&format!("session repeat sess={session} running=false")) }),
        "the repeat of the stored turn is logged: {new:?}"
    );
    // The repeat started no turn: one continuation, no third turn, no
    // fresh session, no fall back.
    let continues = new
        .iter()
        .filter(|line| line.contains("session continue sess="))
        .count();
    assert_eq!(continues, 1, "the repeat started no turn: {new:?}");
    assert!(
        !new.iter().any(|line| {
            line.contains("turn ok mode=live") && field(line, "turn").as_deref() == Some("3")
        }),
        "no third turn: {new:?}"
    );
    assert_eq!(opened_sessions(&new).len(), 1, "no fresh session: {new:?}");
    assert!(
        !new.iter().any(|line| line.contains("session fall back")),
        "no fall back: {new:?}"
    );
}

/// The old repeat shape keeps its answer through rule 2 of the loop: a
/// request that carries the conversation up to the response and nothing
/// new has an empty tail, and the empty tail is the stored continuation of
/// the first turn. Not a repeat by D33 (its message list differs from the
/// whole request of any turn) — a rule-2 hit.
#[tokio::test]
async fn an_empty_tail_still_gets_the_stored_response() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "repeat-empty-tail.json",
        &live_steps(vec![text_step("one"), text_step("two")]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("stored-first")])),
    )
    .await;
    assert_eq!(first.json()["content"][0]["text"], "one");

    // The conversation up to the response, nothing new: the stored
    // response of the first turn, without a second CLI turn.
    let repeated = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("stored-first"),
            assistant_msg(first.json()["content"].clone()),
        ])),
    )
    .await;
    assert_eq!(repeated.status, 200, "body: {}", repeated.body);
    assert_eq!(
        repeated.json(),
        first.json(),
        "the stored response is byte-equal: {}",
        repeated.body
    );
    let new = new_lines(before);
    assert!(
        !new.iter().any(|line| {
            line.contains("turn ok mode=live") && field(line, "turn").as_deref() == Some("2")
        }),
        "no second turn: {new:?}"
    );
    let continues = new
        .iter()
        .filter(|line| line.contains("session continue sess="))
        .count();
    assert_eq!(continues, 0, "no turn ran: {new:?}");
}

// ---------- scenario 16 ----------

/// A compaction event: the response is complete and goes out first, then
/// the session closes with `compacted`.
#[tokio::test]
async fn compact_boundary_ends_the_session_after_the_response() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "compact.json",
        &live_steps(vec![json!({
            "compact_boundary": true,
            "blocks": [ { "type": "text", "text": "after compaction" } ],
        })]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("compact-first")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["content"][0]["text"], "after compaction");

    assert!(
        wait_for_log("reason=compacted", 3).await,
        "the session closed after the response: {:?}",
        new_lines(before)
    );
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session lost sess=") && line.contains("reason=compacted")),
        "the lost line: {new:?}"
    );
}

// ---------- scenario 17 ----------

/// `system/init` without the relay server: the run fails with the 502 of
/// the contract (D3).
#[tokio::test]
async fn system_init_without_the_relay_server_gives_502() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "init-empty.json",
        &json!({
            "live": true,
            "init": { "mcp_servers": [] },
            "steps": [text_step("should not arrive")],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("init-empty")])),
    )
    .await;
    assert_eq!(response.status, 502, "body: {}", response.body);
    let body = response.json();
    assert_eq!(body["error"]["type"], "upstream_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("relay MCP server not connected:"),
        "message: {}",
        response.body
    );
}

// ---------- scenario 18 ----------

/// A denied call and a late block both end the session as `unrelayed`:
/// the denial (`detail=denied`) in one conversation, the late relay block
/// of a delivered response (`detail=late_call`) in another.
#[tokio::test]
async fn a_denied_call_and_a_late_block_end_the_session_as_unrelayed() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The late block: the response carries the stream events of the call,
    // the `message_stop` completes it, the first `assistant` event makes
    // the block count — and a second relay block of the same message id
    // arrives after the response went out.
    let late_lines = [
        message_start("msg_late"),
        content_block_start(
            0,
            json!({ "type": "tool_use", "id": "toolu_0", "name": "mcp__relay__read", "input": {} }),
        ),
        content_block_stop(0),
        message_stop(),
        assistant_line(
            "msg_late",
            &[tool_use_block("toolu_0", "mcp__relay__read", json!({}))],
        ),
        assistant_line(
            "msg_late",
            &[tool_use_block("toolu_1", "mcp__relay__search", json!({}))],
        ),
    ];
    let script = write_script(
        dir.path(),
        "unrelayed.json",
        &json!({
            "state_file": dir.path().join("stub-state").display().to_string(),
            "runs": [
                // (a) The denial: the stub sends no tools/call and writes
                //     the is_error results itself.
                live_steps(vec![json!({
                    "blocks": [ { "type": "tool_use", "name": "mcp__relay__read", "input": {} } ],
                    "denied": true,
                })]),
                // (b) The late block.
                live_steps(vec![json!({ "lines": late_lines })]),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let denied = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("denied-first")])),
    )
    .await;
    assert_eq!(denied.status, 200, "body: {}", denied.body);
    assert_eq!(denied.json()["content"][0]["name"], "read");

    let late = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("late-block-first")])),
    )
    .await;
    assert_eq!(late.status, 200, "body: {}", late.body);
    assert_eq!(late.json()["content"][0]["name"], "read");

    assert!(
        wait_for_log("reason=unrelayed detail=denied", 3).await,
        "the denial ends the session: {:?}",
        new_lines(before)
    );
    assert!(
        wait_for_log("reason=unrelayed detail=late_call", 3).await,
        "the late block ends the session: {:?}",
        new_lines(before)
    );
    let new = new_lines(before);
    assert!(
        new.iter().any(|line| {
            line.contains("session lost sess=") && line.contains("reason=unrelayed detail=denied")
        }),
        "the denial line: {new:?}"
    );
    assert!(
        new.iter().any(|line| {
            line.contains("session lost sess=")
                && line.contains("reason=unrelayed detail=late_call")
        }),
        "the late-block line: {new:?}"
    );
}

// ---------- scenario 19 ----------

/// The idle time: a session whose last CLI turn ended closes when no
/// request arrived in `PROXY_SESSION_IDLE_TTL`.
#[tokio::test]
async fn an_idle_session_closes_after_the_idle_ttl() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "idle-ttl.json",
        &live_steps(vec![text_step("idle answer")]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SESSION_IDLE_TTL", "1"),
        ],
    ))
    .await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("idle-first")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["content"][0]["text"], "idle answer");

    assert!(
        wait_for_log("reason=ttl", 4).await,
        "the idle time closed the session: {:?}",
        new_lines(before)
    );
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session evict sess=") && line.contains("reason=ttl")),
        "the eviction line: {new:?}"
    );
}

/// The held time: a session that expects results closes when no
/// continuation arrived in `PROXY_SESSION_HELD_TTL`. This test covers the
/// `held_ttl` row of scenario 10 too.
#[tokio::test]
async fn the_held_time_closes_the_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "held-ttl.json",
        &live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SESSION_HELD_TTL", "1"),
        ],
    ))
    .await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("held-first")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["content"][0]["name"], "read");

    assert!(
        wait_for_log("reason=held_ttl", 4).await,
        "the held time closed the session: {:?}",
        new_lines(before)
    );
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session lost sess=") && line.contains("reason=held_ttl")),
        "the lost line: {new:?}"
    );
}

/// The maximum age: a session closes at `PROXY_SESSION_MAX_AGE`.
#[tokio::test]
async fn the_maximum_age_closes_the_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "max-age.json",
        &live_steps(vec![text_step("old answer")]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SESSION_MAX_AGE", "1"),
        ],
    ))
    .await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("max-age-first")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);

    assert!(
        wait_for_log("reason=max_age", 4).await,
        "the maximum age closed the session: {:?}",
        new_lines(before)
    );
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session evict sess=") && line.contains("reason=max_age")),
        "the eviction line: {new:?}"
    );
}

/// The caps hold: at the cap per credential and at the global cap, a new
/// conversation finds no slot and its request runs flat —
/// `session fall back sess=- reason=cap` and a flat run. The busy session
/// that holds the slot expects results, so no idle session can be evicted.
#[tokio::test]
async fn the_caps_hold() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // Four runs: the two parts each consume a busy session and a flat run.
    let script = write_script(
        dir.path(),
        "caps.json",
        &json!({
            "state_file": dir.path().join("stub-state").display().to_string(),
            "runs": [
                live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
                json!({
                    "lines": [
                        assistant_line("msg_caps_a", &[text_block("flat a")]),
                        result_line(),
                    ],
                }),
                live_steps(vec![relay_step("read", json!({ "path": "b.txt" }))]),
                json!({
                    "lines": [
                        assistant_line("msg_caps_b", &[text_block("flat b")]),
                        result_line(),
                    ],
                }),
            ],
        }),
    );
    common::set_stub_script(&script);

    // (a) The cap per credential.
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SESSION_MAX_PER_CREDENTIAL", "1"),
        ],
    ))
    .await;
    let before = log_lines().len();
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("caps-a")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["name"], "read");
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("caps-b")])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "flat a");
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session fall back sess=- reason=cap")),
        "the cap refused the new session: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the request: {new:?}"
    );

    // (b) The global cap.
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SESSION_MAX_GLOBAL", "1"),
        ],
    ))
    .await;
    let before = log_lines().len();
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("caps-c")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("caps-d")])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "flat b");
    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session fall back sess=- reason=cap")),
        "the global cap refused the new session: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the request: {new:?}"
    );
}

// ---------- scenario 20: the memory line ----------

/// Write the three cgroup files of the memory line below `cgroup`. The
/// files appear once and do not change afterwards: the re-read of the
/// admission run sees the same values, and that is what makes the tested
/// request run flat — the path "evict, then admit" is the unit test of
/// `session.rs`, these tests use static files.
///
/// * `cgroup` - the directory that stands for the cgroup root.
/// * `anon_bytes` - the value of the `anon` line of `memory.stat`.
/// * `current_bytes` - the value of `memory.current`.
/// * `max_bytes` - the value of `memory.max`.
fn write_cgroup_files(cgroup: &Path, anon_bytes: u64, current_bytes: u64, max_bytes: u64) {
    std::fs::create_dir_all(cgroup).expect("the cgroup directory");
    std::fs::write(cgroup.join("memory.stat"), format!("anon {anon_bytes}\n"))
        .expect("memory.stat must write");
    std::fs::write(cgroup.join("memory.current"), format!("{current_bytes}\n"))
        .expect("memory.current must write");
    std::fs::write(cgroup.join("memory.max"), format!("{max_bytes}\n"))
        .expect("memory.max must write");
}

/// The shared state of a memory scenario: the configuration of
/// `test_config` and a registry whose memory readings come from the
/// temporary cgroup directory below `dir`.
///
/// * `dir` - the temporary directory of the test.
/// * `overrides` - `PROXY_*` variable names and values for this test.
fn memory_state(dir: &Path, overrides: &[(&str, &str)]) -> Arc<AppState> {
    Arc::new(AppState {
        config: test_config(dir, overrides),
        credentials: CredentialRegistry::new(),
        sessions: Arc::new(SessionRegistry::with_cgroup_root(dir.join("cgroup"))),
    })
}

/// The `memory anon=...` line with the given action among the new lines.
///
/// * `new` - the lines since the test started.
/// * `action` - the action the line must carry.
fn memory_line_of(new: &[String], action: &str) -> String {
    new.iter()
        .find(|line| {
            // The captured lines end with a newline, and `action` is the
            // last field of the line.
            let line = line.trim_end();
            line.contains("memory anon=") && field(line, "action").as_deref() == Some(action)
        })
        .cloned()
        .unwrap_or_else(|| {
            panic!("the memory line with action={action} must be in the log: {new:?}")
        })
}

/// The `memory` row of the fallback reasons (scenario 10): the memory line
/// above the soft line with no `Idle` session — the new session is
/// refused, the request runs flat. `session fall back sess=- reason=
/// memory`, the `memory ... action=flat` line, and a flat run serves the
/// request.
#[tokio::test]
async fn the_memory_line_runs_the_request_flat() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mib = 1024 * 1024;
    // Above the soft line (800 + the 512 MiB reserve is above 768), below
    // the hard line (800 is below 870).
    write_cgroup_files(&dir.path().join("cgroup"), 800 * mib, 800 * mib, 1024 * mib);
    let script = write_script(
        dir.path(),
        "memory-flat.json",
        &json!({
            "lines": [
                assistant_line("msg_flat", &[text_block("flat by memory")]),
                result_line(),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server_with(memory_state(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("memory-flat-first")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["content"][0]["text"], "flat by memory");

    let new = new_lines(before);
    assert!(
        new.iter()
            .any(|line| line.contains("session fall back sess=- reason=memory")),
        "the memory line refused the new session: {new:?}"
    );
    assert!(
        memory_line_of(&new, "flat").contains("max=1024"),
        "the flat line carries the limit in MiB: {:?}",
        memory_line_of(&new, "flat")
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the request: {new:?}"
    );
    assert!(
        opened_sessions(&new).is_empty(),
        "no session was opened: {new:?}"
    );
}

/// The soft line with one `Idle` session: the admission evicts it —
/// `session evict sess=<id8> reason=memory`, written while the run waits —
/// reads again, and because the files do not change the reading is still
/// above the soft line: the `memory ... action=flat` line, and the request
/// runs flat. The evict line comes before the memory line: the eviction
/// happened, then the reading.
#[tokio::test]
async fn the_soft_line_evicts_the_idle_session() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mib = 1024 * 1024;
    // The cgroup directory starts EMPTY: a read error turns the line off,
    // so the bootstrap session starts. The three files appear once, after
    // the bootstrap, and do not change from there on.
    let script = write_script(
        dir.path(),
        "memory-soft.json",
        &json!({
            "state_file": dir.path().join("stub-state").display().to_string(),
            "runs": [
                live_steps(vec![text_step("idle before the line")]),
                json!({
                    "lines": [
                        assistant_line("msg_soft_flat", &[text_block("flat after the eviction")]),
                        result_line(),
                    ],
                }),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server_with(memory_state(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    // The bootstrap session: the line is off, the session turns idle.
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("memory-soft-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "idle before the line");

    // The line appears: above the soft line, below the hard line. The
    // files do not change from here on.
    write_cgroup_files(&dir.path().join("cgroup"), 800 * mib, 800 * mib, 1024 * mib);

    // A new conversation: a fresh start. The admission evicts the idle
    // session, reads again (still above the soft line), and refuses.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("memory-soft-second")])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "flat after the eviction"
    );

    let new = new_lines(before);
    // The bootstrap session is the one victim.
    let opened = opened_sessions(&new);
    assert_eq!(opened.len(), 1, "one bootstrap session: {new:?}");
    let evicted: Vec<String> = new
        .iter()
        .filter(|line| line.contains("session evict sess=") && line.contains("reason=memory"))
        .filter_map(|line| field(line, "sess"))
        .collect();
    assert_eq!(
        evicted, opened,
        "the bootstrap session was evicted: {new:?}"
    );
    // The eviction happened, then the reading: the evict line of the
    // victim is written while the run awaits its waits, before the memory
    // line of the request.
    let evict_position = new
        .iter()
        .position(|line| line.contains("session evict sess=") && line.contains("reason=memory"))
        .expect("the eviction line");
    let flat_position = new
        .iter()
        .position(|line| {
            // The captured lines end with a newline, and `action` is the
            // last field of the line.
            let line = line.trim_end();
            line.contains("memory anon=") && field(line, "action").as_deref() == Some("flat")
        })
        .unwrap_or_else(|| panic!("the memory line must be in the log: {new:?}"));
    assert!(
        evict_position < flat_position,
        "the eviction came before the reading: {new:?}"
    );
    // The flat line carries sessions=0: the victim left the registry
    // before the run refused.
    let flat_line = memory_line_of(&new, "flat");
    assert_eq!(
        field(&flat_line, "sessions").as_deref(),
        Some("0"),
        "the eviction ran before the refusal: {flat_line}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("session fall back sess=- reason=memory")),
        "the request fell back: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the request: {new:?}"
    );
}

/// The hard line with one session that expects results: the admission
/// evicts it — `session evict sess=<id8> reason=memory`, written while the
/// run waits — logs `memory ... action=reject`, and the request runs flat.
/// The evict line comes before the reject line: the eviction happened,
/// then the reading.
#[tokio::test]
async fn the_hard_line_evicts_the_session_that_expects_results() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mib = 1024 * 1024;
    // The cgroup directory starts EMPTY (the line is off for the
    // bootstrap); the three files appear once after it, above the hard
    // line (900 is above 870), and do not change from there on.
    let script = write_script(
        dir.path(),
        "memory-hard.json",
        &json!({
            "state_file": dir.path().join("stub-state").display().to_string(),
            "runs": [
                live_steps(vec![relay_step("read", json!({ "path": "a.txt" }))]),
                json!({
                    "lines": [
                        assistant_line("msg_hard_flat", &[text_block("flat after the rejection")]),
                        result_line(),
                    ],
                }),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server_with(memory_state(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    // The bootstrap session: it answers with a relay call and expects the
    // results.
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("memory-hard-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["name"], "read");

    write_cgroup_files(&dir.path().join("cgroup"), 900 * mib, 900 * mib, 1024 * mib);

    // A new conversation: a fresh start. The admission finds no `Idle`
    // session, evicts the session that expects results at the hard line,
    // and refuses.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("memory-hard-second")])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "flat after the rejection"
    );

    let new = new_lines(before);
    // The bootstrap session is the one victim.
    let opened = opened_sessions(&new);
    assert_eq!(opened.len(), 1, "one bootstrap session: {new:?}");
    let evicted: Vec<String> = new
        .iter()
        .filter(|line| line.contains("session evict sess=") && line.contains("reason=memory"))
        .filter_map(|line| field(line, "sess"))
        .collect();
    assert_eq!(
        evicted, opened,
        "the bootstrap session was evicted: {new:?}"
    );
    // The eviction happened, then the reading: the evict line of the
    // victim is written while the run awaits its waits, before the memory
    // line of the request.
    let evict_position = new
        .iter()
        .position(|line| line.contains("session evict sess=") && line.contains("reason=memory"))
        .expect("the eviction line");
    let reject_position = new
        .iter()
        .position(|line| {
            // The captured lines end with a newline, and `action` is the
            // last field of the line.
            let line = line.trim_end();
            line.contains("memory anon=") && field(line, "action").as_deref() == Some("reject")
        })
        .expect("the memory line");
    assert!(
        evict_position < reject_position,
        "the eviction came before the reading: {new:?}"
    );
    // The reject line carries sessions=0: the victim left the registry
    // before the run refused.
    let reject_line = memory_line_of(&new, "reject");
    assert_eq!(
        field(&reject_line, "sessions").as_deref(),
        Some("0"),
        "the eviction ran before the refusal: {reject_line}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("session fall back sess=- reason=memory")),
        "the request fell back: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains("turn ok mode=flat sess=-")),
        "the flat run served the request: {new:?}"
    );
}

/// Proof that the runtime no longer blocks while an admission runs. The
/// slow victim of the plan for this proof is not buildable: the eviction
/// wait polls `is_alive`, which turns false the moment the loop of the
/// victim sets `Closing` — synchronously in its shutdown, before the stub
/// process is stopped (SIGKILL to the group, which no script arm can
/// delay) — so no stub arm can make the close slow. The window this test
/// measures is the awaited time of the admission itself: the eviction
/// poll and the 100 ms settle are `tokio::time::sleep` awaits, and
/// `/health` must answer through them in far under the 200 ms budget —
/// on the old blocking run it could not answer at all.
#[tokio::test]
async fn health_answers_while_the_admission_awaits() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mib = 1024 * 1024;
    let script = write_script(
        dir.path(),
        "memory-health.json",
        &json!({
            "state_file": dir.path().join("stub-state").display().to_string(),
            "runs": [
                live_steps(vec![text_step("idle before the line")]),
                json!({
                    "lines": [
                        assistant_line("msg_health_flat", &[text_block("flat while probed")]),
                        result_line(),
                    ],
                }),
            ],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server_with(memory_state(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;

    // The bootstrap session: the line is off (the cgroup directory is
    // empty), the session turns idle.
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("memory-health-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "idle before the line");

    // The line appears: above the soft line (800 + the 512 MiB reserve is
    // above 768), below the hard line. The files do not change afterwards.
    write_cgroup_files(&dir.path().join("cgroup"), 800 * mib, 800 * mib, 1024 * mib);

    // The probe: /health every 10 ms, each answer measured, until the
    // request of the second conversation came back.
    let probing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let probe = {
        let probing = Arc::clone(&probing);
        let base = base.clone();
        tokio::spawn(async move {
            let mut samples: Vec<(std::time::Instant, Duration)> = Vec::new();
            while probing.load(std::sync::atomic::Ordering::Relaxed) {
                let started = std::time::Instant::now();
                let response = get(&base, "/health", None).await;
                let elapsed = started.elapsed();
                assert_eq!(response.status, 200, "the health probe: {}", response.body);
                samples.push((started, elapsed));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            samples
        })
    };

    // A new conversation: its admission evicts the idle session, settles
    // for 100 ms, reads again, and refuses — all in awaits.
    let started_at = std::time::Instant::now();
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("memory-health-second")])),
    )
    .await;
    let answered_at = std::time::Instant::now();
    probing.store(false, std::sync::atomic::Ordering::Relaxed);
    let samples = tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .expect("the probe joins in time")
        .expect("the probe task does not panic");
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["text"], "flat while probed");

    // Every answer came in far under the budget — the runtime served the
    // probe through the whole admission.
    for (at, elapsed) in &samples {
        assert!(
            *elapsed < Duration::from_millis(200),
            "the probe answered in {elapsed:?} (started at {at:?})"
        );
    }
    // At least one answer landed while the admission of the request ran.
    let inside = samples
        .iter()
        .filter(|(at, elapsed)| {
            let completed = *at + *elapsed;
            completed >= started_at && completed <= answered_at
        })
        .count();
    assert!(
        inside >= 1,
        "no /health answer landed inside the admission window of {:?}: {samples:?}",
        answered_at - started_at
    );
}

// ---------- scenario 21 ----------

/// `stream_event` lines on the first model response, and none on the
/// response with the relay call: the fallback signal (`tools/call`) ends
/// that response, and every block comes back whole.
#[tokio::test]
async fn stream_events_first_with_one_event_per_block_comes_back_whole() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "stream-first.json",
        &live_steps(vec![
            // Stream events first, one `assistant` event per block.
            json!({
                "blocks": [ { "type": "text", "text": "first answer" } ],
                "assistant_events": "per_block",
            }),
            // No stream events: the relay `tools/call` is the fallback
            // end signal of this response.
            json!({
                "lines": [ assistant_line(
                    "msg_fallback",
                    &[tool_use_block("toolu_0", "mcp__relay__read", json!({}))],
                ) ],
                "tools_calls": [ { "name": "read", "arguments": {} } ],
            }),
            text_step("after result"),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("stream-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(first.json()["content"][0]["text"], "first answer");
    assert_eq!(first.json()["stop_reason"], "end_turn");

    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("stream-first"),
            assistant_msg(first.json()["content"].clone()),
            user_msg("make the call"),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(second.json()["content"][0]["name"], "read");
    assert_eq!(second.json()["stop_reason"], "tool_use");

    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("stream-first"),
            assistant_msg(first.json()["content"].clone()),
            user_msg("make the call"),
            assistant_msg(second.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("the file"))]),
        ])),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    assert_eq!(third.json()["content"][0]["text"], "after result");

    let new = new_lines(before);
    let turn1 = turn_line_of(&new, "1");
    let turn2 = turn_line_of(&new, "2");
    let turn3 = turn_line_of(&new, "3");
    assert_eq!(field(&turn1, "sess"), field(&turn2, "sess"));
    assert_eq!(field(&turn2, "sess"), field(&turn3, "sess"));
}

// ---------- the relay channel under big answers ----------

/// The tool definitions of the wedge test: one `read` tool and one
/// `write` tool, whose `content` argument carries the big call.
fn read_write_tools() -> Value {
    json!([
        { "name": "read", "description": "Read a file",
          "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } } },
        { "name": "write", "description": "Write a file",
          "input_schema": { "type": "object", "properties": { "content": { "type": "string" } } } },
    ])
}

/// A `/v1/messages` body with the `read` and `write` tools of the wedge
/// test.
///
/// * `messages` - the messages of the conversation.
fn read_write_request_body(messages: Value) -> String {
    json!({ "model": "sonnet", "messages": messages, "tools": read_write_tools() }).to_string()
}

/// A big answer (a 300,000-character result) and a big call (a
/// 250,000-byte `tools/call`) in flight at the same time must not wedge
/// the relay channel (the finding of the phase-2 review): both sizes are
/// above the socket buffer of about 208 KB, so a proxy that stops reading
/// while it writes the first answer blocks the shim's write of the second
/// call, and neither side reads — the turn ends at the turn limit
/// (`reason=timeout`) and the session is lost. The writer fix keeps the
/// reading alive; the step holds its calls behind a signal file, so both
/// results are stored before the CLI dispatches — the order that wedges.
///
/// The sizes are chosen BELOW the limit of the known "Blocking writes of
/// the shim" row in 04-03-live-sessions.md: with the stub's parallel
/// dispatch the wedge comes back once the call is big enough that the
/// shim writes it with blocking calls in one loop (about the size of the
/// answer) — this test covers the sizes the writer fix holds, not that
/// limit.
#[tokio::test]
async fn a_big_answer_and_a_big_call_do_not_wedge_the_relay_channel() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let signal = dir.path().join("dispatch-go.flag");
    let big_call = "y".repeat(250_000);
    let step = json!({
        "blocks": [
            { "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "a.txt" } },
            { "type": "tool_use", "name": "mcp__relay__write", "input": { "content": big_call } },
        ],
        "tools_calls": [
            { "name": "read", "arguments": { "path": "a.txt" } },
            { "name": "write", "arguments": { "content": big_call } },
        ],
        "parallel": true,
        "hold_calls_until": signal.display().to_string(),
    });
    let script = write_script(
        dir.path(),
        "no-wedge.json",
        &json!({
            "live": true,
            "record_answers": dir.path().join("answers.log").display().to_string(),
            "steps": [step, text_step("no wedge final answer"), text_step("still alive answer")],
        }),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("PROXY_SUBPROCESS_TIMEOUT", "10"),
        ],
    ))
    .await;
    let before = log_lines().len();

    // Turn 1: the two relay calls come back to the caller.
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        read_write_request_body(json!([user_msg("no-wedge-first")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let body = first.json();
    let content = body["content"].as_array().expect("a content array");
    assert_eq!(content.len(), 2, "two calls: {}", first.body);
    assert_eq!(content[0]["name"], "read");
    assert_eq!(content[1]["name"], "write");

    // The continuation carries the big result for the read call and a
    // short one for the write call, BEFORE the signal file exists: the
    // stub holds its calls, so the proxy stores both results first. The
    // `session continue` line is written after the results are in the
    // buffer, so its arrival is the gate.
    let second_body = read_write_request_body(json!([
        user_msg("no-wedge-first"),
        assistant_msg(first.json()["content"].clone()),
        tool_results_msg(&[
            ("toolu_0", json!("x".repeat(300_000))),
            ("toolu_1", json!("ok"))
        ]),
    ]));
    let second = tokio::spawn({
        let base = base.clone();
        let second_body = second_body.clone();
        async move { post_json(&base, "/v1/messages", TOKEN, second_body).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if log_lines()
                .iter()
                .skip(before)
                .any(|line| line.contains("session continue sess="))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the continuation must be accepted");
    // The gate opens: the stub dispatches both calls back to back.
    std::fs::write(&signal, "go").expect("the signal file");

    let second = second.await.expect("the task joins");
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "no wedge final answer",
        "the turn ended with the final answer inside the turn limit: {} — the log of the test: {:?}",
        second.body,
        new_lines(before)
    );

    // Both calls were answered: the recorded answers hold the two texts.
    let answers = std::fs::read_to_string(dir.path().join("answers.log"))
        .expect("the stub recorded the answers");
    let recorded: Vec<Value> = answers
        .lines()
        .map(|line| serde_json::from_str(line).expect("a recorded answer"))
        .collect();
    assert_eq!(recorded.len(), 2, "two answers: {answers}");
    let texts: Vec<&str> = recorded
        .iter()
        .map(|answer| {
            answer["result"]["content"][0]["text"]
                .as_str()
                .expect("a text result")
        })
        .collect();
    assert!(
        texts.iter().any(|text| text.len() == 300_000),
        "the big result was delivered: {answers}"
    );
    assert!(
        texts.contains(&"ok"),
        "the short result was delivered: {answers}"
    );

    // The turn limit was never hit: no `reason=timeout` in the log.
    let new = new_lines(before);
    assert!(
        !new.iter().any(|line| line.contains("reason=timeout")),
        "no timeout in a healthy turn: {new:?}"
    );

    // The session stayed alive: one more turn rides in the same session.
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        read_write_request_body(json!([
            user_msg("no-wedge-first"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[
                ("toolu_0", json!("x".repeat(300_000))),
                ("toolu_1", json!("ok"))
            ]),
            assistant_msg(second.json()["content"].clone()),
            user_msg("are you still there"),
        ])),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    assert_eq!(third.json()["content"][0]["text"], "still alive answer");
    let new = new_lines(before);
    let turn2 = turn_line_of(&new, "2");
    let turn3 = turn_line_of(&new, "3");
    assert_eq!(
        field(&turn2, "sess"),
        field(&turn3, "sess"),
        "the session survived the big answers: {turn2} | {turn3}"
    );
}

// ---------- the captured order of the real CLI (rule 9) ----------

/// One step in the captured order of CLI 2.1.345: the echo of a block
/// before its `content_block_stop`, the calls dispatched ONE CALL AT A
/// TIME (the first at the stop of its block, the next only after the
/// answer of the one before), `message_stop` after the last stop, the
/// `rate_limit_event` with the status `allowed` after the response. This
/// is the order the raw captures of 2026-12-17 measured; the follow-up
/// response of a two-call conversation reproduces the finding of the
/// review under it.
///
/// * `blocks` - the content blocks of the response (the stub assigns the
///   `toolu_<index>` ids).
/// * `calls` - the `tools_calls` entries (an empty array for a response
///   without relay calls).
fn captured_step(blocks: Vec<Value>, calls: Value) -> Value {
    json!({
        "captured_cli_order": true,
        "blocks": blocks,
        "tools_calls": calls,
    })
}

/// The blocks of the two relay calls of the finding: a `read` and a
/// `search`, without ids — the stub names them `toolu_0` and `toolu_1`
/// by their positions.
fn two_relay_call_blocks() -> Vec<Value> {
    vec![
        json!({ "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "a.txt" } }),
        json!({ "type": "tool_use", "name": "mcp__relay__search", "input": { "q": "b" } }),
    ]
}

/// The dispatch entries of the two relay calls of the finding: a `read`
/// and a `search`.
fn two_relay_calls() -> Value {
    json!([
        { "name": "read", "arguments": { "path": "a.txt" } },
        { "name": "search", "arguments": { "q": "b" } },
    ])
}

/// The assertions the finding tests share: the follow-up response carries
/// every announced block in order, one session served the conversation,
/// the follow-up response completed at its own `message_stop`, and no
/// call was judged late.
///
/// * `new` - the log lines since the test started.
/// * `follow_up` - the response of the follow-up request.
/// * `expected` - the kinds of the announced blocks, in order.
fn assert_follow_up_is_whole(new: &[String], follow_up: &common::TestResponse, expected: &[&str]) {
    let opens = opened_sessions(new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let sess = &opens[0];
    // The follow-up completed at its own `message_stop`, not at a first
    // echo that a fed delivery call armed (rule 9).
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("response end sess={sess} signal=message_stop"))),
        "the follow-up completed at the message_stop: {new:?}"
    );
    assert!(
        !new.iter()
            .any(|line| line.contains("reason=unrelayed detail=late_call")),
        "no call was judged late: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("session lost sess=")),
        "the session stayed: {new:?}"
    );
    assert_eq!(follow_up.status, 200, "body: {}", follow_up.body);
    let content = follow_up.json()["content"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        content.len(),
        expected.len(),
        "every announced block is present: {}",
        follow_up.body
    );
    for (index, kind) in expected.iter().enumerate() {
        assert_eq!(
            content[index]["type"].as_str().unwrap_or(""),
            *kind,
            "block {index} is a {kind}: {}",
            follow_up.body
        );
    }
}

// ---------- the finding of the review: the captured order (rule 9) ----------

/// The finding of the review, shape `[text, tool_use]`: a response with
/// TWO relay calls in the captured order of CLI 2.1.345, their results
/// accepted, and a chained follow-up with one text and one `tool_use`
/// block. The delivery call of the second call goes out only after the
/// results were accepted (one call at a time); fed to the tracker it
/// armed the follow-up's window and the response came back with one
/// block, then the chained call ended the session with `late_call`.
/// With rule 9 the follow-up comes back WHOLE and the session stays.
#[tokio::test]
async fn a_follow_up_after_two_calls_is_whole_text_then_tool_use() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "captured-text-tool.json",
        &live_steps(vec![
            captured_step(two_relay_call_blocks(), two_relay_calls()),
            captured_step(
                vec![
                    json!({ "type": "text", "text": "step two" }),
                    json!({ "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "c.txt" } }),
                ],
                json!([ { "name": "read", "arguments": { "path": "c.txt" } } ]),
            ),
            captured_step(
                vec![json!({ "type": "text", "text": "the final answer" })],
                json!([]),
            ),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("cap-1")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(
        first.json()["content"]
            .as_array()
            .expect("two calls")
            .iter()
            .filter(|block| block["type"] == "tool_use")
            .count(),
        2,
        "the first response carries both calls: {}",
        first.body
    );

    // The results of both calls; the CLI chains into the follow-up.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-1"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
        ])),
    )
    .await;
    let new = new_lines(before);
    assert_follow_up_is_whole(&new, &second, &["text", "tool_use"]);

    // The chained call of the follow-up is answered; the turn completes
    // with the final text in the SAME session.
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-1"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
            assistant_msg(second.json()["content"].clone()),
            tool_results_msg(&[("toolu_1", json!("c body"))]),
        ])),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    assert_eq!(
        third.json()["content"][0]["text"],
        "the final answer",
        "body: {}",
        third.body
    );
    let new = new_lines(before);
    let turn1 = turn_line_of(&new, "1");
    let turn2 = turn_line_of(&new, "2");
    let turn3 = turn_line_of(&new, "3");
    assert_eq!(field(&turn1, "sess"), field(&turn2, "sess"));
    assert_eq!(field(&turn2, "sess"), field(&turn3, "sess"));
}

/// The finding of the review, shape `[text, text]`: a follow-up of two
/// plain text blocks after a two-call response. Without rule 9 the fed
/// delivery call completed the follow-up at its first echo, and the
/// caller got one text block.
#[tokio::test]
async fn a_follow_up_after_two_calls_is_whole_two_texts() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "captured-two-texts.json",
        &live_steps(vec![
            captured_step(two_relay_call_blocks(), two_relay_calls()),
            captured_step(
                vec![
                    json!({ "type": "text", "text": "first part" }),
                    json!({ "type": "text", "text": "second part" }),
                ],
                json!([]),
            ),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("cap-2")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-2"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
        ])),
    )
    .await;
    let new = new_lines(before);
    assert_follow_up_is_whole(&new, &second, &["text", "text"]);
    assert_eq!(
        second.json()["content"][0]["text"],
        "first part",
        "body: {}",
        second.body
    );
    assert_eq!(
        second.json()["content"][1]["text"],
        "second part",
        "body: {}",
        second.body
    );
}

/// The finding of the review, shape `[tool_use, text]`: a follow-up that
/// opens with a relay call and closes with text. The call parks for the
/// exchange of the follow-up (rule 7) and the response completes at its
/// own `message_stop` (rule 9): both blocks ride, the session stays.
#[tokio::test]
async fn a_follow_up_after_two_calls_is_whole_tool_use_then_text() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "captured-tool-text.json",
        &live_steps(vec![
            captured_step(two_relay_call_blocks(), two_relay_calls()),
            captured_step(
                vec![
                    json!({ "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "c.txt" } }),
                    json!({ "type": "text", "text": "after the call" }),
                ],
                json!([ { "name": "read", "arguments": { "path": "c.txt" } } ]),
            ),
            captured_step(
                vec![json!({ "type": "text", "text": "the final answer" })],
                json!([]),
            ),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("cap-3")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-3"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
        ])),
    )
    .await;
    let new = new_lines(before);
    assert_follow_up_is_whole(&new, &second, &["tool_use", "text"]);

    // The call of the follow-up is answered; the final text lands in the
    // same session.
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-3"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
            assistant_msg(second.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("c body"))]),
        ])),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    assert_eq!(third.json()["content"][0]["text"], "the final answer");
    let new = new_lines(before);
    let turn3 = turn_line_of(&new, "3");
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    assert_eq!(
        field(&turn3, "sess"),
        Some(opens[0].clone()),
        "the third turn rode the same session: {turn3}"
    );
}

/// A `thinking` block in the stream of the follow-up: the thinking echo
/// precedes its stop like every block, and with rule 9 nothing completes
/// the follow-up before its `message_stop` — all three blocks ride.
#[tokio::test]
async fn a_follow_up_after_two_calls_survives_a_thinking_block() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "captured-thinking.json",
        &live_steps(vec![
            captured_step(two_relay_call_blocks(), two_relay_calls()),
            captured_step(
                vec![
                    json!({ "type": "thinking", "text": "let me think" }),
                    json!({ "type": "text", "text": "working" }),
                    json!({ "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "c.txt" } }),
                ],
                json!([ { "name": "read", "arguments": { "path": "c.txt" } } ]),
            ),
            captured_step(
                vec![json!({ "type": "text", "text": "the final answer" })],
                json!([]),
            ),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("cap-4")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-4"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
        ])),
    )
    .await;
    let new = new_lines(before);
    assert_follow_up_is_whole(&new, &second, &["thinking", "text", "tool_use"]);
}

/// A pause between the lines of the follow-up (`pause_after_line_ms`
/// after the stop of the first block, a slow writer): with rule 9 no
/// quiet period is armed — nothing was fed for the follow-up's window —
/// and the response comes back whole after the pause.
#[tokio::test]
async fn a_follow_up_after_two_calls_survives_a_pause_between_the_lines() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = write_script(
        dir.path(),
        "captured-pause.json",
        &live_steps(vec![
            captured_step(two_relay_call_blocks(), two_relay_calls()),
            json!({
                "captured_cli_order": true,
                "blocks": [
                    { "type": "text", "text": "step two" },
                    { "type": "tool_use", "name": "mcp__relay__read", "input": { "path": "c.txt" } },
                ],
                "tools_calls": [ { "name": "read", "arguments": { "path": "c.txt" } } ],
                "pause_after_line_ms": { "index": 4, "ms": 150 },
            }),
            captured_step(
                vec![json!({ "type": "text", "text": "the final answer" })],
                json!([]),
            ),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("cap-5")])),
    )
    .await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-5"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
        ])),
    )
    .await;
    let new = new_lines(before);
    assert_follow_up_is_whole(&new, &second, &["text", "tool_use"]);
    assert!(
        !new.iter().any(|line| line.contains("reply empty")),
        "the pause cut nothing: {new:?}"
    );

    // The chained call is answered; the final text lands in the same
    // session.
    let third = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("cap-5"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_0", json!("a body")), ("toolu_1", json!("b hits"))]),
            assistant_msg(second.json()["content"].clone()),
            tool_results_msg(&[("toolu_1", json!("c body"))]),
        ])),
    )
    .await;
    assert_eq!(third.status, 200, "body: {}", third.body);
    assert_eq!(third.json()["content"][0]["text"], "the final answer");
}

// ---------- the finding of the review: a death after a healthy response ----------

/// A CLI death after a healthy response is `dead`, never a 429: the first
/// run writes the healthy response with the `rate_limit_event` (status
/// `allowed`) that the real CLI writes after every response, then exits 3
/// before any `result`. The wording regex reads the tail without the
/// event line (04-02, "Failure mapping", the amendment of 2026-12-17), so
/// the classification is a 502 and the request falls back with `dead` —
/// the fresh start answers the request. Before the amendment the event's
/// type name turned this into a 429 with a `retry-after` of about an
/// hour.
#[tokio::test]
async fn a_death_after_a_healthy_response_is_dead_not_429() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The first run of the stand-in dies after the healthy response; the
    // marker file switches every later run to the final answer. The first
    // request of the test is itself the fresh start (`routes.rs` runs a
    // fallback of it with `can_restart = false`), so its own `dead`
    // fallback runs flat (D1) — the designed path: the flat run's second
    // process reads the marker and answers.
    let marker = dir.path().join("died-once");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nif [ -f '{}' ]; then\n  printf '%s\\n' {}\n  printf '%s\\n' {}\n  exit 0\nfi\ntouch '{}'\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nexit 3\n",
        common::sh_quote(&init_line()),
        marker.display(),
        common::sh_quote(&assistant_line("msg_2", &[text_block("the final answer")])),
        common::sh_quote(&result_line()),
        marker.display(),
        common::sh_quote(&message_start("msg_1")),
        common::sh_quote(&assistant_line(
            "msg_1",
            &[text_block("the healthy answer")]
        )),
        common::sh_quote(&message_stop()),
        common::sh_quote(&allowed_rate_limit_line()),
    );
    let bin = common::write_sh(dir.path(), &script);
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
        request_body(json!([user_msg("healthy-death-q")])),
    )
    .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(
        response.json()["content"][0]["text"],
        "the final answer",
        "the fresh start answered: {}",
        response.body
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert!(!opens.is_empty(), "the dead session opened: {new:?}");
    assert!(
        new.iter().any(|line| {
            line.contains(&format!("session fall back sess={} reason=dead", opens[0]))
        }),
        "the death after the healthy response is `dead`: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("status=429")),
        "no 429 for the death: {new:?}"
    );
    assert!(
        new.iter().any(|line| line.contains("turn ok")),
        "a turn served the request after the fall back: {new:?}"
    );
}

/// The past reset of the capture of 2026-12-17 in LIVE mode: the rejected
/// event, the notice and the error `result` of the failed turn, and a CLI
/// that stays alive on its open stdin. The proxy ends the process of the
/// flagged turn and the exit classifies the turn — a 429 without a
/// `retry-after`, because the window is already over.
#[tokio::test]
async fn the_past_reset_of_the_capture_is_a_429_without_retry_after_in_live() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let notice = json!({
        "type": "assistant",
        "message": {
            "id": "msg_1", "model": "<synthetic>", "role": "assistant",
            "stop_reason": "stop_sequence", "type": "message", "usage": {},
            "content": [{ "type": "text", "text": limit_notice_text() }],
        },
        "error": "rate_limit",
        "is_api_error_message": true,
        "api_error_status": 429,
        "api_error": "usage_limit_reached",
        "api_error_type": "rate_limit_error",
        "api_error_origin": "first_party",
    })
    .to_string();
    let failed_result = json!({
        "type": "result", "subtype": "success", "is_error": true,
        "terminal_reason": "api_error", "api_error_status": 429,
        "api_error_type": "rate_limit_error", "api_error": "usage_limit_reached",
        "total_cost_usd": 0, "usage": {}, "result": limit_notice_text(),
    })
    .to_string();
    // The raw stand-in instead of the stub: a lines-step of the stub
    // would append its own `result` event behind the failed one, and a
    // line the CLI writes before the proxy ends its process must not
    // stay a success result — the recovered rule reads it as a recovery.
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nwhile IFS= read -r line; do :; done\n",
        common::sh_quote(&init_line()),
        common::sh_quote(&past_reset_rate_limit_line()),
        common::sh_quote(&notice),
        common::sh_quote(&failed_result),
    );
    let bin = common::write_sh(dir.path(), &script);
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
        request_body(json!([user_msg("past-live-q")])),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
    assert!(
        response.header("retry-after").is_none(),
        "the past reset carries no retry-after: {:?}",
        response.header("retry-after")
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "turn fail mode=live sess={} turn=1 status=429",
                opens[0]
            ))
        }),
        "the turn fail line names the 429: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("session lost sess={} reason=signal", opens[0]))),
        "the proxy ended the process of the failed turn: {new:?}"
    );
}

// ---------- the residual shapes of a flagged turn (04-04) ----------

/// A recovered turn whose response carries a RELAY call: a rejected
/// `rate_limit_event` early in the turn, then a healthy response with one
/// `tool_use` block. The CLI waits at its call — no `result` event comes
/// while it waits — so the response must go out AT ONCE: it is no notice
/// (a notice's response carries no relay call), and the session then
/// awaits the results as usual. Without the hold-narrowing the flagged
/// turn held this response until the turn limit.
#[tokio::test]
async fn a_recovered_relay_response_goes_out_at_once() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    // The first step carries the rejected event and the healthy relay
    // response as raw lines, and dispatches the call of the block after
    // them; the second step is the final answer of the recovered turn.
    let tool_block = tool_use_block("toolu_r", "mcp__relay__read", json!({ "path": "a.txt" }));
    let script = write_script(
        dir.path(),
        "rejected-then-relay.json",
        &live_steps(vec![
            json!({
                "lines": [
                    rejected_rate_limit_line(),
                    message_start("msg_1"),
                    content_block_start(0, json!({
                        "type": "tool_use", "id": "toolu_r",
                        "name": "mcp__relay__read", "input": {},
                    })),
                    content_block_delta(0, json!({
                        "type": "input_json_delta", "partial_json": "{\"path\":\"a.txt\"}",
                    })),
                    assistant_line("msg_1", &[tool_block]),
                    content_block_stop(0),
                    message_stop(),
                ],
                "tools_calls": [ { "name": "read", "arguments": { "path": "a.txt" } } ],
            }),
            text_step("the final answer"),
        ]),
    );
    common::set_stub_script(&script);
    let base = spawn_server(test_config(dir.path(), &[("PROXY_SESSION_MODE", "live")])).await;
    let before = log_lines().len();

    let started = std::time::Instant::now();
    let first = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("rejected-relay-q")])),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(first.status, 200, "body: {}", first.body);
    assert_eq!(
        first.json()["content"][0]["type"],
        "tool_use",
        "the recovered response carries its call: {}",
        first.body
    );
    assert_eq!(first.json()["content"][0]["name"], "read");
    assert!(
        elapsed < Duration::from_secs(2),
        "the recovered relay response waits for no result event: {elapsed:?}"
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let turn = turn_line_of(&new, "1");
    assert_eq!(field(&turn, "sess"), Some(opens[0].clone()));
    assert!(
        !new.iter().any(|line| line.contains("session lost sess=")),
        "the session stays and awaits the results: {new:?}"
    );

    // The caller answers the call; the recovered turn completes normally.
    let second = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([
            user_msg("rejected-relay-q"),
            assistant_msg(first.json()["content"].clone()),
            tool_results_msg(&[("toolu_r", json!("the file body"))]),
        ])),
    )
    .await;
    assert_eq!(second.status, 200, "body: {}", second.body);
    assert_eq!(
        second.json()["content"][0]["text"],
        "the final answer",
        "body: {}",
        second.body
    );
    let new = new_lines(before);
    let turn2 = turn_line_of(&new, "2");
    assert_eq!(
        field(&turn2, "sess"),
        Some(opens[0].clone()),
        "the second turn rode the same session: {turn2}"
    );
}

/// A flagged turn that holds NO answer: a rejected `rate_limit_event`,
/// then a `result` event that names no failure, and no assistant event at
/// all. There is nothing to recover, so the turn ends at its result
/// event: the proxy ends the process, the exit classifies the buffers,
/// and the 429 arrives at once — not after the turn limit.
#[tokio::test]
async fn a_flagged_turn_without_an_answer_ends_at_its_result() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nwhile IFS= read -r line; do :; done\n",
        common::sh_quote(&init_line()),
        common::sh_quote(&rejected_rate_limit_line()),
        common::sh_quote(&result_line()),
    );
    let bin = common::write_sh(dir.path(), &script);
    let base = spawn_server(test_config(
        dir.path(),
        &[
            ("PROXY_SESSION_MODE", "live"),
            ("CLAUDE_BIN", bin.to_str().expect("a utf-8 path")),
        ],
    ))
    .await;
    let before = log_lines().len();

    let started = std::time::Instant::now();
    let response = post_json(
        &base,
        "/v1/messages",
        TOKEN,
        request_body(json!([user_msg("noanswer-q")])),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(response.header("x-should-retry"), Some("true"));
    assert!(
        response.header("retry-after").is_some(),
        "the reset of the rejected window is in the future"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "the flagged turn without an answer ends at its result event: {elapsed:?}"
    );
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let sess = &opens[0];
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "turn fail mode=live sess={sess} turn=1 status=429"
            ))
        }),
        "the turn fail line names the 429: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("session lost sess={sess} reason=signal"))),
        "the proxy ended the process of the flagged turn: {new:?}"
    );
}

/// The notice of an exhausted subscription whose `result` event names NO
/// failure (a CLI that leaves `is_error` out): the notice must never
/// become the answer. The last `assistant` event of the turn carried
/// `is_api_error_message`, so the result event ends the flagged turn the
/// same way an error result would — the exit classifies the buffers, and
/// the caller gets the 429.
#[tokio::test]
async fn a_notice_with_a_non_error_result_is_429_not_the_answer() {
    let _guard = common::stub_guard();
    install_log_capture();
    let dir = tempfile::tempdir().expect("a temporary directory");
    let notice = json!({
        "type": "assistant",
        "message": {
            "id": "msg_1", "model": "<synthetic>", "role": "assistant",
            "stop_reason": "stop_sequence", "type": "message", "usage": {},
            "content": [{ "type": "text", "text": limit_notice_text() }],
        },
        "error": "rate_limit",
        "is_api_error_message": true,
        "api_error_status": 429,
        "api_error": "usage_limit_reached",
        "api_error_type": "rate_limit_error",
        "api_error_origin": "first_party",
    })
    .to_string();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nprintf '%s\\n' {}\nwhile IFS= read -r line; do :; done\n",
        common::sh_quote(&init_line()),
        common::sh_quote(&rejected_rate_limit_line()),
        common::sh_quote(&notice),
        common::sh_quote(&result_line()),
    );
    let bin = common::write_sh(dir.path(), &script);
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
        request_body(json!([user_msg("notice-nonerror-q")])),
    )
    .await;
    assert_eq!(response.status, 429, "body: {}", response.body);
    assert_eq!(
        response.json()["error"]["type"],
        "rate_limit_error",
        "body: {}",
        response.body
    );
    assert_eq!(response.header("x-should-retry"), Some("true"));
    let new = new_lines(before);
    let opens = opened_sessions(&new);
    assert_eq!(opens.len(), 1, "one session opened: {new:?}");
    let sess = &opens[0];
    assert!(
        new.iter().any(|line| {
            line.contains(&format!(
                "turn fail mode=live sess={sess} turn=1 status=429"
            ))
        }),
        "the turn fail line names the 429: {new:?}"
    );
    assert!(
        !new.iter().any(|line| line.contains("turn ok mode=live")),
        "the notice never rides to the caller as the answer: {new:?}"
    );
    assert!(
        new.iter()
            .any(|line| line.contains(&format!("session lost sess={sess} reason=signal"))),
        "the proxy ended the process of the flagged turn: {new:?}"
    );
    let health = get(&base, "/health", None).await;
    assert_eq!(
        health.json()["live_sessions"],
        0,
        "the session left the registry: {}",
        health.body
    );
}
