//! The stub CLI for tests: the protocol of the real `claude` CLI without a
//! model and without a credential.
//!
//! The proxy starts this binary instead of the real CLI (via `CLAUDE_BIN`)
//! in the integration tests. It imitates the command line of the real CLI:
//! it accepts every flag of the argv in 04-02-behavior-parity.md and
//! ignores the ones it does not need.
//!
//! Two modes exist. FLAT mode (the default) reads stdin to the end — the
//! proxy of flat mode writes one line and closes stdin — and then follows
//! the script of the run. LIVE mode (the script key `live: true`) reads
//! stdin line by line, like the real CLI of a live session: one user line
//! per request turn, the tool results over the relay pipes as MCP answers,
//! and a `result` event at the end of every CLI turn.
//!
//! Both modes write the `system/init` event first (after the handshake),
//! like the real CLI reports its MCP servers at start — with the entry
//! `relay` `connected` when the run started the relay server. The proxy
//! reads the line for its system/init check (D3) on a run with relay
//! tools. A run without a relay server writes no init here; a script
//! that needs a report carries its own init line in `lines`.
//!
//! # The script
//!
//! The variable `STUB_SCRIPT` names the path of a JSON file. The stub
//! reads the file at start and picks the run (see `runs` below). Every key
//! is read from the run entry; `live`, `mcp` and `record_answers` fall
//! back to the script value when the entry does not carry them.
//!
//! ## Keys of both modes
//!
//! | Key | Effect |
//! |---|---|
//! | `runs` | Array of script objects. Each entry holds the keys of one run. The n-th run of the stub uses `runs[n-1]`; the last entry repeats. Without this key the script behaves as one run. |
//! | `state_file` | Path of the counter file for `runs`. The stub keeps a run counter in it: the file and its directory are created when they do not exist, the counter is read (a missing or unreadable file counts as 0), and the next value is written back after the entry is chosen. Without `state_file` the counter never grows and every run uses `runs[0]`. |
//! | `mcp` | Boolean. `false` turns the MCP handshake off. Default on when the command line carries `--mcp-config` with a server named `relay`. |
//! | `exit_code` | Whole number. Flat mode: the exit code of the process. Live mode: the exit code of a natural end (stdin closed); a step carries its own `exit_code` key. Default 0. |
//! | `live` | Boolean. `true` switches the live mode on. Default flat. |
//! | `record_answers` | Path (live mode). Every JSON-RPC answer the stub receives from the proxy rides into the file, one line per answer. The file and its directory are created when they do not exist. |
//!
//! ## Keys of flat mode
//!
//! | Key | Effect |
//! |---|---|
//! | `sleep_before_ms` | Whole number. Sleep this long before the first output. |
//! | `lines` | Array of strings. One string is one line on stdout, in order: the JSON events of the CLI protocol, already encoded by the script author. |
//! | `sleep_after_ms` | Whole number. Sleep this long after the last line. A long sleep imitates the frozen CLI of a relay call, until the proxy kills the run. |
//! | `blocks` | Array of content blocks (`{"type":"text","text":…}` or `{"type":"tool_use","name":…,"input":…}`). When it is present, the stub BUILDS the stdout lines from it — the `stream_event` sequence of one model response and the `assistant` events — and the `lines` key is ignored. |
//! | `assistant_events` | `"per_block"` (one `assistant` event per block, the shape of the real CLI) or `"per_response"` (one event with all blocks). Only read with `blocks`. Default `per_block`. |
//! | `stream_order` | `"before"` (the stream events come before the `assistant` events — the order of today) or `"after"` (the assistant events come first). Only read with `blocks`; without it the order of today applies. The `lines` key stays in its written order either way. |
//! | `tools_call` | Object `{"name": "mcp__relay__<tool>", "arguments": {…}, "after_ms": n, "jitter_ms": j}`. After the lines, the stub waits `after_ms` plus a random time up to `jitter_ms`, then sends the `tools/call` to the shim through the pipes of the handshake, and then sleeps the sleep of the run. The tools/call reproduces the second channel of the review: the proxy reads it whenever it gets to it, at a position between the stdout lines that nothing controls. |
//! | `call_between_lines` | Whole number: the index of the line after which the `tools/call` goes. The stub prints the lines up to this index, waits, sends the call, prints the rest. Without this key the call comes after all lines. The index counts the lines as they are printed — built from `blocks` or taken from `lines`. |
//!
//! ## Keys of live mode
//!
//! | Key | Effect |
//! |---|---|
//! | `init` | Object. Replaces the two fields of the `system/init` event for a scenario: `mcp_servers` and `mcp_server_errors`. Without the key the event reports one connected server `relay` (and `session_id` `stub`). |
//! | `steps` | Array of step objects, one per model response of the session. The first step runs after the first stdin line. A step with relay calls chains into the NEXT step as soon as every answer arrived (or the calls were denied) — the CLI turn continues, as the real CLI sends the tool results to the API and produces the next response. A step without relay calls writes the `result` event and ends the turn; the next step waits for the next stdin line. A line that arrives while a step of relay calls waits is read after that step: the proxy sends the corrective line only after a turn ended. Beyond the last step the last step repeats (the shape of `runs`). Without `steps` every stdin line stays unanswered — a CLI that produces nothing. |
//!
//! ## Keys of a live step
//!
//! | Key | Effect |
//! |---|---|
//! | `blocks`, `lines`, `assistant_events`, `stream_order` | As in flat mode: the stdout lines of the model response. An empty reply is a step with `blocks: []`. The response built from `blocks` carries the message id `msg_<n>` in a live step — n counts the steps of the run from 1, across turns — so the chained responses of one turn stay distinct, like the real CLI's; flat mode builds `msg_1`, and a `lines` step carries the ids its lines already hold. |
//! | `tools_calls` | Array of `{"name": "read", "arguments": {…}}`. After the response, the stub sends one `tools/call` per entry on the shim pipes and waits for the JSON-RPC answer of its id (the handshake used the ids 0 and 1; the calls count from 2). |
//! | `calls_before_assistant_events` | Boolean. `true` dispatches the `tools_calls` of the step after the last `stream_event` line and before the first `assistant` event — the order the real CLI 2.1.345 writes (the local check of 2026-12-17: the call lands at the `content_block_stop` of its block, about 4 ms before `message_stop`, and the `assistant` events follow). The requests go out without waiting; the answers are read after the echoes of the response, then recorded and echoed. Default `false`: the calls go out after all lines. Only read with `tools_calls`. |
//! | `pause_after_line_ms` | Object `{"index": n, "ms": ms}`. A pause of `ms` milliseconds after the stdout line with the index `n` — the index counts the lines as they are printed, built from `blocks` or taken from `lines`. Stands for a slow writer between two lines of the response. |
//! | `hold_calls_until` | Path (step level). The stub waits until the file exists — a poll every 10 ms — before it dispatches the `tools_calls` of the step, at the dispatch point the step chose (with `calls_before_assistant_events` before the echoes, else after all lines). A test controls the moment of the dispatch with it: the caller's results can be stored before the CLI asks for them, the order under which a proxy that stops reading while it writes wedges the relay channel (the finding of the phase-2 review). |
//! | `parallel` | Boolean. `true` sends every call before it reads the first answer. The default dispatches one call at a time: send, read the answer, send the next. |
//! | `identical` | Boolean. `true` sends the first entry of `tools_calls` a second time. The response then carries two identical relay blocks, and the results can swap — the known limit of the plan for identical calls. |
//! | `denied` | Boolean. `true`: the stub sends NO `tools/call`. It writes one `user` event with an `is_error` `tool_result` per relay call of the response — a denial by the CLI. |
//! | `compact_boundary` | Boolean. `true` writes the `system` event with the subtype `compact_boundary` before the response. |
//! | `sleep_ms` | Whole number. Sleep this long before the response. |
//! | `hang` | Boolean. `true`: the stub stops reading and sleeps — a CLI that is frozen, until the proxy ends the turn (SIGINT) or the session (SIGKILL). |
//! | `exit_code` | Whole number. The stub exits with this code before the step answers anything — a CLI that dies. With `limit_notice` the exit happens AFTER the three lines of the notice instead (the shape of a CLI that ends its run at the failed turn); without it, before the step answers. The run-level `exit_code` is the code of a natural end. |
//! | `captured_cli_order` | Boolean. `true` builds the response of the step in the order of the RAW CAPTURES of CLI 2.1.345 (the review of 2026-12-17): after `message_start`, per content block the `content_block_start`, the delta, the `assistant` echo of THAT block, then its `content_block_stop`; `message_delta` and `message_stop` after the last stop; the `rate_limit_event` with the status `allowed` that the real CLI writes after every response. The `tools_calls` of the step are dispatched ONE CALL AT A TIME: the first call goes out at the `content_block_stop` of its block, the next one only after the answer of the one before was read and echoed as a `user` event — the answers are read after the `message_stop`, as the capture reads them. A `thinking` block is written with its `thinking_delta` and carries a signature in its echo. Only read with `blocks`; `identical`, `parallel` and `denied` do not apply here (the captured dispatch is sequential and never denies); `pause_after_line_ms` and `hold_calls_until` keep their meanings (the gate holds the FIRST dispatch). |
//! | `limit_notice` | String. The text of the synthetic limit notice of an exhausted subscription. The step writes the three lines of the capture of 2026-12-17 (CLI 2.1.345) in order — the `rate_limit_event` with `rate_limit_info.status` `rejected` and a future `resetsAt`, the notice as an `assistant` event with `is_api_error_message: true` and the 429 error fields, and the `result` event with `is_error: true`, `terminal_reason: "api_error"` and `subtype: "success"` — and then STAYS ALIVE on its open stdin, as the real CLI of a live session does (it exits only when stdin ends); the proxy ends the process at the `result` event of the failed turn. A step that also carries `exit_code` ends the run with that code after the lines instead — the flat shape. |
//! | `api_error_notice` | String. The text of the synthetic notice of an API error that is NO limit (a 500, say). The step writes two lines in the order of the capture: the notice as an `assistant` event with `is_api_error_message: true` and `api_error_status` 500 (no rate-limit fields, no limit wording), and the `result` event with `is_error: true` and `terminal_reason: "api_error"`. The step stays alive afterwards, like `limit_notice_stays_alive`: the real CLI of a live session does not exit on its own after the failed turn. |
//! | `user_result_echo` | Boolean, default `true`. After every answer of the shim, the stub writes the `user` event with the tool results that it received (the echo of the delivery, as the real CLI does). `false` turns the echo off. |
//!
//! # The MCP handshake
//!
//! Like the real CLI, the stub starts the MCP server that `--mcp-config`
//! names. It parses the command line, starts the server `relay` (its
//! `command` and `args`) as a child with pipes for stdin and stdout and an
//! inherited stderr, sends `initialize` and reads the answer, sends
//! `notifications/initialized`, sends `tools/list` and reads the answer.
//! All of this happens before the stub prints its first line. The child
//! rides with the run: the stub kills it before it exits, and a stub that
//! the proxy kills leaves the end of the child's stdin behind — the shim
//! ends at the first of its two ends. After the handshake, the stdout of
//! the shim moves to a reader thread of its own: the thread drains every
//! answer into an unbounded queue, so the main thread can block writing a
//! big call without stopping the drain — a reader on the main thread let
//! the shim's big answer fill its pipe against the stub's blocked call
//! write until both sides stood still (the wedge of the review, round
//! 2026-12-17).
//!
//! The `runs` key exists for the fallback scenarios of the live tests: one
//! test runs the stub several times, and the runs must answer differently —
//! the session that fell back, then the fresh session that serves the
//! request (or the flat run that does).
//!
//! Example — the live script of a session over one relay call:
//!
//! ```json
//! {
//!   "live": true,
//!   "steps": [
//!     { "blocks": [{"type":"tool_use","name":"mcp__relay__read","input":{"path":"a"}}],
//!       "tools_calls": [{"name":"read","arguments":{"path":"a"}}] },
//!     { "blocks": [{"type":"text","text":"the answer"}] }
//!   ]
//! }
//! ```
//!
//! The scenarios of flat mode: one `assistant` event with a relay call and
//! then a long `sleep_after_ms`; a final answer (`assistant` and `result`
//! lines, exit code 0); a `rate_limit_event` with `exit_code` 1; limit
//! wording on stdout with `exit_code` 1; and `exit_code` 1 without output.

use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::exit;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

fn main() {
    // The proxy reads the CLI line by line; an unwritten line is invisible
    // to it. The script is therefore required test tooling: a missing or
    // unreadable script is a test setup error and exits with a distinct
    // code, on stderr, before any output.
    let script_path = match env::var("STUB_SCRIPT") {
        Ok(path) => path,
        Err(_) => {
            eprintln!("stub-claude: STUB_SCRIPT is not set");
            exit(2);
        }
    };
    let script_text = match fs::read_to_string(&script_path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("stub-claude: cannot read {script_path}: {error}");
            exit(2);
        }
    };
    let script: Value = match serde_json::from_str(&script_text) {
        Ok(script) => script,
        Err(error) => {
            eprintln!("stub-claude: {script_path} is not valid JSON: {error}");
            exit(2);
        }
    };

    // Consecutive runs: the fallback scenarios run the stub several times,
    // and the runs answer differently. The run decides the mode, so it is
    // selected before stdin is read: a live run must not drain stdin (the
    // proxy keeps it open across the turns of the session).
    let run = select_run(&script);

    // The MCP handshake, like the real CLI at init: the shim of the proxy
    // is started and greeted before the first line of the run goes out.
    // No relay server on the command line is the normal no-tools case and
    // stays silent — the stub must not write the stderr of a run full of
    // warnings, or the failure evidence of the proxy changes.
    let mut relay: Option<RelayLink> = None;
    if mcp_enabled(&script, run) {
        match start_relay_server() {
            Ok(Some(link)) => relay = Some(link),
            Ok(None) => {}
            Err(error) => {
                eprintln!("stub-claude: the MCP handshake failed: {error}");
            }
        }
    }

    if mode_is_live(&script, run) {
        run_live(run, &mut relay);
    }

    // FLAT MODE. The proxy of flat mode writes one line and closes stdin;
    // the stub reads to the end, like the real CLI in `--input-format
    // stream-json` with a closed stdin.
    let mut stdin = Vec::new();
    if io::stdin().read_to_end(&mut stdin).is_err() {
        eprintln!("stub-claude: cannot read stdin");
        exit(2);
    }

    if let Some(ms) = whole_number(run, "sleep_before_ms") {
        thread::sleep(Duration::from_millis(ms));
    }

    // The init event of a run that started the relay server, as the real
    // CLI writes it before any response (the plan: "The first event of
    // the CLI is `system` with the subtype `init`"): the server `relay`
    // connected. The proxy reads this line for its system/init check (D3)
    // on a run with relay tools — without the line, the check would fail
    // every tools run whose script carries no init of its own. A run
    // without a relay server (no `--mcp-config` with one, or `mcp:
    // false`) writes no init here, like the real CLI reports no server —
    // a script that needs a report carries its init line in `lines`.
    if relay.is_some()
        && !emit(
            &json!({
                "type": "system",
                "subtype": "init",
                "session_id": "stub",
                "mcp_servers": [{ "name": "relay", "status": "connected" }],
            })
            .to_string(),
        )
    {
        // The reader is gone (the proxy killed the run): end like the
        // real CLI would, without a report.
        kill_relay(&mut relay);
        exit(0);
    }

    // The lines of the run: taken from `lines`, or built from `blocks`
    // (the model response the script describes, with the granularity and
    // the order that the review's race needs). Flat mode builds one
    // response with the id `msg_1`, as before.
    let (lines, _assistant_at) = lines_of(run, "msg_1");
    if !print_lines_and_call(&lines, run, &mut relay) {
        // The reader is gone (the proxy killed the run): end like the
        // real CLI would, without a report.
        kill_relay(&mut relay);
        exit(0);
    }

    if let Some(ms) = whole_number(run, "sleep_after_ms") {
        thread::sleep(Duration::from_millis(ms));
    }

    kill_relay(&mut relay);
    exit(whole_number(run, "exit_code").unwrap_or(0) as i32);
}

// ---------- live mode (2.6.1) ----------

/// Run the live protocol: the `system/init` event, then one step per model
/// response, one user line per request turn. Never returns: every end of
/// the run exits here.
///
/// * `run` - the script of this run.
/// * `relay` - the pipe to the shim, when the handshake ran.
fn run_live(run: &Value, relay: &mut Option<RelayLink>) -> ! {
    // The init event rides after the handshake and before the first stdin
    // line, as the real CLI reports its MCP servers at init.
    if !emit(&init_event(run)) {
        kill_relay(relay);
        exit(0);
    }
    let steps: Vec<Value> = run
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let record = run
        .get("record_answers")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut step_index: usize = 0;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut line = String::new();
    'requests: loop {
        // One user line per request turn. The end of stdin (the proxy
        // closed or broke the pipe) ends the run like the death of the
        // session does.
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) | Err(_) => break 'requests,
            Ok(_) => {}
        }
        // The steps of one CLI turn: a step with relay calls chains into
        // the next step the moment its answers arrived; a step without
        // relay calls writes the `result` event and the turn ends.
        'turn: loop {
            // Beyond the last step, the last step repeats — the shape of
            // `runs`. Without steps at all the stub stays silent: a CLI
            // that produces nothing, until the proxy ends the turn.
            let Some(step) = steps.get(step_index).or_else(|| steps.last()) else {
                break 'turn;
            };
            step_index += 1;
            // A CLI that dies: the exit comes before any output of the
            // step. The proxy classifies the death from the empty pipes.
            if let Some(code) = whole_number(step, "exit_code") {
                kill_relay(relay);
                exit(code as i32);
            }
            // An exhausted subscription: the CLI answers the turn with the
            // synthetic limit notice, and — with stdin open, as in a live
            // session — STAYS ALIVE after the failed turn: the real CLI
            // exits only when stdin ends (the capture of 2026-12-17). The
            // proxy ends the process at the `result` event of the failed
            // turn. A step that carries `exit_code` ends the run with that
            // code after the lines instead — the shape of a CLI that ends
            // its run at the failed turn (the flat runner's evidence).
            if let Some(text) = step.get("limit_notice").and_then(Value::as_str) {
                for line in limit_notice_lines(text, step_index) {
                    if !emit(&line) {
                        // The reader is gone (the proxy killed the run):
                        // end like the real CLI would, without a report.
                        kill_relay(relay);
                        exit(0);
                    }
                }
                match whole_number(step, "exit_code") {
                    Some(code) => {
                        kill_relay(relay);
                        exit(code as i32);
                    }
                    None => break 'turn,
                }
            }
            // An API error that is no limit (a 500, say): the notice as an
            // `assistant` event and the error `result` of the failed turn,
            // then the CLI stays alive on its open stdin, as the real CLI
            // of a live session does.
            if let Some(text) = step.get("api_error_notice").and_then(Value::as_str) {
                for line in api_error_notice_lines(text, step_index) {
                    if !emit(&line) {
                        kill_relay(relay);
                        exit(0);
                    }
                }
                break 'turn;
            }
            // A CLI that is frozen: no line, no end. The proxy ends the
            // turn with SIGINT, or the session with SIGKILL.
            if step.get("hang").and_then(Value::as_bool).unwrap_or(false) {
                loop {
                    thread::sleep(Duration::from_secs(3600));
                }
            }
            if step
                .get("compact_boundary")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && !emit(&compact_line())
            {
                kill_relay(relay);
                exit(0);
            }
            if let Some(ms) = whole_number(step, "sleep_ms") {
                thread::sleep(Duration::from_millis(ms));
            }
            let response_id = format!("msg_{step_index}");
            // The captured order of the raw CLI: the per-block echo order
            // and the one-at-a-time dispatch at the block stops. The step
            // carries its own result event when the turn ends (no relay
            // calls), so nothing of the default mechanics runs after it.
            if step
                .get("captured_cli_order")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                match run_captured_step(step, &response_id, relay, record.as_deref()) {
                    // The reader is gone (the proxy killed the run): end
                    // like the real CLI would, without a report.
                    None => {
                        kill_relay(relay);
                        exit(0);
                    }
                    // The turn continues with the next step: the answers
                    // of the calls arrived, the CLI sends the results to
                    // the API and produces the next response.
                    Some(true) => continue 'turn,
                    // No relay calls: the result event ended the turn; the
                    // next step waits for the next stdin line.
                    Some(false) => break 'turn,
                }
            }
            let (response, assistant_at) = lines_of(step, &response_id);
            // The relay calls of the response, in block order: the echo
            // and the denial name the `tool_use` ids of these blocks.
            let relay_ids = relay_ids_of(&response);
            let denied = step.get("denied").and_then(Value::as_bool).unwrap_or(false);
            let calls = step.get("tools_calls").and_then(Value::as_array);
            // `calls_before_assistant_events` dispatches the calls of the
            // step between the stream events and the assistant echoes —
            // the second-channel position of the review (the call lands
            // wherever the proxy reads it). The exact order of the real
            // CLI — the echo of a block before its stop, the call at the
            // stop of its block — is the `captured_cli_order` key.
            let before_assistant = step
                .get("calls_before_assistant_events")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut dispatched: Option<Vec<(Value, Value)>> = None;
            for (index, response_line) in response[..assistant_at].iter().enumerate() {
                if !emit(response_line) {
                    kill_relay(relay);
                    exit(0);
                }
                pause_after_line(step, index);
            }
            if before_assistant
                && !denied
                && let Some(calls) = calls
            {
                // The gate of the step (`hold_calls_until`): the dispatch
                // waits until the file exists, a poll every 10 ms — the
                // stub answers nothing meanwhile. A test opens the gate
                // after the proxy stored the results of the caller, so the
                // calls go out against a full result buffer.
                if let Some(path) = step.get("hold_calls_until").and_then(Value::as_str) {
                    while !Path::new(path).exists() {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                let Some(link) = relay.as_mut() else {
                    eprintln!("stub-claude: tools_calls need the shim, which did not start");
                    // The step ends here, as it does for a dispatch after
                    // all lines.
                    continue 'turn;
                };
                dispatched = Some(send_calls(step, calls, link));
            }
            for (offset, response_line) in response[assistant_at..].iter().enumerate() {
                if !emit(response_line) {
                    kill_relay(relay);
                    exit(0);
                }
                pause_after_line(step, assistant_at + offset);
            }
            if let Some(requests) = dispatched {
                // The calls went out before the echoes; the answers are
                // read now, after the response is fully written.
                if let Some(link) = relay.as_mut() {
                    await_answers(step, &requests, link, &relay_ids, record.as_deref());
                }
                continue 'turn;
            }
            if denied {
                // The CLI denies every relay call: no tools/call, one
                // `user` event with an is_error result per call. The turn
                // continues with the next step, as the real CLI sends the
                // error result to the API and produces the next response.
                if !emit(&denial_event(&relay_ids)) {
                    kill_relay(relay);
                    exit(0);
                }
                continue 'turn;
            }
            if let Some(calls) = calls {
                dispatch_calls_of(step, Some(calls), relay, &relay_ids, record.as_deref());
                continue 'turn;
            }
            // No relay calls: the result event ends the CLI turn, as the
            // real CLI writes it after the last model response.
            if !emit(&result_event()) {
                kill_relay(relay);
                exit(0);
            }
            break 'turn;
        }
    }
    kill_relay(relay);
    exit(whole_number(run, "exit_code").unwrap_or(0) as i32);
}

/// The `system/init` event of the live mode: one connected server `relay`,
/// or the two fields the `init` key of the scenario replaces.
///
/// * `run` - the script of this run.
fn init_event(run: &Value) -> String {
    let mut event = json!({
        "type": "system",
        "subtype": "init",
        "session_id": "stub",
        "mcp_servers": [{ "name": "relay", "status": "connected" }],
    });
    if let Some(overrides) = run.get("init").and_then(Value::as_object) {
        if let Some(servers) = overrides.get("mcp_servers") {
            event["mcp_servers"] = servers.clone();
        }
        if let Some(errors) = overrides.get("mcp_server_errors") {
            event["mcp_server_errors"] = errors.clone();
        }
    }
    event.to_string()
}

/// The `system` event that says the CLI compacted its history.
fn compact_line() -> String {
    json!({ "type": "system", "subtype": "compact_boundary" }).to_string()
}

/// The `result` event after a response without relay calls, as the real
/// CLI writes it at the end of a CLI turn.
fn result_event() -> String {
    json!({"type": "result", "subtype": "success", "total_cost_usd": 0.0}).to_string()
}

/// The `rate_limit_event` with the status `allowed` that the real CLI
/// 2.1.345 writes after EVERY response (the raw captures of 2026-12-17).
/// The reset lies in the future, so the event arms nothing and carries a
/// usable `resetsAt` for the quota record.
fn allowed_rate_limit_line() -> String {
    let resets_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() + 1800)
        .unwrap_or(0);
    json!({
        "type": "rate_limit_event",
        "rate_limit_info": {
            "status": "allowed",
            "resetsAt": resets_at,
            "rateLimitType": "five_hour",
        },
        "session_id": "stub",
    })
    .to_string()
}

/// The two stdout lines of an API error that is NO limit (a 500, say), in
/// the order of the capture of 2026-12-17: the synthetic notice as an
/// `assistant` event that is no model answer (`is_api_error_message`)
/// with `api_error_status` 500 — no rate-limit fields, no limit wording,
/// so the failure classification cannot mistake it for a 429 — and the
/// `result` event of the failed turn (`is_error` with `terminal_reason`
/// `api_error`, the `subtype` staying `success`).
///
/// * `text` - the text of the notice (the `api_error_notice` key).
/// * `step_index` - the number of the step of the run, for the message id.
fn api_error_notice_lines(text: &str, step_index: usize) -> Vec<String> {
    vec![
        json!({
            "type": "assistant",
            "message": {
                "id": format!("msg_{step_index}"),
                "model": "<synthetic>",
                "role": "assistant",
                "stop_reason": "stop_sequence",
                "type": "message",
                "usage": {},
                "content": [{ "type": "text", "text": text }],
            },
            "error": "api_error",
            "is_api_error_message": true,
            "api_error_status": 500,
        })
        .to_string(),
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "terminal_reason": "api_error",
            "api_error_status": 500,
            "result": text,
        })
        .to_string(),
    ]
}

/// The three stdout lines of an exhausted subscription, in the order of
/// the capture of 2026-12-17 (CLI 2.1.345): the `rate_limit_event` of the
/// rejected request, the synthetic notice as an `assistant` event that is
/// no model answer (`is_api_error_message`), and the `result` event of
/// the failed turn — `is_error` with `terminal_reason` `api_error`, but
/// the `subtype` stays `success`. The caller of the step stays alive
/// after the lines, as the real CLI of a live session does with its open
/// stdin; a step that carries `exit_code` ends the run with that code
/// after the lines instead.
///
/// * `text` - the text of the notice (the `limit_notice` key).
/// * `step_index` - the number of the step of the run, for the message id.
fn limit_notice_lines(text: &str, step_index: usize) -> Vec<String> {
    // The reset of the 5-hour window lies in the future, so the quota
    // record of the proxy holds a `retry-after` for the 429.
    let resets_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() + 1800)
        .unwrap_or(0);
    let usage = json!({
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
    });
    vec![
        json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "rejected",
                "resetsAt": resets_at,
                "rateLimitType": "five_hour",
                "overageStatus": "rejected",
                "overageDisabledReason": "org_level_disabled_until",
                "isUsingOverage": false,
            },
            "session_id": "stub",
        })
        .to_string(),
        json!({
            "type": "assistant",
            "message": {
                "id": format!("msg_{step_index}"),
                "model": "<synthetic>",
                "role": "assistant",
                "stop_reason": "stop_sequence",
                "type": "message",
                "usage": usage,
                "content": [{ "type": "text", "text": text }],
            },
            "error": "rate_limit",
            "is_api_error_message": true,
            "api_error_status": 429,
            "api_error": "usage_limit_reached",
            "api_error_type": "rate_limit_error",
            "api_error_origin": "first_party",
        })
        .to_string(),
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "terminal_reason": "api_error",
            "api_error_status": 429,
            "api_error_type": "rate_limit_error",
            "api_error": "usage_limit_reached",
            "total_cost_usd": 0,
            "usage": usage,
            "result": text,
        })
        .to_string(),
    ]
}

/// The relay `tool_use` ids of one response, in block order: the
/// `tool_use` blocks whose name carries the relay prefix, read from the
/// `assistant` events of the response. The echo of a delivery and the
/// denial name these ids — the tracker of the proxy matches the
/// `tool_result`s of a `user` event against them.
///
/// * `lines` - the stdout lines of the response.
fn relay_ids_of(lines: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    for line in lines {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = value
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for block in content {
            let is_relay = block.get("type").and_then(Value::as_str) == Some("tool_use")
                && block
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.starts_with("mcp__relay__"));
            if is_relay && let Some(id) = block.get("id").and_then(Value::as_str) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

/// The `user` event of a denial: one `tool_result` with `is_error` per
/// relay call of the response, in one event — the shape the tracker reads
/// the denied ids from.
///
/// * `relay_ids` - the relay `tool_use` ids of the response.
fn denial_event(relay_ids: &[String]) -> String {
    let results: Vec<Value> = relay_ids
        .iter()
        .map(|id| {
            json!({
                "type": "tool_result",
                "tool_use_id": id,
                "content": "the call needs approval and was denied",
                "is_error": true,
            })
        })
        .collect();
    json!({
        "type": "user",
        "message": { "role": "user", "content": results },
    })
    .to_string()
}

/// The `user` event of the echo of a delivery: after the proxy answered a
/// `tools/call`, the CLI records the result it received as a `tool_result`
/// for the `tool_use` id of the block that made the call.
///
/// * `relay_id` - the id of the relay block the call belongs to.
/// * `answer` - the JSON-RPC answer line the proxy wrote.
fn echo_event(relay_id: &str, answer: &str) -> String {
    // The content rides through as the CLI received it: the `content` of
    // the MCP result, whatever blocks it holds.
    let content = serde_json::from_str::<Value>(answer)
        .ok()
        .and_then(|value| value.get("result").cloned())
        .and_then(|result| result.get("content").cloned())
        .unwrap_or_else(|| json!(""));
    json!({
        "type": "user",
        "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": relay_id, "content": content }
        ]},
    })
    .to_string()
}

/// The dispatch of the `tools_calls` of one live step: the gate of
/// `hold_calls_until` waits for the file, a shim that did not start is
/// the warning of the flat path, and `dispatch_calls` sends the calls in
/// the step's order. Returns false when the step must end here (the shim
/// is missing and the calls can never go out): the caller continues with
/// the next step, as the original code did. A step without `tools_calls`
/// returns true and dispatches nothing.
///
/// * `step` - the step of the script, for `hold_calls_until`, `parallel`,
///   `identical` and `user_result_echo`.
/// * `calls` - the `tools_calls` entries of the step, when it has any.
/// * `relay` - the pipe to the shim, when the handshake ran.
/// * `relay_ids` - the relay ids of the response, in block order: the
///   n-th call belongs to the n-th block.
/// * `record` - the path of the answers file, when the script asked for it.
fn dispatch_calls_of(
    step: &Value,
    calls: Option<&Vec<Value>>,
    relay: &mut Option<RelayLink>,
    relay_ids: &[String],
    record: Option<&str>,
) -> bool {
    let Some(calls) = calls else {
        return true;
    };
    // The gate of the step (`hold_calls_until`): the dispatch waits until
    // the file exists, a poll every 10 ms — the stub answers nothing
    // meanwhile. A test opens the gate after the proxy stored the results
    // of the caller, so the calls go out against a full result buffer.
    if let Some(path) = step.get("hold_calls_until").and_then(Value::as_str) {
        while !Path::new(path).exists() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    let Some(link) = relay.as_mut() else {
        eprintln!("stub-claude: tools_calls need the shim, which did not start");
        return false;
    };
    dispatch_calls(step, calls, link, relay_ids, record);
    true
}

/// The pause that the step's `pause_after_line_ms` asks for after the
/// line `index`: `ms` milliseconds of silence on stdout, a slow writer
/// between two lines of the response. The index counts the lines as they
/// are printed — built from `blocks` or taken from `lines`.
///
/// * `step` - the live step of the script.
/// * `index` - the index of the line that was just printed.
fn pause_after_line(step: &Value, index: usize) {
    let Some(spec) = step.get("pause_after_line_ms").and_then(Value::as_object) else {
        return;
    };
    if spec.get("index").and_then(Value::as_u64) != Some(index as u64) {
        return;
    }
    if let Some(ms) = spec.get("ms").and_then(Value::as_u64) {
        thread::sleep(Duration::from_millis(ms));
    }
}

/// The JSON-RPC requests of one step's `tools_calls`: `identical` sends
/// the first call a second time, and the ids count from 2 (the handshake
/// used 0 and 1). The id tells the answers apart.
///
/// * `step` - the step of the script, for `identical`.
/// * `calls` - the `tools_calls` entries of the step.
fn build_requests(step: &Value, calls: &[Value]) -> Vec<(Value, Value)> {
    let mut dispatched: Vec<&Value> = calls.iter().collect();
    if step
        .get("identical")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && let Some(first) = dispatched.first()
    {
        let first = *first;
        dispatched.push(first);
    }
    let mut next_id: u64 = 2;
    dispatched
        .iter()
        .map(|call| {
            let id = json!(next_id);
            next_id += 1;
            let request = json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {
                    "name": call.get("name"),
                    "arguments": call.get("arguments").cloned().unwrap_or_else(|| json!({})),
                }
            });
            (id, request)
        })
        .collect()
}

/// Record one answer (the `record_answers` file) and write the echo event
/// of its relay id. Returns false when the reader is gone or the step
/// turned the echo off with a lost reader — the caller stops reading.
///
/// * `step` - the step of the script, for `user_result_echo`.
/// * `relay_ids` - the relay ids of the response, in block order: the
///   n-th answer belongs to the n-th block.
/// * `index` - the position of the answer in the dispatch order.
/// * `record` - the path of the answers file, when the script asked for it.
/// * `answer` - the JSON-RPC answer line the proxy wrote.
fn record_and_echo(
    step: &Value,
    relay_ids: &[String],
    index: usize,
    record: Option<&str>,
    answer: &str,
) -> bool {
    if let Some(path) = record {
        append_line(path, answer);
    }
    let echo = step
        .get("user_result_echo")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if echo
        && let Some(relay_id) = relay_ids.get(index)
        && !emit(&echo_event(relay_id, answer))
    {
        // The reader is gone: the rest of the step serves no purpose.
        return false;
    }
    true
}

/// Send the `tools_calls` of one step on the shim, without reading an
/// answer: every request is written before the first echo line of the
/// response goes out — the calls are in flight while the stub writes the
/// `assistant` events, as the real CLI's call is in flight while it
/// writes its echoes. `await_answers` reads them.
///
/// * `step` - the step of the script, for `identical`.
/// * `calls` - the `tools_calls` entries of the step.
/// * `link` - the pipe to the shim.
///
/// Returns the requests with their JSON-RPC ids, in dispatch order.
fn send_calls(step: &Value, calls: &[Value], link: &mut RelayLink) -> Vec<(Value, Value)> {
    let requests = build_requests(step, calls);
    for (_, request) in &requests {
        write_request(link, request);
    }
    requests
}

/// Read the answers of requests that `send_calls` put in flight, record
/// them and write the echo events. The answers can arrive in any order,
/// so the lines that belong to another id wait in `pending` until their
/// id is read.
///
/// * `step` - the step of the script, for `user_result_echo`.
/// * `requests` - the requests with their ids, in dispatch order.
/// * `link` - the pipe to the shim.
/// * `relay_ids` - the relay ids of the response, in block order: the
///   n-th call belongs to the n-th block.
/// * `record` - the path of the answers file, when the script asked for it.
fn await_answers(
    step: &Value,
    requests: &[(Value, Value)],
    link: &mut RelayLink,
    relay_ids: &[String],
    record: Option<&str>,
) {
    let mut pending: Vec<String> = Vec::new();
    for (index, (id, _)) in requests.iter().enumerate() {
        let answer = take_answer(&mut pending, &mut link.answers, id);
        let Some(answer) = answer else {
            // The shim or the proxy is gone: nothing left to wait for.
            return;
        };
        if !record_and_echo(step, relay_ids, index, record, &answer) {
            return;
        }
    }
}

/// Send the `tools_calls` of one step and wait for the answers: parallel
/// sends every request before the first answer is read, the default one
/// call at a time. After every answer the stub records it (the
/// `record_answers` file) and writes the echo event, unless the step
/// turned the echo off.
///
/// * `step` - the step of the script, for `parallel`, `identical` and
///   `user_result_echo`.
/// * `calls` - the `tools_calls` entries of the step.
/// * `link` - the pipe to the shim.
/// * `relay_ids` - the relay ids of the response, in block order: the
///   n-th call belongs to the n-th block.
/// * `record` - the path of the answers file, when the script asked for it.
fn dispatch_calls(
    step: &Value,
    calls: &[Value],
    link: &mut RelayLink,
    relay_ids: &[String],
    record: Option<&str>,
) {
    let parallel = step
        .get("parallel")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let requests = build_requests(step, calls);
    if parallel {
        for (_, request) in &requests {
            write_request(link, request);
        }
    }
    // The answers can arrive in any order under parallel dispatch, so the
    // lines that belong to another id wait in `pending` until their id is
    // read.
    let mut pending: Vec<String> = Vec::new();
    for (index, (id, request)) in requests.iter().enumerate() {
        if !parallel {
            write_request(link, request);
        }
        let answer = take_answer(&mut pending, &mut link.answers, id);
        let Some(answer) = answer else {
            // The shim or the proxy is gone: nothing left to wait for.
            return;
        };
        if !record_and_echo(step, relay_ids, index, record, &answer) {
            return;
        }
    }
}

/// Write one JSON-RPC request to the shim. A write error is ignored: the
/// shim is gone, and the run continues like the flat `tools_call` does.
///
/// * `link` - the pipe to the shim.
/// * `request` - the request line to write.
fn write_request(link: &mut RelayLink, request: &Value) {
    if let Some(stdin) = link.child.stdin.as_mut()
        && stdin
            .write_all(format!("{request}\n").as_bytes())
            .and_then(|_| stdin.flush())
            .is_err()
    {
        // The shim is gone; nothing to report — the run continues.
    }
}

/// Read the answer of one request from the queue of the link: the
/// JSON-RPC answer of the proxy carries the id of the request. Lines that
/// belong to another id (parallel dispatch answers in no order) wait in
/// `pending`. The reader thread of the link keeps draining the shim's
/// stdout into the queue whatever the main thread does, so this read
/// cannot wedge the pipes against the main thread's own writes.
///
/// * `pending` - the answers read so far that belong to a later id.
/// * `answers` - the queue the reader thread of the link fills.
/// * `id` - the id of the request to wait for.
///
/// Returns the answer line without its newline, or `None` when the shim
/// ended before the answer (the queue's sender is gone).
fn take_answer(
    pending: &mut Vec<String>,
    answers: &mut std::sync::mpsc::Receiver<String>,
    id: &Value,
) -> Option<String> {
    // An earlier read may have passed over the answer already.
    if let Some(position) = pending.iter().position(|line| line_has_id(line, id)) {
        return Some(pending.remove(position));
    }
    loop {
        match answers.recv() {
            // The queue's sender is gone: the shim's stdout ended (the
            // shim is gone), and nothing is left to wait for.
            Err(_) => return None,
            Ok(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                if line_has_id(&line, id) {
                    return Some(line);
                }
                // The answer of another call of the same step: it waits
                // for its own read.
                pending.push(line);
            }
        }
    }
}

/// True when the line is a JSON-RPC message with the id.
///
/// * `line` - one line of the channel, without the newline.
/// * `id` - the id to match.
fn line_has_id(line: &str, id: &Value) -> bool {
    serde_json::from_str::<Value>(line)
        .map(|value| value.get("id") == Some(id))
        .unwrap_or(false)
}

/// Append one line to the answers file: the record of what the stub
/// received, for the assertions of the tests. The file and its directory
/// are created when they do not exist; a file that cannot be written is
/// ignored, because a lost record must not break the run it records.
///
/// * `path` - the value of the `record_answers` key.
/// * `line` - the answer line to append.
fn append_line(path: &str, line: &str) {
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

/// Write one line on stdout and flush it: the proxy reads line by line,
/// an unwritten line is invisible to it. `false` when the reader is gone
/// (the proxy killed the run): the caller ends like the real CLI would.
///
/// * `line` - the line to write, without the newline.
fn emit(line: &str) -> bool {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    if writeln!(out, "{line}").is_err() || out.flush().is_err() {
        return false;
    }
    true
}

// ---------- flat mode ----------

/// The stdout lines of the run: the `lines` key as it is, or — when the
/// script carries `blocks` — the built model response of those blocks:
/// the `stream_event` sequence (`message_start`, the `content_block_*`
/// events of every block, `message_stop`) and the `assistant` events, in
/// the order of `stream_order`, with the granularity of
/// `assistant_events`. A live step reuses the same builder for its
/// response.
///
/// Returns the lines and the index of the first `assistant` event among
/// them — the dispatch point of `calls_before_assistant_events` (the
/// calls go out after the last `stream_event` line and before the first
/// `assistant` event). For a `lines` script there is no built assistant
/// group, so the index is the length: the dispatch point is after all
/// lines.
///
/// * `run` - the script of this run (or one live step).
/// * `message_id` - the `message.id` the built events carry. A live step
///   passes its own number (`msg_<n>`, n from 1 across the run), so the
///   chained responses of one turn stay distinct like the real CLI's;
///   flat mode passes `msg_1` as before.
fn lines_of(run: &Value, message_id: &str) -> (Vec<String>, usize) {
    let Some(blocks) = run.get("blocks").and_then(Value::as_array) else {
        let lines: Vec<String> = run
            .get("lines")
            .and_then(Value::as_array)
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let len = lines.len();
        return (lines, len);
    };

    // One message id for the whole model response; the usage that every
    // event of the response holds.
    let id = message_id;
    let usage = json!({
        "input_tokens": 10, "output_tokens": 5,
        "cache_read_input_tokens": 100, "cache_creation_input_tokens": 200,
    });
    // The blocks as the real CLI writes them: a `tool_use` block carries
    // its id, named by its position (`toolu_<index>`) when the script gave
    // none. The id rides in the stream events AND in the assistant events
    // alike — the relay matching of the proxy reads the id of the
    // assistant event's block, and the denial and echo name it too.
    let resolved: Vec<Value> = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let mut with_id = block.clone();
            if with_id.get("type").and_then(Value::as_str) == Some("tool_use")
                && with_id.get("id").is_none()
            {
                with_id["id"] = json!(format!("toolu_{index}"));
            }
            with_id
        })
        .collect();
    let assistant_message = |content: Vec<Value>| {
        json!({
            "type": "assistant",
            "message": {
                "id": id, "type": "message", "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": content, "stop_reason": Value::Null,
                "usage": usage,
            }
        })
        .to_string()
    };

    // The `stream_event` sequence of the response.
    let mut stream = vec![
        json!({
            "type": "stream_event",
            "event": {"type": "message_start", "message": {"id": id, "usage": usage}},
        })
        .to_string(),
    ];
    for (index, block) in resolved.iter().enumerate() {
        stream.push(
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_start", "index": index, "content_block": start_block(index, block)},
            })
            .to_string(),
        );
        stream.push(
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_delta", "index": index, "delta": delta_of(block)},
            })
            .to_string(),
        );
        stream.push(
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_stop", "index": index},
            })
            .to_string(),
        );
    }
    stream.push(json!({"type": "stream_event", "event": {"type": "message_stop"}}).to_string());

    // The `assistant` events, at the granularity of the script.
    let mut assistant = Vec::new();
    match run.get("assistant_events").and_then(Value::as_str) {
        // One event with all blocks.
        Some("per_response") => assistant.push(assistant_message(resolved.clone())),
        // One event per block, all with the same message id — the shape
        // the real CLI writes.
        _ => {
            for block in &resolved {
                assistant.push(assistant_message(vec![block.clone()]));
            }
        }
    }

    // The order of the two groups. "after" puts the assistant events
    // first; the default (and "before") is the order of today. The index
    // of the first assistant event is the dispatch point of
    // `calls_before_assistant_events`.
    let mut lines = Vec::with_capacity(stream.len() + assistant.len());
    let assistant_at;
    if run.get("stream_order").and_then(Value::as_str) == Some("after") {
        assistant_at = 0;
        lines.extend(assistant);
        lines.extend(stream);
    } else {
        assistant_at = stream.len();
        lines.extend(stream);
        lines.extend(assistant);
    }
    (lines, assistant_at)
}

/// The `content_block` object of the start event of one block. The block
/// carries its id (`start_block`'s caller resolved it: the script id, or
/// `toolu_<index>` by position), like the real CLI names its calls.
///
/// * `index` - the position of the block in the content array.
/// * `block` - the block of the script, with its id resolved.
fn start_block(index: usize, block: &Value) -> Value {
    match block.get("type").and_then(Value::as_str) {
        Some("tool_use") => json!({
            "type": "tool_use",
            "id": block.get("id").cloned().unwrap_or_else(|| json!(format!("toolu_{index}"))),
            "name": block.get("name"),
            "input": {},
        }),
        _ => json!({"type": "text", "text": ""}),
    }
}

/// The `delta` object of one block: the text of a `text` block, one
/// `input_json_delta` chunk for a `tool_use` block.
///
/// * `block` - the block of the script.
fn delta_of(block: &Value) -> Value {
    match block.get("type").and_then(Value::as_str) {
        Some("tool_use") => json!({
            "type": "input_json_delta",
            "partial_json": python_json_of(block.get("input").cloned().unwrap_or_else(|| json!({}))),
        }),
        _ => json!({
            "type": "text_delta",
            "text": block.get("text").and_then(Value::as_str).unwrap_or(""),
        }),
    }
}

/// A JSON value in the separators of Python's `json.dumps` defaults, as
/// the partial_json of the real CLI reads.
///
/// * `value` - the value to render.
fn python_json_of(value: Value) -> String {
    let mut buffer = Vec::new();
    let mut serializer = serde_json::ser::Serializer::new(&mut buffer);
    if value.serialize(&mut serializer).is_err() {
        return "{}".to_string();
    }
    String::from_utf8(buffer).unwrap_or_else(|_| "{}".to_string())
}

/// Print the lines of the run, and send the `tools_call` of the script at
/// its position: after the line that `call_between_lines` names, or after
/// all lines when the key is absent. Returns false when the reader is
/// gone (the proxy killed the run), so the caller ends like the real CLI
/// would.
///
/// * `lines` - the stdout lines of the run.
/// * `run` - the script of this run, for the `tools_call` keys.
/// * `relay` - the pipe to the shim, when the handshake ran.
fn print_lines_and_call(lines: &[String], run: &Value, relay: &mut Option<RelayLink>) -> bool {
    let call = run.get("tools_call");
    let call_after_line = run
        .get("call_between_lines")
        .and_then(Value::as_u64)
        .map(|index| index as usize);
    for (index, line) in lines.iter().enumerate() {
        if !emit(line) {
            return false;
        }
        if let Some(call) = call
            && call_after_line == Some(index)
        {
            send_tools_call(call, relay);
        }
    }
    if let Some(call) = call
        && call_after_line.is_none()
    {
        send_tools_call(call, relay);
    }
    true
}

/// Wait `after_ms` plus a random time up to `jitter_ms`, then send the
/// `tools/call` of the script to the shim, through the pipes of the
/// handshake. Without a shim (the handshake did not run) it is a warning:
/// the run proceeds, the proxy answers what it can. Flat mode reads no
/// answer: the proxy never answers a call in flat mode.
///
/// * `call` - the `tools_call` object of the script.
/// * `relay` - the pipe to the shim, when the handshake ran.
fn send_tools_call(call: &Value, relay: &mut Option<RelayLink>) {
    let after_ms = whole_number(call, "after_ms").unwrap_or(0);
    let jitter_ms = whole_number(call, "jitter_ms").unwrap_or(0);
    thread::sleep(Duration::from_millis(after_ms + random_below(jitter_ms)));
    let Some(link) = relay.as_mut() else {
        eprintln!("stub-claude: tools_call needs the shim, which did not start");
        return;
    };
    let request = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": call.get("name"),
            "arguments": call.get("arguments").cloned().unwrap_or_else(|| json!({})),
        }
    });
    write_request(link, &request);
}

/// A random whole number below `bound`, from the clock. Test tooling, not
/// a source of chance: consecutive calls differ, which is all the race of
/// the review needs.
///
/// * `bound` - the exclusive upper bound.
fn random_below(bound: u64) -> u64 {
    if bound == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos() as u64)
        .unwrap_or(0);
    // One xor-shift so two reads in the same nanosecond still differ.
    (nanos ^ (nanos << 13)) % bound
}

/// Whether the stub performs the MCP handshake: the script key `mcp` says
/// so when it is present (`false` turns it off), and the default is on.
///
/// * `script` - the whole script.
/// * `run` - the script of this run (a `runs` entry, or the script itself).
fn mcp_enabled(script: &Value, run: &Value) -> bool {
    let key = run.get("mcp").or_else(|| script.get("mcp"));
    match key {
        Some(Value::Bool(enabled)) => *enabled,
        _ => true,
    }
}

/// Whether this run speaks the live protocol. The run entry decides; the
/// script value is the fallback.
///
/// * `script` - the whole script.
/// * `run` - the script of this run.
fn mode_is_live(script: &Value, run: &Value) -> bool {
    run.get("live")
        .or_else(|| script.get("live"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The `command` and `args` of the server `relay` in the `--mcp-config` of
/// the command line, when it is there.
fn relay_server() -> Option<(String, Vec<String>)> {
    let raw = env::args().skip(1).collect::<Vec<_>>();
    let mut args = raw.iter();
    while let Some(arg) = args.next() {
        if arg == "--mcp-config" {
            let config: Value = serde_json::from_str(args.next()?).ok()?;
            let server = config.get("mcpServers")?.get("relay")?;
            let command = server.get("command")?.as_str()?.to_string();
            let server_args = server
                .get("args")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            return Some((command, server_args));
        }
    }
    None
}

/// The pipe to the shim of the proxy: the child (its stdin carries the
/// requests of the script) and the reader of its stdout (the answers of
/// the proxy ride through it — the handshake answers, and in live mode the
/// answers of the `tools/call`s).
struct RelayLink {
    /// The shim child. Its stdin is piped; the writes go through
    /// `write_request`.
    child: Child,
    /// The answers of the shim, as a dedicated reader thread pushes them:
    /// one unbounded entry per complete line. The thread owns the stdout
    /// of the shim and drains it ALWAYS — the main thread reads from the
    /// queue only between its own writes, and a write that blocks (the
    /// 64 KB pipe of a 250,000-byte call) must never stop the drain: with
    /// the reader on the main thread, a big call and a big answer
    /// deadlocked the two pipes until the turn limit ended the turn (the
    /// wedge of the review, round 2026-12-17).
    answers: std::sync::mpsc::Receiver<String>,
}

/// Start the server `relay` as the real CLI would: a child with pipes for
/// stdin and stdout, an inherited stderr, and the MCP handshake on the
/// pipes — `initialize` (answer read), `notifications/initialized`,
/// `tools/list` (answer read). `Ok(None)` when the command line names no
/// relay server: the normal no-tools run, silent. A failure of the spawn
/// or of the handshake is an error: the caller warns and proceeds without
/// MCP.
fn start_relay_server() -> Result<Option<RelayLink>, String> {
    let Some((command, args)) = relay_server() else {
        // No relay server in --mcp-config (or none at all): the CLI would
        // run without an MCP server, and so does the stub — without a
        // word on stderr.
        return Ok(None);
    };
    let mut child = Command::new(&command)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("{command} could not start: {error}"))?;
    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "the stdin of the shim is closed".to_string())?;
    let mut child_stdout = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| "the stdout of the shim is closed".to_string())?,
    );

    let exchange = |child_stdin: &mut std::process::ChildStdin,
                    child_stdout: &mut BufReader<std::process::ChildStdout>,
                    request: Value|
     -> Result<(), String> {
        let mut line = String::new();
        child_stdin
            .write_all(format!("{request}\n").as_bytes())
            .and_then(|_| child_stdin.flush())
            .map_err(|error| format!("the request did not reach the shim: {error}"))?;
        // A notification gets no answer; the callers read only where the
        // protocol answers.
        if request.get("id").is_some() {
            child_stdout
                .read_line(&mut line)
                .map_err(|error| format!("the answer of the shim did not read: {error}"))?;
            if line.trim().is_empty() {
                return Err("the shim closed its stdout before the answer".to_string());
            }
        }
        Ok(())
    };

    exchange(
        &mut child_stdin,
        &mut child_stdout,
        serde_json::json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "stub-claude", "version": "2.0"},
            }
        }),
    )?;
    exchange(
        &mut child_stdin,
        &mut child_stdout,
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )?;
    exchange(
        &mut child_stdin,
        &mut child_stdout,
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )?;
    // The stdin handle goes back into the child: the requests of the
    // script travel on the same pipes after the handshake. The stdout
    // moves to a reader thread of its own: the thread drains the answers
    // of the shim ALWAYS, into the unbounded queue of the link, whatever
    // the main thread does — its writes of a big call block on the 64 KB
    // pipe, and a reader on the main thread would let the shim's answer
    // fill the opposite pipe until both sides blocked (the wedge of the
    // review, round 2026-12-17). The thread ends at the end of the shim's
    // stdout; the queue's sender dies with it, and the main thread's
    // reads answer `None` from then on. The handshake leaves the buffer
    // of its reader empty — the shim answers one line per request and
    // writes nothing unprompted — so `into_inner` loses nothing.
    child.stdin = Some(child_stdin);
    let stdout = child_stdout.into_inner();
    let (answers_tx, answers_rx) = std::sync::mpsc::channel::<String>();
    std::thread::Builder::new()
        .name("stub-relay-reader".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    // The end of the shim's stdout, or a read error: the
                    // queue's sender ends, and with it the thread.
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
                        if answers_tx.send(trimmed).is_err() {
                            // The link is gone (the run ended): nothing
                            // left to hand over.
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|error| format!("the reader thread of the shim did not start: {error}"))?;
    Ok(Some(RelayLink {
        child,
        answers: answers_rx,
    }))
}

/// Kill the shim child of the run, before the stub exits. The real CLI's
/// process group covers this; the stub has no group, so it kills its child
/// itself — a graceful end of the stub must not leave a shim behind.
///
/// * `relay` - the pipe to the shim, when the handshake ran.
fn kill_relay(relay: &mut Option<RelayLink>) {
    if let Some(mut link) = relay.take() {
        let _ = link.child.kill();
        let _ = link.child.wait();
    }
}

/// The script of this run: `runs[n-1]` when the script carries the `runs`
/// key (the last entry repeats), else the script itself.
///
/// * `script` - the parsed script.
fn select_run(script: &Value) -> &Value {
    let Some(runs) = script
        .get("runs")
        .and_then(Value::as_array)
        .filter(|runs| !runs.is_empty())
    else {
        // No `runs` key (or an empty one): the script behaves as today.
        return script;
    };
    let state_file = script.get("state_file").and_then(Value::as_str);
    // The counter of this run: 0 for the first run, 1 for the second, ...
    // A missing state file counts as 0; the file is created below.
    let counter = state_file.map(read_counter).unwrap_or(0);
    // The n-th run uses runs[n-1]; beyond the last entry, the last entry
    // repeats.
    let index = (counter as usize).min(runs.len() - 1);
    if let Some(path) = state_file {
        write_counter(path, counter + 1);
    }
    runs.get(index).expect("the index is below the run count")
}

/// Read the run counter of the state file; create the file and its
/// directory when they do not exist. A file that exists but holds no whole
/// number counts as 0: the stub is test tooling, and a broken counter must
/// not crash a run.
///
/// * `path` - the value of the `state_file` key.
fn read_counter(path: &str) -> u64 {
    match fs::read_to_string(path) {
        Ok(text) => text.trim().parse().unwrap_or(0),
        Err(_) => {
            // First run with this state file: create it with the counter 0,
            // directory included, so the next run finds it.
            write_counter(path, 0);
            0
        }
    }
}

/// Write the next counter value.
///
/// * `path` - the value of the `state_file` key.
/// * `value` - the next counter.
fn write_counter(path: &str, value: u64) {
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, value.to_string());
}

/// A whole number from the script, or `None` when the key is absent or not
/// a whole number.
///
/// * `script` - the parsed script (or one `runs` entry).
/// * `key` - the key of the number.
fn whole_number(script: &Value, key: &str) -> Option<u64> {
    script.get(key).and_then(Value::as_u64)
}

// ---------- the captured order of the raw CLI (live steps) ----------

/// The stdout lines of one live step in the order of the raw captures of
/// CLI 2.1.345 (the review of 2026-12-17, the row of
/// 07-open-questions.md): after `message_start`, PER CONTENT BLOCK the
/// `content_block_start`, the delta, the `assistant` echo of THAT block,
/// then its `content_block_stop`; `message_delta` and `message_stop`
/// after the last stop; the `rate_limit_event` with the status `allowed`
/// that the real CLI writes after every response. The echo of a block is
/// one event with that one block, the per-block shape of the real CLI. A
/// `thinking` block is written with its `thinking_delta` and carries a
/// signature in its echo, as the stream of the real CLI does.
///
/// Returns the lines and the index of the line after which the FIRST
/// relay call is dispatched — the `content_block_stop` of the first
/// `tool_use` block (one call at a time: the next call goes out only
/// after the answer of the one before) — or `None` when the step carries
/// no `blocks`.
///
/// * `step` - the live step of the script.
/// * `message_id` - the `message.id` of the response (`msg_<n>`).
fn captured_order_lines(step: &Value, message_id: &str) -> Option<(Vec<String>, Option<usize>)> {
    let blocks = step.get("blocks").and_then(Value::as_array)?;
    let usage = json!({
        "input_tokens": 10, "output_tokens": 5,
        "cache_read_input_tokens": 100, "cache_creation_input_tokens": 200,
    });
    // The blocks as the real CLI writes them: a `tool_use` block carries
    // its id, named by its position (`toolu_<index>`) when the script
    // gave none — the same convention the default builder uses.
    let resolved: Vec<Value> = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let mut with_id = block.clone();
            if with_id.get("type").and_then(Value::as_str) == Some("tool_use")
                && with_id.get("id").is_none()
            {
                with_id["id"] = json!(format!("toolu_{index}"));
            }
            with_id
        })
        .collect();
    let echo = |content: Vec<Value>| {
        json!({
            "type": "assistant",
            "message": {
                "id": message_id, "type": "message", "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": content, "stop_reason": Value::Null,
                "usage": usage,
            }
        })
        .to_string()
    };
    let mut lines = vec![
        json!({
            "type": "stream_event",
            "event": {"type": "message_start", "message": {"id": message_id, "usage": usage}},
        })
        .to_string(),
    ];
    let mut has_calls = false;
    let mut first_call_at: Option<usize> = None;
    for (index, block) in resolved.iter().enumerate() {
        match block.get("type").and_then(Value::as_str) {
            // The start, the delta, the echo of THAT block, its stop —
            // the per-block order of the capture, whatever the block
            // type.
            Some("thinking") => {
                lines.push(
                    json!({
                        "type": "stream_event",
                        "event": {"type": "content_block_start", "index": index,
                                  "content_block": {"type": "thinking", "thinking": ""}},
                    })
                    .to_string(),
                );
                lines.push(json!({
                    "type": "stream_event",
                    "event": {"type": "content_block_delta", "index": index,
                              "delta": {"type": "thinking_delta",
                                        "thinking": block.get("text").and_then(Value::as_str).unwrap_or("")}},
                }).to_string());
                lines.push(echo(vec![json!({
                    "type": "thinking",
                    "thinking": block.get("text").and_then(Value::as_str).unwrap_or(""),
                    "signature": "sig",
                })]));
            }
            Some("tool_use") => {
                has_calls = true;
                lines.push(
                    json!({
                        "type": "stream_event",
                        "event": {"type": "content_block_start", "index": index,
                                  "content_block": {"type": "tool_use", "id": block["id"],
                                                    "name": block.get("name"), "input": {}}},
                    })
                    .to_string(),
                );
                lines.push(json!({
                    "type": "stream_event",
                    "event": {"type": "content_block_delta", "index": index,
                              "delta": {"type": "input_json_delta",
                                        "partial_json": python_json_of(
                                            block.get("input").cloned().unwrap_or_else(|| json!({})))}},
                }).to_string());
                lines.push(echo(vec![block.clone()]));
            }
            // A text block, and every type the stub does not build
            // specially: the text shape on the name of the block.
            _ => {
                lines.push(
                    json!({
                        "type": "stream_event",
                        "event": {"type": "content_block_start", "index": index,
                                  "content_block": {"type": "text", "text": ""}},
                    })
                    .to_string(),
                );
                lines.push(json!({
                    "type": "stream_event",
                    "event": {"type": "content_block_delta", "index": index,
                              "delta": {"type": "text_delta",
                                        "text": block.get("text").and_then(Value::as_str).unwrap_or("")}},
                }).to_string());
                lines.push(echo(vec![block.clone()]));
            }
        }
        lines.push(
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_stop", "index": index},
            })
            .to_string(),
        );
        // The call of a `tool_use` block goes out at the stop of its
        // block; in the sequential dispatch of the capture only the FIRST
        // call goes out before the answers are read.
        if block.get("type").and_then(Value::as_str) == Some("tool_use") && first_call_at.is_none()
        {
            first_call_at = Some(lines.len() - 1);
        }
    }
    lines.push(
        json!({
            "type": "stream_event",
            "event": {"type": "message_delta",
                      "delta": {"stop_reason": if has_calls { "tool_use" } else { "end_turn" },
                                "usage": {"output_tokens": 5}}},
        })
        .to_string(),
    );
    lines.push(json!({"type": "stream_event", "event": {"type": "message_stop"}}).to_string());
    // The `rate_limit_event` with the status `allowed` the real CLI
    // writes after every response.
    lines.push(allowed_rate_limit_line());
    Some((lines, first_call_at))
}

/// The relay `tool_use` ids of one captured-order step, in block order:
/// the `tool_use` blocks whose name carries the relay prefix, with their
/// ids resolved like the builder resolves them (`toolu_<index>` when the
/// script gave none). The n-th answer belongs to the n-th relay block.
///
/// * `step` - the live step of the script.
fn captured_relay_ids(step: &Value) -> Vec<String> {
    let Some(blocks) = step.get("blocks").and_then(Value::as_array) else {
        return Vec::new();
    };
    blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| {
            block.get("type").and_then(Value::as_str) == Some("tool_use")
                && block
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.starts_with("mcp__relay__"))
        })
        .map(|(index, block)| {
            block
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("toolu_{index}"))
        })
        .collect()
}

/// Run one live step in the captured order (the `captured_cli_order`
/// key): the lines of `captured_order_lines`, the first `tools_calls`
/// entry dispatched at the stop of its block, and — after the response is
/// fully written, as the capture reads them — the answers one call at a
/// time, each recorded (`record_answers`) and echoed as a `user` event.
/// Reading the answer of a call dispatches the next waiting one.
///
/// Returns `None` when the reader is gone (the proxy killed the run), and
/// otherwise whether the turn continues with the next step (`true`, the
/// answers of the calls arrived) or ended with the `result` event
/// (`false`, the response had no relay calls).
///
/// * `step` - the live step of the script.
/// * `message_id` - the `message.id` of the response.
/// * `relay` - the pipe to the shim, when the handshake ran.
/// * `record` - the path of the answers file, when the script asked for it.
fn run_captured_step(
    step: &Value,
    message_id: &str,
    relay: &mut Option<RelayLink>,
    record: Option<&str>,
) -> Option<bool> {
    let (lines, first_call_at) = captured_order_lines(step, message_id)?;
    let relay_ids = captured_relay_ids(step);
    let requests: Vec<(usize, (Value, Value))> = step
        .get("tools_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            build_requests(step, calls)
                .into_iter()
                .enumerate()
                .collect()
        })
        .unwrap_or_default();
    // The gate of the step (`hold_calls_until`): the dispatch waits until
    // the file exists, a poll every 10 ms — the stub answers nothing
    // meanwhile.
    if let Some(path) = step.get("hold_calls_until").and_then(Value::as_str) {
        while !Path::new(path).exists() {
            thread::sleep(Duration::from_millis(10));
        }
    }
    // The calls in flight (sent, answer not read yet, in dispatch order)
    // and the ones that wait: the sequential dispatch sends the first
    // call at the stop of its block and every later call only after the
    // answer of the one before was read and echoed.
    let mut in_flight: Vec<(usize, (Value, Value))> = Vec::new();
    let mut waiting: Vec<(usize, (Value, Value))> = requests;
    // The answers of other ids that an earlier read passed over (the
    // sequential dispatch reads them in order, so the buffer stays
    // empty — it keeps `take_answer` correct all the same).
    let mut unread: Vec<String> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if !emit(line) {
            return None;
        }
        pause_after_line(step, index);
        if Some(index) == first_call_at {
            let Some(link) = relay.as_mut() else {
                eprintln!("stub-claude: tools_calls need the shim, which did not start");
                return Some(false);
            };
            if let Some(first) = waiting.first().cloned() {
                write_request(link, &(first.1).1);
                waiting.remove(0);
                in_flight.push(first);
            }
        }
    }
    // No relay call: the result event ends the CLI turn, as the real CLI
    // writes it after the last model response.
    if in_flight.is_empty() && waiting.is_empty() {
        if !emit(&result_event()) {
            return None;
        }
        return Some(false);
    }
    // The answers are read AFTER the `message_stop` and the
    // `rate_limit_event` (the capture: the `user` echoes follow the
    // `rate_limit_event`), one call at a time.
    let Some(link) = relay.as_mut() else {
        return Some(false);
    };
    while let Some((position, (id, _))) = in_flight.first().cloned() {
        let Some(answer) = take_answer(&mut unread, &mut link.answers, &id) else {
            // The shim or the proxy is gone: nothing left to wait for.
            return Some(true);
        };
        if !record_and_echo(step, &relay_ids, position, record, &answer) {
            // The reader of the stdout is gone: the run ends like the
            // real CLI would.
            return None;
        }
        in_flight.remove(0);
        if let Some(next) = waiting.first().cloned() {
            write_request(link, &(next.1).1);
            waiting.remove(0);
            in_flight.push(next);
        }
    }
    // Every answer arrived: the CLI continues its turn with the next
    // step, as the real CLI sends the tool results to the API.
    Some(true)
}
