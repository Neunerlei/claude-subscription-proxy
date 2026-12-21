//! The CLI process engine: the argv, the environment, the process start, the
//! event reader, the failure classifier, and the two runners of flat mode
//! (collect and passthrough).
//!
//! Both runners bound the whole run with the timeout of `CliSpawnConfig`: a
//! deadline from the start of the run; when it passes, the CLI is killed
//! (SIGKILL) and the run is classified with the return code `-9`, the way
//! Python's `subprocess` reports a SIGKILLed child. The collect runner also
//! takes an `mpsc` channel from the relay socket: every message means "the
//! CLI sent a `tools/call`", the fallback end signal of a response window
//! (04-03-live-sessions.md). `tokio::select!` is how one loop waits for two
//! sources at once — the stdout of the CLI and the channel. A live session
//! ends a turn with SIGINT first (`interrupt_and_stop`); only when the
//! grace is over does SIGKILL follow — and `begin_turn` cuts the two output
//! buffers to the current turn, so a failure is classified with what this
//! turn printed, not with what an earlier turn left behind.
//!
//! Rust concepts of this module, for the reader who is new to Rust:
//!
//! * `tokio::process` runs the CLI as a child process with pipes.
//!   `pre_exec` runs a closure between `fork` and `exec`: it writes the OOM
//!   score of the child and puts it into its own process group. It is one
//!   of the `unsafe` blocks of the crate — the others send the signals to
//!   the process group (`libc::kill` in this module, for `stop`,
//!   `interrupt_and_stop`, `wait` and the watchdog `end_all_cli_processes`),
//!   one drives the `poll` loop of the shim, one reads the effective uid in
//!   `relay.rs`, and the integration tests probe the process groups with
//!   `libc::kill(pid, 0)`. Each of them is a system call that reads no
//!   memory of this process. `kill_on_drop` ties the life of the process to
//!   the life of the value that owns it — when the owner goes away, the
//!   kernel ends the CLI, so a cancelled request never leaves a CLI behind.
//! * The actor-like split: `CliProcess` owns the process and all of its I/O
//!   (the only place that touches pipes), while `ResponseTracker` is a pure
//!   state machine without I/O that turns events into signals. The runners
//!   combine the two; the session loop of phase 2 reuses both pieces.
//! * Async streams: `async-stream`'s `stream!` builds the body of the
//!   passthrough path as a generator — the code between the braces runs
//!   while the HTTP response writes, one CLI event at a time.
//! * The generic `read_fields<T>` reads typed structs out of a JSON value
//!   with serde. The kind of an event stays valid even when one of its
//!   fields has another form than the struct expects.
//!
//! The quiet period of D32 belongs to the collect runner: when a relay
//! `tools/call` was seen, the window holds at least one block, and the
//! block count is not met, 100 ms without a new line on stdout end the
//! window with the blocks that it holds. A pending stop alone never arms
//! the timer — a healthy answer may pause after its `message_stop` line —
//! and `biased;` in the select of the runner makes a readable line always
//! win against the timer.
//!
//! The rules of the module come from 04-02-behavior-parity.md (CLI launch,
//! failure mapping, quota record) and 04-03-live-sessions.md (the end of a
//! model response).

use std::collections::{HashSet, VecDeque};
use std::io;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout};
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::anthropic;
use crate::credentials::{Credential, Quota};
use crate::error::{self, ApiError};
use crate::relay;

/// The working directory of every CLI. `/tmp` is inert for the model: the
/// CLI puts its working directory into the first user message, and the
/// directory of a credential must not reach the model.
pub const CLI_CWD: &str = "/tmp";

/// The OOM score of every CLI. The kernel stops a CLI before it stops the
/// proxy (04-05-capacity.md).
pub const CLI_OOM_SCORE_ADJ: i32 = 500;

/// The number of UTF-8 bytes a system prompt may have to ride in the argv.
/// A longer prompt goes into a file: a long argv stops the CLI with an
/// empty stderr (04-02-behavior-parity.md).
pub const SYSTEM_PROMPT_INLINE_MAX_BYTES: usize = 8192;

/// The cap of the stdout tail in bytes: the last lines of the stdout ride
/// into the detail of a failure, because newer CLIs report an exhausted
/// usage on stdout with an empty stderr.
pub const STDOUT_TAIL_CAP_BYTES: usize = 2048;

/// The cap of the stderr capture in bytes (the value of today's proxy).
pub const STDERR_TAIL_CAP_BYTES: usize = 16 * 1024;

/// The seconds a CLI has to answer SIGINT before the end of a turn
/// escalates to SIGKILL (04-03-live-sessions.md, "Timers": "After 5 seconds
/// it sends SIGKILL"). The session loop passes it to `interrupt_and_stop`.
pub const TURN_INTERRUPT_GRACE_SECS: u64 = 5;

/// The milliseconds of silence on the stdout of the CLI that end a window
/// in the last resort of D32: a call was seen, or a stop is pending, and
/// the block count is not met. The CLI writes every line before it sends a
/// call, so a window that stays unfinished after this much silence holds
/// everything the response produced.
pub const QUIET_PERIOD_MS: u64 = 100;

/// The variables the child must not inherit from the container. The first
/// three carry a credential of the container; the request's credential is
/// the only one. `MCP_TOOL_TIMEOUT` would give the CLI its own time limit
/// for a held call, and the proxy alone owns the limits.
const REMOVED_ENV_VARS: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "MCP_TOOL_TIMEOUT",
];

/// The system prompt argument of the CLI: inline text, a file, or none.
///
/// Rust concept: an enum with data. The file variant owns the
/// `NamedTempFile`: the file exists exactly as long as the value, and Rust
/// deletes it when the value is dropped — ownership does the cleanup that a
/// `finally` block would do by hand. Keep the value alive for the whole CLI
/// run: the CLI reads the file while it starts.
#[derive(Debug)]
pub enum SystemPromptArg {
    /// No system prompt argument. The CLI runs with its base prompt only.
    None,
    /// At most 8192 bytes: the text rides in the argv.
    Inline(String),
    /// Above 8192 bytes: the text rides in a temporary file.
    File(tempfile::NamedTempFile),
}

/// Build the system prompt argument for one request.
///
/// * `text` - the normalized system prompt (may be empty).
///
/// Empty gives `None`, at most 8192 UTF-8 bytes gives `Inline`, and more
/// gives `File`, with the text already written. The error is the file
/// system of the temporary file; the caller answers it as its own failure.
pub fn system_prompt_arg(text: &str) -> io::Result<SystemPromptArg> {
    // The sync `Write` of the standard library, scoped to this function so
    // it cannot mix with the async `AsyncWriteExt` of the process I/O.
    use std::io::Write as _;
    if text.is_empty() {
        return Ok(SystemPromptArg::None);
    }
    if text.len() <= SYSTEM_PROMPT_INLINE_MAX_BYTES {
        return Ok(SystemPromptArg::Inline(text.to_string()));
    }
    // The file carries the text for the CLI; the drop of the value deletes
    // it, so no cleanup code exists on the paths of the caller.
    let mut file = tempfile::Builder::new()
        .prefix("claude-proxy-sys-")
        .suffix(".md")
        .tempfile()?;
    file.write_all(text.as_bytes())?;
    Ok(SystemPromptArg::File(file))
}

/// Compose the complete argv of one CLI run, in the order of
/// 04-02-behavior-parity.md. Every flag removes a part of the environment
/// of a person; the plan carries the reason of each one.
///
/// * `claude_bin` - the path of the CLI (`CLAUDE_BIN`).
/// * `model` - the model of the request, or the default model.
/// * `system_prompt` - the system prompt argument (`system_prompt_arg`).
/// * `mcp_config` - the inline `--mcp-config` JSON (`relay::mcp_config_json`).
pub fn build_argv(
    claude_bin: &str,
    model: &str,
    system_prompt: &SystemPromptArg,
    mcp_config: &str,
) -> Vec<String> {
    // The order of the flags is the contract; the array keeps it readable.
    let mut argv: Vec<String> = [
        claude_bin,
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--include-partial-messages",
        "--verbose",
        "--no-session-persistence",
        "--model",
        model,
        "--tools",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        mcp_config,
        "--disable-slash-commands",
        "--exclude-dynamic-system-prompt-sections",
        "--setting-sources",
        "",
    ]
    .iter()
    .map(|part| part.to_string())
    .collect();
    match system_prompt {
        SystemPromptArg::None => {}
        SystemPromptArg::Inline(text) => {
            argv.extend(["--append-system-prompt".to_string(), text.clone()])
        }
        // `--append-system-prompt` adds the text to the base prompt of the
        // CLI; only `--system-prompt` would replace protocol parts of it,
        // and the proxy never uses that flag (04-02-behavior-parity.md).
        SystemPromptArg::File(file) => argv.extend([
            "--append-system-prompt-file".to_string(),
            file.path().display().to_string(),
        ]),
    }
    // The allow rule for the relay tools (check P3, task 5.1.3): without
    // it, the CLI denies every call of the relay server (`system
    // subtype=permission_denied`, the decision `reject` — the local check
    // against CLI 2.1.345), no `tools/call` reaches the shim, and the
    // session ends as `unrelayed detail=denied`. `--allowedTools` takes a
    // LIST of tools, so it must stand where no positional value follows:
    // at the end of the argv the list simply runs to the end of the
    // command — the placement the probe driver of the local check proved
    // against the real CLI. The Python proxy has no such flag; this one
    // flag is the difference between the two argvs. The wildcard is the
    // relay prefix plus `*`, so the flag follows the prefix constant.
    argv.push("--allowedTools".to_string());
    argv.push(format!("{}*", relay::RELAY_PREFIX));
    argv
}

/// Build the complete environment of one CLI process.
///
/// The inherited environment loses the four credential-like variables and
/// has the six variables of the contract overridden, then the six arrive
/// with the values of the request. Every other variable stays, so the
/// settings of the container (for example
/// `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`) reach the CLI.
///
/// * `inherited` - the environment of the container (`std::env::vars_os`),
///   as pairs of `(OsString, OsString)`. `vars()` would panic on a
///   variable that is not UTF-8, and the environment of a container is not
///   under the proxy's control: every key and value is converted with
///   `to_string_lossy`, so an odd byte becomes the replacement character
///   instead of ending the run.
/// * `home` - the state directory of the credential: it becomes
///   `CLAUDE_CONFIG_DIR` and `HOME`, so one account cannot read the state
///   of another.
/// * `token` - the subscription token of the request: it becomes
///   `CLAUDE_CODE_OAUTH_TOKEN` and is written nowhere else.
///
/// Returns the complete list for `env_clear().envs(...)` of `spawn_cli`.
pub fn build_env<I>(inherited: I, home: &str, token: &str) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    // The set variables: the credential of the request, its private state
    // directory, and the timer and output settings of the contract. A value
    // that the container already carries is overridden, not duplicated.
    let set: [(&str, String); 6] = [
        ("CLAUDE_CODE_OAUTH_TOKEN", token.to_string()),
        ("CLAUDE_CONFIG_DIR", home.to_string()),
        ("HOME", home.to_string()),
        ("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", "0".to_string()),
        ("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS", "0".to_string()),
        ("MAX_MCP_OUTPUT_TOKENS", "100000".to_string()),
    ];
    let overridden: HashSet<&str> = set.iter().map(|(name, _)| *name).collect();
    inherited
        .into_iter()
        .filter(|(name, _)| {
            // A name that is not UTF-8 never matches a removed or set name.
            let name = name.to_string_lossy();
            !REMOVED_ENV_VARS.contains(&name.as_ref()) && !overridden.contains(name.as_ref())
        })
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .chain(
            set.into_iter()
                .map(|(name, value)| (name.to_string(), value)),
        )
        .collect()
}

/// Start one CLI process.
///
/// * `argv` - the complete command; `argv[0]` is the binary.
/// * `env` - the complete environment of the child. The caller removed the
///   credential variables of the container and added the ones of the
///   request (`build_env`).
/// * `oom_score_adj` - the OOM score of the child: 500 for a CLI
///   (`CLI_OOM_SCORE_ADJ`), so that the kernel stops a CLI before it stops
///   the proxy.
///
/// The error is the operating-system error of the failed spawn; the callers
/// map it to the 503 of the contract. `kill_on_drop(true)` stops the CLI
/// when the owner of the `Child` value goes away.
pub fn spawn_cli(
    argv: &[String],
    env: &[(String, String)],
    oom_score_adj: i32,
) -> io::Result<Child> {
    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .current_dir(CLI_CWD)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    // The text is built here, in the parent. `pre_exec` runs between `fork`
    // and `exec`: it must not allocate and must not lock. The `c"..."`
    // literal is a NUL-terminated C string, which `open` reads — a plain
    // `str` pointer would run past its last byte. The write decides the
    // kernel's choice at memory pressure: without the score, the kernel
    // stops a CLI before it stops the proxy only by luck. The `setpgid(0,
    // 0)` makes the CLI the leader of its own process group (D27): the shim
    // and every grandchild the CLI starts inherit that group, so `stop` and
    // `interrupt_and_stop` can end them together — a survivor would hold
    // the stderr of the CLI open, and the reader of the stderr would wait
    // for it.
    let text = format!("{oom_score_adj}\n");
    let path = c"/proc/self/oom_score_adj";
    // SAFETY: the closure runs in the child before `exec`. It calls only
    // `open`, `write`, `close` and `setpgid`, which are system calls that
    // are safe to make at that point: none of them allocates or locks, and
    // the child has not exec'd yet.
    unsafe {
        command.pre_exec(move || {
            // The own group, with the pid of the child as the group id. The
            // call fails only in states a fresh child cannot reach; the
            // error surfaces as a failed spawn.
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = libc::open(path.as_ptr(), libc::O_WRONLY);
            if fd >= 0 {
                let mut written = 0usize;
                while written < text.len() {
                    let n = libc::write(fd, text[written..].as_ptr().cast(), text.len() - written);
                    if n <= 0 {
                        break;
                    }
                    written += n as usize;
                }
                libc::close(fd);
            }
            Ok(())
        });
    }
    command.spawn()
}

/// The `type` of one output line of the CLI. The type decides what the
/// proxy does with the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliEventKind {
    System,
    Assistant,
    User,
    StreamEvent,
    Result,
    RateLimitEvent,
    /// Any other type. The CLI adds event types in new versions.
    Other,
}

/// Read the line as JSON and get its type. `None` when the line is not a
/// JSON object. The fields of the event are read in a second step.
///
/// * `line` - one output line of the CLI, without the trailing newline.
pub fn parse_line(line: &str) -> Option<(CliEventKind, Value)> {
    let value: Value = serde_json::from_str(line).ok()?;
    if !value.is_object() {
        return None;
    }
    let kind = match value.get("type").and_then(Value::as_str) {
        Some("system") => CliEventKind::System,
        Some("assistant") => CliEventKind::Assistant,
        Some("user") => CliEventKind::User,
        Some("stream_event") => CliEventKind::StreamEvent,
        Some("result") => CliEventKind::Result,
        Some("rate_limit_event") => CliEventKind::RateLimitEvent,
        _ => CliEventKind::Other,
    };
    Some((kind, value))
}

/// True when the event is a `stream_event` with the type `message_stop`.
///
/// * `value` - the parsed event line.
pub fn is_message_stop(value: &Value) -> bool {
    value
        .get("event")
        .and_then(|event| event.get("type"))
        .and_then(Value::as_str)
        == Some("message_stop")
}

/// `system`: the first event (`subtype: init`) and the compaction marker
/// (`subtype: compact_boundary`).
#[derive(Debug, Deserialize)]
pub struct SystemEvent {
    pub subtype: String,
}

/// `assistant`: one content block of a model response. All events of one
/// model response hold the same `message.id` and the same `usage`.
#[derive(Debug, Deserialize)]
pub struct AssistantEvent {
    pub message: AssistantMessage,
}

#[derive(Debug, Deserialize)]
pub struct AssistantMessage {
    /// The id of the model response. `None` when the field is absent or
    /// null: the event still contributes its blocks, but the usage totals
    /// and the grouping by id cannot attribute it.
    pub id: Option<String>,
    /// The content blocks. `None` when the field is absent or null — the
    /// empty reply of the contract, which the route retries instead of
    /// failing the run.
    #[serde(default)]
    pub content: Option<Vec<Value>>,
    #[serde(default)]
    pub usage: Value,
}

/// `result`: ends a CLI turn. `subtype` is `success` or `error_*`.
#[derive(Debug, Deserialize)]
pub struct ResultEvent {
    pub subtype: String,
    /// A running total for the process, as a number. `Null` when the field
    /// is absent. The cost of a CLI turn is the difference to the previous
    /// `result` event.
    #[serde(default)]
    pub total_cost_usd: Value,
}

/// `rate_limit_event`: the rate-limit state of the credential.
#[derive(Debug, Deserialize)]
pub struct RateLimitEvent {
    #[serde(default)]
    pub rate_limit_info: Value,
}

/// Read the fields of an event into the typed struct `T`. `None` when a
/// field has another form. The kind of the event stays valid in that case.
///
/// * `value` - the parsed event line.
pub fn read_fields<T: serde::de::DeserializeOwned>(value: &Value) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}

/// The message of the failed `system/init` check when a run wrote no init
/// event at all (04-03-live-sessions.md, "The `system/init` check";
/// 04-04-session-lifecycle.md, "Death of the process", row 3). The flat
/// runners fail a run with tools at its first completion or its `result`
/// event with this message; the session loop has the same text on its own
/// no-init path.
pub const RELAY_INIT_MISSING: &str = "relay MCP server not connected: missing";

/// The prefix of every failed check's message; the detail after it names
/// the status or the error that replaced `connected`.
pub const RELAY_INIT_MESSAGE_PREFIX: &str = "relay MCP server not connected: ";

/// The `system/init` check (D3): the problem the init event shows for the
/// relay server, or `None` when the server is connected and unblamed.
/// With tools, the entry `relay` must exist in `mcp_servers` with the
/// status `connected`, and `mcp_server_errors` must not name `relay`.
///
/// The one place of the rule: the session loop calls it at the init
/// event, and both flat runners call it for a run with relay tools. A run
/// without tools has no relay server to find, so it takes no check. A
/// process that wrote no init at all fails at the runners' completion
/// points with `RELAY_INIT_MISSING` — the loop ends such a session on its
/// own path with the same text.
///
/// * `value` - the parsed `system` event with the subtype `init`.
pub fn relay_init_problem(value: &Value) -> Option<String> {
    let empty_servers: Vec<Value> = Vec::new();
    let servers = value
        .get("mcp_servers")
        .and_then(Value::as_array)
        .unwrap_or(&empty_servers);
    let status = servers
        .iter()
        .find(|server| server.get("name").and_then(Value::as_str) == Some(relay::MCP_SERVER_NAME))
        .and_then(|server| server.get("status"))
        .and_then(Value::as_str);
    if let Some(errors) = value.get("mcp_server_errors") {
        let is_relay = |item: &Value| {
            item.as_str() == Some(relay::MCP_SERVER_NAME)
                || item.get("name").and_then(Value::as_str) == Some(relay::MCP_SERVER_NAME)
        };
        let names_relay = match errors {
            Value::Array(items) => items.iter().any(is_relay),
            // The object form maps the server name to its error text.
            Value::Object(map) => map.contains_key(relay::MCP_SERVER_NAME),
            _ => false,
        };
        if names_relay {
            let detail = match errors {
                Value::Array(items) => items
                    .iter()
                    .find(|item| is_relay(item))
                    .map(|item| {
                        item.as_str().map(str::to_string).unwrap_or_else(|| {
                            item.get("error")
                                .or_else(|| item.get("message"))
                                .and_then(Value::as_str)
                                .unwrap_or(relay::MCP_SERVER_NAME)
                                .to_string()
                        })
                    })
                    .unwrap_or_else(|| relay::MCP_SERVER_NAME.to_string()),
                Value::Object(map) => map
                    .get(relay::MCP_SERVER_NAME)
                    .and_then(Value::as_str)
                    .unwrap_or(relay::MCP_SERVER_NAME)
                    .to_string(),
                _ => relay::MCP_SERVER_NAME.to_string(),
            };
            return Some(format!("{RELAY_INIT_MESSAGE_PREFIX}{detail}"));
        }
    }
    match status {
        Some("connected") => None,
        Some(status) => Some(format!("{RELAY_INIT_MESSAGE_PREFIX}{status}")),
        None => Some(RELAY_INIT_MISSING.to_string()),
    }
}

/// The missing case of the `system/init` check (D3): the message when a
/// run with relay tools reached a completion point — the first completed
/// model response, or the `result` event — without any `system/init`.
/// A run without tools takes no check, so it always gets `None`.
///
/// * `has_relay_tools` - whether the run serves relay tools.
/// * `init_seen` - whether the process wrote its init event
///   (`ResponseTracker::saw_init`).
fn missing_init_problem(has_relay_tools: bool, init_seen: bool) -> Option<String> {
    if has_relay_tools && !init_seen {
        Some(RELAY_INIT_MISSING.to_string())
    } else {
        None
    }
}

/// The wording that marks an exhausted subscription, as a compiled regex.
/// The pattern is a constant of the contract; a compile failure is a
/// programming error that the classification tests catch at once.
fn rate_limit_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)usage limit|rate.?limit|limit will reset|too many requests|\b429\b")
            .expect("the constant rate-limit regex must compile")
    })
}

/// True when a run's own `rate_limit_info` reports the request as blocked —
/// the shape newer CLIs use for an exhausted subscription: status
/// `rejected` (accepting the older `denied`/`throttled` spellings too), or
/// `errorCode` `credits_required`. Only consulted on failed runs, so
/// `allowed_warning` (a near-limit heads-up on a healthy request) never
/// triggers it.
///
/// * `info` - the `rate_limit_info` object of a `rate_limit_event`.
pub fn rate_limit_rejected(info: &Value) -> bool {
    let Some(object) = info.as_object() else {
        return false;
    };
    if object.get("errorCode").and_then(Value::as_str) == Some("credits_required") {
        return true;
    }
    matches!(
        object.get("status").and_then(Value::as_str),
        Some("rejected" | "denied" | "throttled")
    )
}

/// The last lines of the stdout of one CLI run, byte-capped, for the
/// failure detail: newer CLIs report failures on stdout with an empty
/// stderr, and without a tail the failure detail would be undiagnosable.
#[derive(Debug)]
pub struct StdoutTail {
    lines: VecDeque<String>,
    cap_bytes: usize,
}

impl StdoutTail {
    /// An empty tail with a byte cap.
    ///
    /// * `cap_bytes` - the cap for the sum of the line lengths (plus one
    ///   byte per line).
    pub fn new(cap_bytes: usize) -> StdoutTail {
        StdoutTail {
            lines: VecDeque::new(),
            cap_bytes,
        }
    }

    /// Add one line. The oldest line leaves first when the cap is over; the
    /// last line always stays, whatever its length, because the newest line
    /// is the freshest evidence.
    ///
    /// * `line` - one stdout line, with or without the trailing newline.
    pub fn push(&mut self, line: &str) {
        let line = line.trim_end_matches('\n');
        self.lines.push_back(line.to_string());
        let mut total: usize = self.lines.iter().map(|line| line.len() + 1).sum();
        while total > self.cap_bytes && self.lines.len() > 1 {
            total -= self
                .lines
                .front()
                .map(|line| line.len() + 1)
                .unwrap_or_default();
            self.lines.pop_front();
        }
    }

    /// The kept lines, joined with newlines, as the failure detail reads
    /// them.
    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Empty the tail: a live session cuts it to the current request turn,
    /// so the classification of a failed turn reads only what this turn
    /// printed (04-03-live-sessions.md, "Rules for one request in live
    /// mode").
    pub fn clear(&mut self) {
        self.lines.clear();
    }
}

/// The last bytes of the stderr of one CLI run, capped, for the failure
/// detail. A concurrent task writes the bytes while the owner reads them,
/// which is why the bytes live behind an `Arc<Mutex>` in `CliProcess`.
#[derive(Debug)]
pub struct StderrTail {
    bytes: Vec<u8>,
    cap_bytes: usize,
}

impl StderrTail {
    /// An empty tail with a byte cap.
    ///
    /// * `cap_bytes` - the cap for the kept bytes.
    pub fn new(cap_bytes: usize) -> StderrTail {
        StderrTail {
            bytes: Vec::new(),
            cap_bytes,
        }
    }

    /// Add one chunk of bytes. When the cap is over, only the last
    /// `cap_bytes` bytes stay: the oldest leave first.
    ///
    /// * `chunk` - one read of the stderr pipe.
    pub fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() > self.cap_bytes {
            self.bytes.drain(..self.bytes.len() - self.cap_bytes);
        }
    }

    /// The kept bytes as text; bytes that are not UTF-8 become the
    /// replacement character, so the detail stays a readable JSON string.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    /// Empty the tail: a live session cuts it to the current request turn
    /// (`CliProcess::begin_turn`).
    pub fn clear(&mut self) {
        self.bytes.clear();
    }
}

/// Classify one failed CLI run into the error of the contract. The regex on
/// the stderr or on the stdout tail, or a rejected `rate_limit_info` of the
/// run, gives the 429 of the contract; everything else gives the 502. Only
/// a failed run reaches this function: a `rate_limit_event` with the status
/// `allowed_warning` on a healthy run never gets here.
///
/// * `prefix` - the prefix of the detail text. `None` derives
///   `claude exit <code>`; a run that produced no assistant message passes
///   `no assistant message produced`, and a passthrough run without one
///   `stream_event` passes `claude produced no stream events`.
/// * `returncode` - the exit code of the process; a killed process passes
///   the negated signal number.
/// * `duration_secs` - the time of the run, in seconds.
/// * `stderr` - the stderr text of the run (may be empty).
/// * `stdout_tail` - the last stdout lines of the run (may be empty).
/// * `rate_limit_info` - the `rate_limit_info` of the last
///   `rate_limit_event` of the run, when there was one.
/// * `retry_after` - the reset time of the quota record in whole seconds
///   (`Quota::retry_after_secs`), when the record knows it.
pub fn classify_failure(
    prefix: Option<&str>,
    returncode: i32,
    duration_secs: f64,
    stderr: &str,
    stdout_tail: &str,
    rate_limit_info: Option<&Value>,
    retry_after: Option<u64>,
) -> ApiError {
    let stderr = stderr.trim();
    let stdout_tail = stdout_tail.trim();
    // Whatever the CLI did print rides into the detail: an empty-stderr
    // failure carries its stdout evidence instead of a bare marker.
    let evidence = if stderr.is_empty() {
        stdout_tail
    } else {
        stderr
    };
    let prefix = match prefix {
        Some(text) => text.to_string(),
        None => format!("claude exit {returncode}"),
    };
    let detail = format!(
        "{prefix} in {duration_secs:.2}s: {}",
        cut_evidence(evidence)
    );
    // Exhaustion is detected three ways, because CLI versions report it in
    // different places: the stderr text, limit wording in the stdout tail,
    // and the run's own `rate_limit_event`. The wording regex reads the
    // stdout tail WITHOUT the `rate_limit_event` lines (04-02, "Failure
    // mapping", the amendment of 2026-12-17): CLI 2.1.345 writes one with
    // the status `allowed` after every healthy response, and its type name
    // matches the wording regex — a crash after a healthy response would
    // otherwise come back as a 429. The event itself is classified by its
    // status, through the rows below.
    //
    // The filter works on the raw line, not on parsed JSON: the tail is
    // byte-capped (2048), so an event line can be CUT — it then parses as
    // no JSON (or not at all) while its fields still match the regex.
    // DROPPED are the lines that carry the event's markers: the type name
    // (either JSON spacing), or `rate_limit_info` / `rateLimitType` — the
    // fields of a line the cap cut before the type. The markers also catch
    // a healthy answer that quotes a log line verbatim; the probe
    // `lim:quoted-log-death` pins that such a run stays a 502.
    //
    // KEPT is the notice of the CLI (04-02, "Failure mapping", the plan row
    // of 2026-12-18): a line that carries `is_api_error_message` `true`
    // stays, whatever else it holds. The notice carries `rate_limit_info`
    // and `rateLimitType` inside `api_error_params`, so the drop markers
    // would take it — and a tail that holds ONLY the notice would sink to
    // a 502, although its wording (`rate_limit_error`, the limit text) is
    // exactly what the 429 row exists for. Every other line stays
    // untouched.
    let wording = stdout_tail
        .lines()
        .filter(|line| {
            // The notice of the CLI is never dropped (see the comment
            // above); the compact form of the capture and the spaced form
            // of a newer CLI both stay.
            line.contains("\"is_api_error_message\":true")
                || line.contains("\"is_api_error_message\": true")
                || !(line.contains("\"type\":\"rate_limit_event\"")
                    || line.contains("\"type\": \"rate_limit_event\"")
                    || line.contains("\"rate_limit_info\"")
                    || line.contains("rateLimitType"))
        })
        .collect::<Vec<&str>>()
        .join("\n");
    let limited = rate_limit_regex().is_match(stderr)
        || rate_limit_regex().is_match(&wording)
        || rate_limit_info.is_some_and(rate_limit_rejected);
    if limited {
        ApiError::RateLimited {
            detail,
            retry_after,
        }
    } else {
        ApiError::Upstream(detail)
    }
}

/// The evidence of a failure detail: cut to 300 characters, or the marker
/// `<no output>` when the run printed nothing. The cut itself is
/// `error::cut_detail`, the one cut of the contract.
///
/// * `evidence` - the stderr text, or the stdout tail when the stderr is
///   empty.
fn cut_evidence(evidence: &str) -> String {
    if evidence.is_empty() {
        return "<no output>".to_string();
    }
    error::cut_detail(evidence)
}

/// One `event: error` chunk of the passthrough path, for a failure after
/// the first byte (which includes the run deadline passing), plus the end
/// the body reports for it: the type follows the stderr and the run's own
/// rate-limit info (429 for a rate limit, 502 for everything else), the
/// message carries the exit code and the stderr evidence.
///
/// * `code` - the exit code of the run; a killed process passes the
///   negated signal number (-9 for the run deadline).
/// * `stderr` - the trimmed stderr text of the run (may be empty).
/// * `run_rate_limit` - the `rate_limit_info` of the last
///   `rate_limit_event` of the run, when there was one.
fn passthrough_error_chunk(
    code: i32,
    stderr: &str,
    run_rate_limit: Option<&Value>,
) -> (Bytes, PassthroughEnd) {
    let evidence = cut_evidence_or_empty(stderr);
    let rate_limited =
        rate_limit_regex().is_match(stderr) || run_rate_limit.is_some_and(rate_limit_rejected);
    let (status, error_type) = if rate_limited {
        (429, "rate_limit_error")
    } else {
        (502, "upstream_error")
    };
    let message = format!("claude exit {code}: {evidence}");
    let body = json!({
        "type": "error",
        "error": {
            "type": error_type,
            "message": message,
        }
    });
    let data = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
    (
        Bytes::from(format!("event: error\ndata: {data}\n\n")),
        PassthroughEnd::Failed {
            status,
            detail: message,
        },
    )
}

/// The stderr evidence of the error event of the passthrough path: cut to
/// 300 characters, or the marker `<empty>` when the stderr has nothing.
/// The passthrough contract uses this marker; the classifier uses
/// `<no output>`. The cut itself is `error::cut_detail`, the one cut of
/// the contract.
///
/// * `evidence` - the trimmed stderr text.
fn cut_evidence_or_empty(evidence: &str) -> String {
    if evidence.is_empty() {
        return "<empty>".to_string();
    }
    error::cut_detail(evidence)
}

/// The SSE `error` event of a failed `system/init` check (D3): the type
/// is `upstream_error` — a failed check is never a rate limit — and the
/// message is the text of the check.
///
/// * `message` - the message of the check (`relay_init_problem`, or
///   `RELAY_INIT_MISSING` for the missing case).
fn passthrough_init_error_chunk(message: &str) -> (Bytes, PassthroughEnd) {
    let body = json!({
        "type": "error",
        "error": {
            "type": "upstream_error",
            "message": message,
        }
    });
    let data = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
    (
        Bytes::from(format!("event: error\ndata: {data}\n\n")),
        PassthroughEnd::Failed {
            status: 502,
            detail: message.to_string(),
        },
    )
}

/// The exit code of a status as the logs read it: the code, or the negated
/// signal number when the process was killed (the convention of Python's
/// `subprocess` module, so the logs stay comparable to today). Shared with
/// the session module, which reports the same code for its turn lines.
///
/// * `status` - the exit status of a waited-for process.
pub(crate) fn exit_code(status: &ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| -status.signal().unwrap_or(1))
}

/// The spawn inputs of one CLI process: the argv, the environment, the OOM
/// score and the timeout. The route builds it once per run; both runners and
/// the session loop start their process from it.
#[derive(Clone)]
pub struct CliSpawnConfig {
    /// The complete command; `argv[0]` is the binary (`build_argv`).
    pub argv: Vec<String>,
    /// The complete environment of the child (`build_env`).
    pub env: Vec<(String, String)>,
    /// The OOM score of the child: 500 for a CLI (`CLI_OOM_SCORE_ADJ`).
    pub oom_score_adj: i32,
    /// The limit of the whole run (`PROXY_SUBPROCESS_TIMEOUT`), in seconds.
    /// A deadline from the start of the run: when it passes, both runners
    /// kill the CLI (SIGKILL) and classify the run with the return code -9.
    pub timeout_secs: u64,
}

impl std::fmt::Debug for CliSpawnConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The environment holds the token of the request
        // (`CLAUDE_CODE_OAUTH_TOKEN`): no `Debug` prints it, so a log line
        // or a panic message can never carry a credential.
        f.debug_struct("CliSpawnConfig")
            .field("argv", &self.argv)
            .field(
                "env",
                &format_args!("<{} variables redacted>", self.env.len()),
            )
            .field("oom_score_adj", &self.oom_score_adj)
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// The handle of one running CLI process: the child, its stdin, the line
/// reader of its stdout, and the two output buffers of the failure
/// classifier. A dropped handle stops the CLI: `kill_on_drop(true)` in
/// `spawn_cli` makes the runtime end the process when the owner goes away.
///
/// Rust concept: the handle owns every piece of the process, and nothing is
/// shared with other tasks except the stderr bytes — they live behind an
/// `Arc<Mutex>` because the drain task writes them while the owner reads
/// them. This is the actor-like split of the plan: the handle does the I/O,
/// the `ResponseTracker` does the state, and only the runners combine the
/// two.
pub struct CliProcess {
    child: Child,
    /// The buffered reader of the stdout of the CLI. The lines are read
    /// byte by byte (`read_until`), not through a `Lines` helper: one line
    /// that is not UTF-8 must not end the run — the Python proxy decodes
    /// with `errors="replace"` and answers normally.
    stdout: BufReader<ChildStdout>,
    /// The drain task of stderr. `Some` until it is joined; the task ends
    /// when stderr reaches EOF, at the death of the process.
    stderr_task: Option<JoinHandle<()>>,
    /// The stderr bytes, written by the drain task, read by the owner.
    stderr: Arc<Mutex<StderrTail>>,
    /// The last stdout lines, fed by `next_event`.
    stdout_tail: StdoutTail,
    /// The process id, read once at start. 0 when the kernel gave none.
    id: u32,
}

impl CliProcess {
    /// Start one CLI process and its stderr drain task.
    ///
    /// * `config` - the spawn inputs: argv, environment, OOM score, run
    ///   timeout.
    ///
    /// The error is the operating-system error of the failed spawn, which
    /// the callers map to the 503 of the contract.
    pub fn start(config: &CliSpawnConfig) -> io::Result<CliProcess> {
        let mut child = spawn_cli(&config.argv, &config.env, config.oom_score_adj)?;
        // spawn_cli pipes all three streams; a missing pipe is an
        // unreachable branch, and an error keeps the caller free of a panic.
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("spawn_cli did not pipe stdout"))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("spawn_cli did not pipe stderr"))?;
        let stderr = Arc::new(Mutex::new(StderrTail::new(STDERR_TAIL_CAP_BYTES)));
        let sink = Arc::clone(&stderr);
        // The drain task keeps the stderr pipe empty, so the CLI never
        // blocks on a full buffer. It ends when stderr reaches EOF, at the
        // death of the process.
        let stderr_task = tokio::spawn(async move {
            let mut stderr_pipe = stderr_pipe;
            let mut chunk = [0u8; 8192];
            loop {
                match stderr_pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // A poisoned lock means the owner panicked; the
                        // recovered data still lands, and the task goes on.
                        sink.lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(&chunk[..n]);
                    }
                }
            }
        });
        let id = child.id().unwrap_or(0);
        // The group of this CLI is registered for the watchdog of the
        // start (`end_all_cli_processes`); the `Drop` of the handle
        // removes it again.
        if id > 0 {
            CLI_GROUPS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(id as i32);
        }
        Ok(CliProcess {
            child,
            stdout: BufReader::new(stdout),
            stderr_task: Some(stderr_task),
            stderr,
            stdout_tail: StdoutTail::new(STDOUT_TAIL_CAP_BYTES),
            id,
        })
    }

    /// Write one line of the stdin protocol: the line, one newline, then
    /// the flush, so the CLI reads the turn at once. One trailing newline
    /// of the line is stripped, so both contracts hold whatever the
    /// caller passes: the rendering of the transcript returns the bytes
    /// the Python proxy wrote (with the newline), the routes pass the
    /// line without one, and the CLI reads the line exactly once.
    ///
    /// * `line` - one JSON object, with or without its trailing newline.
    ///
    /// The error is the broken pipe of a CLI that died before reading; the
    /// callers log it and let the event loop classify the exit.
    pub async fn write_line(&mut self, line: &str) -> io::Result<()> {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let Some(stdin) = self.child.stdin.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the stdin of the CLI is closed",
            ));
        };
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    }

    /// Close the stdin of the CLI: the end of the input, which a flat run
    /// needs (the CLI answers and exits). A live session does not call
    /// this.
    pub fn close_stdin(&mut self) {
        // Dropping the `ChildStdin` closes the pipe at the kernel.
        self.child.stdin = None;
    }

    /// Empty the two output buffers of the run. A live session calls this
    /// when a request turn starts: the classifier of a failed turn reads
    /// the stderr and the stdout tail of the current request only, and in a
    /// long-lived process the buffers would grow across requests
    /// (04-03-live-sessions.md, "Rules for one request in live mode").
    pub fn begin_turn(&mut self) {
        self.stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.stdout_tail.clear();
    }

    /// Read the next event of the stdout of the CLI. Every line rides into
    /// the stdout tail first (the failure detail needs it), then the line
    /// is parsed; lines without a JSON object are skipped with one
    /// warning, as today's proxy does.
    ///
    /// The line is read with `read_until(b'\n')` and decoded with
    /// `String::from_utf8_lossy`, like Python's `errors="replace"`: one
    /// line that is not UTF-8 becomes a line with replacement characters,
    /// which parses as no event and is skipped — the run continues.
    ///
    /// * returns - `Some` with one parsed event, or `None` at the end of
    ///   the output (the CLI has exited). A read error of the pipe comes as
    ///   the error item.
    pub async fn next_event(&mut self) -> Option<io::Result<(CliEventKind, Value)>> {
        loop {
            // The bytes up to the newline, whatever they decode to.
            let mut bytes = Vec::new();
            match self.stdout.read_until(b'\n', &mut bytes).await {
                Ok(0) => return None,
                Ok(_) => {
                    let mut line = String::from_utf8_lossy(&bytes).into_owned();
                    // The trailing newline is the frame; a `\r\n` writer
                    // loses the carriage return the same way.
                    while line.ends_with('\n') || line.ends_with('\r') {
                        line.pop();
                    }
                    self.stdout_tail.push(&line);
                    match parse_line(&line) {
                        Some((kind, value)) => return Some(Ok((kind, value))),
                        None => {
                            // Prose on stdout is a diagnostic, not an event.
                            tracing::warn!(
                                "non-json line on cli stdout: {}",
                                line.chars().take(200).collect::<String>()
                            );
                        }
                    }
                }
                Err(error) => return Some(Err(error)),
            }
        }
    }

    /// Wait for the exit of the process, then end every survivor of its
    /// process group (the shim, a grandchild), then join the drain task of
    /// stderr, so `stderr_text` afterwards sees every byte. The group ends
    /// after the exit is reaped, so the returned status is always the
    /// status of the CLI itself.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.signal_group(libc::SIGKILL);
        self.join_stderr().await;
        Ok(status)
    }

    /// Wait for the exit of the process, with a limit. When the limit is
    /// over, the process group gets SIGKILL, the process is waited for,
    /// and `None` comes back: the caller answers with its own failure
    /// shape.
    ///
    /// * `secs` - the limit of the wait, in seconds.
    pub async fn wait_with_timeout(&mut self, secs: u64) -> Option<ExitStatus> {
        match tokio::time::timeout(Duration::from_secs(secs), self.child.wait()).await {
            Ok(status) => {
                self.signal_group(libc::SIGKILL);
                self.join_stderr().await;
                status.ok()
            }
            Err(_elapsed) => {
                // The group gets SIGKILL; the wait after it reaps the
                // process so no zombie stays.
                self.signal_group(libc::SIGKILL);
                let _ = self.child.wait().await;
                self.join_stderr().await;
                None
            }
        }
    }

    /// Stop the process group: SIGKILL to the group, then wait. The group
    /// kill ends the CLI and everything it started (the shim, a
    /// grandchild), so no member survives to hold the stderr open (D27). A
    /// dropped handle also stops the CLI (`kill_on_drop`), but `stop`
    /// makes the ending explicit and reaps the process before the return.
    pub async fn stop(&mut self) {
        self.signal_group(libc::SIGKILL);
        // Without a group id (a pid the kernel did not report), the child
        // alone is killed through the runtime.
        if self.id == 0 {
            let _ = self.child.kill().await;
        }
        let _ = self.child.wait().await;
        self.join_stderr().await;
    }

    /// End the turn of a live session: SIGINT to the group first — the CLI
    /// ends its turn cleanly and the turn stays without a `result` — then,
    /// when the process is still alive after the grace, SIGKILL to the
    /// group and wait, so the caller returns in every case
    /// (04-03-live-sessions.md, "Timers": "End a turn: the proxy sends
    /// SIGINT. After 5 seconds it sends SIGKILL."). Ending a session
    /// without a turn stays `stop` (SIGKILL).
    ///
    /// * `grace_secs` - the seconds SIGINT has to end the process; the
    ///   production value is `TURN_INTERRUPT_GRACE_SECS`.
    pub async fn interrupt_and_stop(&mut self, grace_secs: u64) {
        self.signal_group(libc::SIGINT);
        match tokio::time::timeout(Duration::from_secs(grace_secs), self.child.wait()).await {
            // The SIGINT ended the process: reaped, the survivors of the
            // group are ended, and the drain task is joined for the
            // classification of the turn.
            Ok(_status) => {
                self.signal_group(libc::SIGKILL);
                self.join_stderr().await;
            }
            Err(_elapsed) => {
                // The process ignored SIGINT (or the grace was too short):
                // SIGKILL to the group, wait, and the caller returns.
                self.signal_group(libc::SIGKILL);
                let _ = self.child.wait().await;
                self.join_stderr().await;
            }
        }
    }

    /// The stderr text of the run so far. After a `wait`, `stop` or
    /// `wait_with_timeout` it holds every byte the CLI wrote.
    pub fn stderr_text(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .text()
    }

    /// The last stdout lines of the run, joined with newlines. After a wait
    /// it holds the tail of the whole run.
    pub fn stdout_tail_text(&self) -> String {
        self.stdout_tail.text()
    }

    /// The process id of the CLI, or 0 when the kernel gave none.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Send one signal to the process group of the CLI. `setpgid(0, 0)` in
    /// `pre_exec` made the CLI the leader of its own group, so the group id
    /// is the pid of the CLI and the signal reaches the shim and every
    /// grandchild the CLI started: they inherit the stderr of the CLI and
    /// hold its pipes open (D27).
    ///
    /// * `signal` - the signal number (`libc::SIGINT`, `libc::SIGKILL`).
    fn signal_group(&self, signal: i32) {
        // The group id was read once at start. Before the exit is reaped,
        // the pid cannot be reused, so the signal always reaches the right
        // group. After the reap the kernel may hand the pid out again; the
        // kill then lands only when a group with that id still has
        // members, and a reused pid leads a group only when its new owner
        // calls `setpgid` itself — a hazard the plan accepts for the group
        // kill (D27).
        if self.id > 0 {
            // SAFETY: `kill` sends one signal to one process group. It
            // reads no memory of this process and cannot race with the
            // runtime, which owns the child.
            unsafe {
                libc::kill(-(self.id as libc::pid_t), signal);
            }
        }
    }

    /// Wait for the drain task to finish. The task ends at the death of the
    /// process, so this returns at once after a wait. The wait is bounded:
    /// a grandchild that inherited the stderr of the CLI (in production:
    /// the shim) keeps the pipe open after the CLI died, and the wait for
    /// every byte must not hold the run hostage. Five seconds cover the
    /// normal case, where the write end closes with the group; after that
    /// the task is aborted and the classification works with what arrived.
    /// The option models the one-way state "joined" without a second flag.
    async fn join_stderr(&mut self) {
        if let Some(mut task) = self.stderr_task.take() {
            // The future of a `JoinHandle` can be polled through the
            // handle, so the timeout keeps the handle alive for the abort.
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }
}

/// The process groups of the running CLI processes, by their group id (the
/// pid of the CLI). The registry exists for the watchdog of the start:
/// `kill_on_drop` ends a CLI when its handle is dropped, but
/// `std::process::exit` drops no values — the watchdog ends every
/// registered group before the process exits, so no CLI survives the
/// proxy on the host.
static CLI_GROUPS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

impl Drop for CliProcess {
    fn drop(&mut self) {
        // The handle is gone: the watchdog must not signal this group
        // again. The members themselves end through `kill_on_drop` and the
        // group kills of `stop`, `interrupt_and_stop` and `wait`.
        if self.id > 0 {
            let pgid = self.id as i32;
            let mut groups = CLI_GROUPS.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(position) = groups.iter().position(|group| *group == pgid) {
                groups.swap_remove(position);
            }
        }
    }
}

/// Send SIGKILL to every registered CLI process group and clear the
/// registry. `main.rs` calls it in the watchdog before
/// `std::process::exit`: the exit drops no values, so `kill_on_drop` would
/// not run and a CLI that runs longer than the budget would survive the
/// proxy on the host.
pub fn end_all_cli_processes() {
    let mut groups = CLI_GROUPS.lock().unwrap_or_else(|p| p.into_inner());
    for pgid in groups.drain(..) {
        // SAFETY: `kill` sends one signal to one process group. It reads no
        // memory of this process.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

/// The token counters of a turn, as the turn line of the log reads them:
/// `in`, `out`, `cache_r`, `cache_w` (04-09-observability.md). The counters
/// are summed over the distinct message ids of the assistant events: all
/// events of one model response hold the same usage, and a sum over the
/// events would count a response with three blocks three times.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageTotals {
    /// Sum of `usage.input_tokens`.
    pub input: u64,
    /// Sum of `usage.output_tokens`.
    pub output: u64,
    /// Sum of `usage.cache_read_input_tokens`.
    pub cache_read: u64,
    /// Sum of `usage.cache_creation_input_tokens`.
    pub cache_write: u64,
}

impl UsageTotals {
    /// Add the four counters of one usage object. A missing or non-number
    /// field counts as zero: the CLI omits fields it does not know.
    ///
    /// * `usage` - the usage object of an assistant event or a stream
    ///   event.
    fn add_usage(&mut self, usage: &Value) {
        self.input += number_of(usage.get("input_tokens"));
        self.output += number_of(usage.get("output_tokens"));
        self.cache_read += number_of(usage.get("cache_read_input_tokens"));
        self.cache_write += number_of(usage.get("cache_creation_input_tokens"));
    }
}

/// A JSON number as `u64`, or zero for every other shape.
///
/// * `value` - the field of a usage object.
fn number_of(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_u64).unwrap_or(0)
}

/// One number of the `result event` line (04-09-observability.md): the
/// number as text, or `-` when the event does not hold it. The running
/// `total_cost_usd` and the four usage counters all come from the event
/// itself.
///
/// * `value` - the `total_cost_usd` field of a `result` event.
pub fn number_or_dash(value: Option<&Value>) -> String {
    match value.and_then(Value::as_f64) {
        Some(number) => number.to_string(),
        None => "-".to_string(),
    }
}

/// One usage counter of the `result event` line: the number as text, or
/// `-` when the event does not hold it.
///
/// * `value` - one field of the usage object of a `result` event.
fn result_usage_number(value: Option<&Value>) -> String {
    match value.and_then(Value::as_u64) {
        Some(number) => number.to_string(),
        None => "-".to_string(),
    }
}

/// The four usage counters of one `result` event, in the order the
/// `result event` line prints them (`in`, `out`, `cache_r`, `cache_w`):
/// the usage object the EVENT carries, which covers the whole CLI turn
/// (04-09-observability.md). A tracker's turn totals would repeat the
/// `turn ok` line by construction — they are scoped to the request turns
/// of one accepted continuation, while the event covers every model
/// response of the CLI turn.
///
/// * `result` - the parsed `result` event.
pub fn result_event_usage(result: &Value) -> [String; 4] {
    let usage = result.get("usage");
    [
        result_usage_number(usage.and_then(|usage| usage.get("input_tokens"))),
        result_usage_number(usage.and_then(|usage| usage.get("output_tokens"))),
        result_usage_number(usage.and_then(|usage| usage.get("cache_read_input_tokens"))),
        result_usage_number(usage.and_then(|usage| usage.get("cache_creation_input_tokens"))),
    ]
}

/// Whether the `result` event of a CLI turn says the turn FAILED. Two
/// shapes count (04-04-session-lifecycle.md, "Fallback reasons"): the
/// turn ran into an error (`is_error` is true), or the CLI named the
/// terminal reason (`terminal_reason` is `api_error`). The `subtype`
/// stays `success` even on the failed turn (the capture of 2026-12-17),
/// so it is no signal here. A flagged turn whose result is an error ends
/// with the proxy ending the CLI process at once — in live mode no exit
/// would come on its own — and the exit classifying the turn with the
/// buffers.
///
/// * `result` - the parsed `result` event.
pub fn result_is_error_turn(result: &Value) -> bool {
    result.get("is_error").and_then(Value::as_bool) == Some(true)
        || result.get("terminal_reason").and_then(Value::as_str) == Some("api_error")
}

/// The signal that ended a model response. The order follows the table of
/// 04-03-live-sessions.md: `message_stop` is the primary signal, the next
/// two are the fallbacks, and `result` ends the CLI turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndSignal {
    /// A `stream_event` with the inner type `message_stop`.
    MessageStop,
    /// A relay `tools/call`, when the response wrote no `stream_event`
    /// line at all. A pending stop is a `stream_event` of its response, so
    /// a call never ends its window as a fallback.
    ToolsCall,
    /// A `user` event with a `tool_result` for a relay `tool_use` id of the
    /// window: the CLI produced the result itself.
    UserResult,
    /// A `result` event: the CLI turn ended.
    Result,
}

impl EndSignal {
    /// The text of the `response end` debug line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MessageStop => "message_stop",
            Self::ToolsCall => "tools_call",
            Self::UserResult => "user_result",
            Self::Result => "result",
        }
    }
}

/// One outcome the tracker saw in the event stream. The runner matches the
/// signals in order; one event can carry more than one signal.
#[derive(Debug, Clone)]
pub enum TrackerSignal {
    /// A model response is complete: the blocks of the window, the usage of
    /// its first `assistant` event, and the signal that ended it.
    ResponseComplete {
        signal: EndSignal,
        blocks: Vec<Value>,
        usage: Value,
    },
    /// A `result` event: the CLI turn ended. The runner reads the cost of
    /// the turn from the event for the quota record.
    CliTurnEnded { result: Value },
    /// A `rate_limit_event`: the `rate_limit_info` object. The runner puts
    /// it into the quota record and keeps it for the classifier.
    RateLimitInfo(Value),
    /// The first `system` event with the subtype `init`. The route reads
    /// the MCP server states from it.
    SystemInit(Value),
    /// A `system` event with the subtype `compact_boundary`: the CLI
    /// compacted its history.
    Compacted,
    /// The CLI produced a `tool_result` for a relay call itself: a denial.
    /// It rides together with the `ResponseComplete` of the same event
    /// while the window still holds the response, and alone when the
    /// response is already complete (the documented order). The ids are
    /// the `tool_use_id`s of the `tool_result` blocks that answer a relay
    /// call of the last completed response — or of the window, when the
    /// response is not complete. The CLI also writes this event as the
    /// echo of every result the proxy delivers as an MCP answer, so the
    /// session loop checks the ids against its own result buffer: an id
    /// the buffer holds is the echo of a delivery and the session
    /// continues; an unknown id is a denial and the session ends with the
    /// reason `unrelayed`.
    DeniedCall { tool_use_ids: Vec<String> },
    /// An `assistant` event brought a further relay block of the last
    /// completed response: the response was already handed over, so the
    /// block arrived too late. The session of phase 2 ends with the reason
    /// `unrelayed`.
    LateRelayBlock { tool_use_id: String },
    /// An `assistant` event with `is_api_error_message`: the synthetic
    /// notice of an exhausted subscription or of another API error (the
    /// capture of 2026-12-17, CLI 2.1.345). The event is never a model
    /// answer; the session loop holds the response of the turn back and
    /// classifies the turn at the exit of the CLI, as the flat runner
    /// classifies a run (04-04, "Fallback reasons").
    ApiErrorMessage,
}

/// The state of one response window: the events of one model response,
/// between two end signals.
#[derive(Default)]
struct ResponseWindow {
    /// The content blocks of the `assistant` events with the message id of
    /// the window, in order.
    blocks: Vec<Value>,
    /// The usage of the first `assistant` event of the window.
    usage: Option<Value>,
    /// Whether the window wrote a `stream_event` line. The decision of the
    /// end signal is per window, not per process: one CLI can write
    /// responses with `stream_event` lines and responses without them.
    saw_stream_event: bool,
    /// The `message.id` of the response of the window, anchored at the
    /// `message_start` event when there is one, else at the first
    /// `assistant` event that carries one. The blocks of the window are
    /// the blocks of the `assistant` events with this id (D28).
    message_id: Option<String>,
    /// The number of `content_block_start` events of the window: the block
    /// count of D28. The window completes when it holds as many blocks.
    block_start_count: usize,
    /// Whether a relay `tools/call` was seen for this window. The call
    /// never ends a window that has `stream_event` lines (D28); it only
    /// marks that the stream of the window is over, so the count-met
    /// completion may fire before the `message_stop` line is read.
    stream_over: bool,
    /// Whether this window received a `message_start` of its own. A stop
    /// on a window without one, that holds no block, is the stale stop of
    /// a previous response and is discarded (D28).
    saw_message_start: bool,
    /// Whether the window saw its `message_stop` line — completing or
    /// pending. The quiet period of D32 does not arm after it: in the
    /// measured order of the real CLI (the raw captures of 2026-12-17)
    /// the echo of every block precedes the stop of its block, the call
    /// goes out at that stop, about 4 ms before the `message_stop`, and
    /// the `message_stop` follows the last stop — nothing of the response
    /// is written after it, so a pause there is a slow writer, not a CLI
    /// that is frozen at its call (the amendment of D32, 2026-12-17).
    message_stop_seen: bool,
    /// The number of `content_block_stop` events of the window. While it
    /// is below `block_start_count`, a content block of the window is
    /// open: the quiet period of D32 does not arm inside it, because a
    /// pause there is the argument streaming of the block (the real CLI's
    /// argument deltas pause above 100 ms), not the end of the stream
    /// (the amendment of D32, 2026-12-17).
    block_stop_count: usize,
}

impl ResponseWindow {
    /// True when the window collected nothing: no block and no usage.
    fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.usage.is_none()
    }

    /// Close the window: the next events start a new one.
    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// The pure state machine of the event stream of one CLI run: it applies
/// the rules of "End of a model response" (04-03-live-sessions.md) and
/// collects the blocks and the usage of the turn. No I/O happens here,
/// which makes the rules testable without a process; the runners feed the
/// events in and act on the signals.
///
/// The rule does not depend on the order of the events. A window that has
/// `stream_event` lines has a **block count**: the number of its
/// `content_block_start` events. The blocks of the window are the blocks
/// of the `assistant` events with the `message.id` of the window, anchored
/// at the `message_start` when there is one, else at the first `assistant`
/// event. The CLI can write one `assistant` event per content block or one
/// event with all blocks: the rule counts blocks, not events (D28).
///
/// * **`message_stop`** ends the window when it holds as many blocks as
///   the count says. When it holds fewer — or nothing at all — the stop is
///   **pending**, and the window completes at the `assistant` event that
///   makes the count, at a relay `tools/call` (which then only marks the
///   stream over), at a `result` event, at a `user` event, or at the next
///   `message_start`. Two stops are discarded, because the tracker must
///   not produce a completion without blocks and must not carry a stop
///   across responses: a pending stop whose window holds no block is
///   dropped at the next `message_start` (the next response starts
///   there), and a stop on a window without a `message_start` of its own
///   and without a block is discarded outright — it is the stale stop of
///   a previous response whose completion by the block count fired before
///   the stop line was read. A pending stop is also discarded at
///   `system/api_retry` (a stale stop of the dead attempt must not cut
///   the retried response at its first event).
/// * **A relay `tools/call` never ends a window that has `stream_event`
///   lines.** The call arrives on a second channel, and its position
///   between the lines of the stdout is not controlled — a completion at
///   the call returned too few blocks or no block in one run of ten. The
///   call only marks `stream_over` for the window; with the mark set, the
///   window completes when the count is met, with the signal `ToolsCall`
///   when no `message_stop` was seen, else `MessageStop`.
/// * **A window without `stream_event` lines** completes at the
///   `message_stop` as before, and a relay `tools/call` into its empty
///   window is **remembered** (D30): the window completes with the
///   remembered call at the first `assistant` event after it. Known limit
///   of the plan: without `stream_event` lines the proxy cannot see where
///   the response ends, so the completion carries the blocks of that one
///   event, and a further block of the same response falls into a new
///   window. A remembered call is DISCARDED when `stream_event` lines
///   arrive after it (rule 9 of the result buffer: a streamed window is
///   completed by the D28 rules alone, and the delivery call of the
///   answered exchange must not arm the window that follows), and is
///   discarded at a `result` event and at `system/api_retry`.
/// * **The quiet period** (D32) is the last resort: when a relay
///   `tools/call` was seen, and the window holds at least one block, and
///   the count is not met, 100 ms without a new line on stdout end the
///   window with the blocks that it holds. Since the amendment of
///   2026-12-17 (the local check against the real CLI) it applies only
///   before the `message_stop` of the window and while no content block
///   of the window is open: in the measured order of the real CLI (the
///   raw captures of 2026-12-17) the echo of every block precedes the
///   stop of its block, the call goes out at that stop, about 4 ms before
///   the `message_stop`, and the `message_stop` follows the last stop —
///   a pause after the stop, or inside an open block, is a slow writer,
///   not a CLI that is frozen at its call. A pending stop alone never
///   arms it — a healthy answer may pause after its `message_stop` line.
///   The runner or the session loop measures the time
///   (`needs_quiet_period`, `finish_window`); the tracker itself stays
///   without timers.
///
/// The tracker also remembers the relay `tool_use` ids and the message id
/// of the last completed response until `begin_turn`. A `user` event that
/// answers one of those ids after the completion signals the denial
/// (`DeniedCall`) alone — the session of phase 2 decides with its result
/// buffer whether the CLI denied a call or delivered a stored result. An
/// `assistant` event with an id that brings a further relay block of the
/// completed response signals `LateRelayBlock` for the block: the session
/// ends with the reason `unrelayed`.
pub struct ResponseTracker {
    window: ResponseWindow,
    /// The message ids whose usage the turn totals already count.
    counted_ids: HashSet<String>,
    /// The token counters of the turn, over the distinct ids.
    totals: UsageTotals,
    /// The usage of the last `message_start` merged with the last
    /// `message_delta`, as the passthrough path reports it.
    stream_usage: Value,
    /// Whether `system/init` arrived. It signals once per process, so the
    /// flag survives turns; `begin_turn` keeps it.
    init_seen: bool,
    /// Whether `system/api_retry` arrived: the next `message_start` or
    /// `assistant` event starts a new window, and the partial window that
    /// died with the API error is dropped.
    retry_pending: bool,
    /// A `message_stop` that did not complete its window: the window held
    /// fewer blocks than its count, or nothing at all. The window
    /// completes with the remembered stop at the `assistant` event that
    /// makes the count, at a `result`, at a `user` event, or at the next
    /// `message_start` (D28).
    stop_pending: bool,
    /// A relay `tools/call` that arrived before any `assistant` event of a
    /// window without `stream_event` lines (D30): the window completes
    /// with the remembered call at the first `assistant` event after it.
    call_pending: bool,
    /// The relay `tool_use` ids of the last completed response, until
    /// `begin_turn`. A `user` event that answers one of them after the
    /// completion signals the denial.
    completed_relay_ids: HashSet<String>,
    /// The message id of the last completed response, until `begin_turn`.
    /// An `assistant` event with this id that brings a further relay block
    /// signals `LateRelayBlock`.
    completed_message_id: Option<String>,
    /// The raw `message` object of the last `assistant` event: the built
    /// message keeps its other fields (the id and the model of the events).
    last_message: Option<Map<String, Value>>,
}

impl Default for ResponseTracker {
    fn default() -> Self {
        ResponseTracker {
            window: ResponseWindow::default(),
            counted_ids: HashSet::new(),
            totals: UsageTotals::default(),
            stream_usage: json!({}),
            init_seen: false,
            retry_pending: false,
            stop_pending: false,
            call_pending: false,
            completed_relay_ids: HashSet::new(),
            completed_message_id: None,
            last_message: None,
        }
    }
}

impl ResponseTracker {
    /// A tracker for one CLI run. `begin_turn` reuses the value for the
    /// next request turn of a live session.
    pub fn new() -> ResponseTracker {
        ResponseTracker::default()
    }

    /// Start the next request turn of a session: the window, the collected
    /// blocks, the usage of the turn, the pending marks and the ids of the
    /// last completed response are emptied. The state that lives longer
    /// than one turn stays: the `init` flag of the process. The
    /// stream-event decision needs no reset — it is per window.
    pub fn begin_turn(&mut self) {
        self.window.clear();
        self.counted_ids.clear();
        self.totals = UsageTotals::default();
        self.stream_usage = json!({});
        self.retry_pending = false;
        self.stop_pending = false;
        self.call_pending = false;
        self.completed_relay_ids.clear();
        self.completed_message_id = None;
        self.last_message = None;
    }

    /// Feed one event into the state machine.
    ///
    /// * `kind` - the kind of the line (`parse_line`).
    /// * `value` - the parsed JSON object of the line.
    ///
    /// Returns the signals in the order the runner should act on them.
    pub fn feed(&mut self, kind: CliEventKind, value: &Value) -> Vec<TrackerSignal> {
        let mut signals = Vec::new();
        match kind {
            CliEventKind::System => self.feed_system(value, &mut signals),
            CliEventKind::Assistant => self.feed_assistant(value, &mut signals),
            CliEventKind::StreamEvent => self.feed_stream_event(value, &mut signals),
            CliEventKind::User => self.feed_user(value, &mut signals),
            CliEventKind::Result => self.feed_result(value, &mut signals),
            CliEventKind::RateLimitEvent => {
                // The info object rides to the caller: the quota record and
                // the classifier both read it. An event without the field
                // carries nothing.
                if let Some(info) = value.get("rate_limit_info") {
                    signals.push(TrackerSignal::RateLimitInfo(info.clone()));
                }
            }
            // A type that a newer CLI added. The proxy must not stop on it.
            CliEventKind::Other => {}
        }
        signals
    }

    /// A `tools/call` of a relay tool arrived over the socket. Three cases
    /// (D28, D30):
    ///
    /// * The window has `stream_event` lines: the call **never** ends it —
    ///   the call comes over a second channel, and its position between
    ///   the lines of the stdout is not controlled. It only marks
    ///   `stream_over`, so the count-met completion may fire before the
    ///   `message_stop` line is read.
    /// * The window holds a response and wrote no `stream_event` line: the
    ///   fallback signal completes it with `ToolsCall`.
    /// * The window is still empty and wrote no `stream_event` line: the
    ///   call is remembered (D30), and the first `assistant` event after
    ///   it completes the window with the remembered call — a CLI frozen
    ///   at the call would hold the run until the deadline otherwise.
    pub fn feed_tools_call(&mut self) -> Vec<TrackerSignal> {
        if self.window.saw_stream_event {
            self.window.stream_over = true;
            return Vec::new();
        }
        if !self.window.is_empty() {
            let signals = vec![self.complete(EndSignal::ToolsCall)];
            self.window.clear();
            return signals;
        }
        self.call_pending = true;
        Vec::new()
    }

    /// True when the window holds at least one block and at least as many
    /// blocks as its `content_block_start` count: the count of D28 is met.
    fn count_is_met(&self) -> bool {
        !self.window.blocks.is_empty() && self.window.blocks.len() >= self.window.block_start_count
    }

    /// True when the quiet period of D32 applies to the window: a relay
    /// `tools/call` was seen (remembered or marked), the window holds at
    /// least one block, and the block count is not met — and, since the
    /// amendment of 2026-12-17, the window saw no `message_stop` of its
    /// own yet and no content block of it is open. After a seen
    /// `message_stop` nothing of the response is written anymore (the
    /// measured order of the real CLI), and inside an open block the
    /// stream is still running; neither is a CLI frozen at its call. A
    /// pending stop alone never arms the timer — a healthy answer
    /// may pause after its `message_stop` line, and the turn reaches its
    /// `result` or a `user` event without one. The runner or the session
    /// loop arms its timer while this holds — re-arming at every new line
    /// — and calls `finish_window` when the timer ends without a new
    /// line. The tracker itself stays without timers.
    pub fn needs_quiet_period(&self) -> bool {
        (self.call_pending || self.window.stream_over)
            && !self.window.blocks.is_empty()
            && !self.count_is_met()
            && !self.window.message_stop_seen
            && self.window.block_stop_count >= self.window.block_start_count
    }

    /// The last resort of D32: end the window with the blocks that it
    /// holds, with the fallback signal `ToolsCall`. A remembered call
    /// (D30) is consumed here too. The gate is the same rule that arms
    /// the timer of the caller (`needs_quiet_period`): only a window
    /// that a call was seen for, that holds at least one block, that saw
    /// no `message_stop` of its own, and that has no open block ends
    /// here — a pending stop alone, or a window without blocks, ends at
    /// its own end signals. The signal is always `ToolsCall`: since the
    /// amendment of D32 (2026-12-17) the gate excludes windows whose
    /// `message_stop` was seen, and a window whose stop went PENDING has
    /// seen it — so a stop can never wait for the quiet period, and the
    /// `MessageStop` branch a stop was once completed with here is gone.
    pub fn finish_window(&mut self) -> Vec<TrackerSignal> {
        if !self.needs_quiet_period() {
            return Vec::new();
        }
        self.stop_pending = false;
        self.call_pending = false;
        let signals = vec![self.complete(EndSignal::ToolsCall)];
        self.window.clear();
        signals
    }

    /// The token counters of the turn, over the distinct message ids.
    pub fn usage_totals(&self) -> UsageTotals {
        self.totals
    }

    /// Whether the process wrote its `system/init` event. The flat
    /// runners read it for the missing case of the check (D3): a first
    /// completion of a model response, or a `result` event, without one
    /// fails a run with relay tools. The flag survives turns of a live
    /// session; the runners see one run each.
    pub fn saw_init(&self) -> bool {
        self.init_seen
    }

    /// The usage of the passthrough path: the last `message_start` merged
    /// with the last `message_delta`.
    pub fn stream_usage(&self) -> UsageTotals {
        let mut totals = UsageTotals::default();
        totals.add_usage(&self.stream_usage);
        totals
    }

    /// The raw message object of the last `assistant` event. The message
    /// build keeps its other fields (the id and the model of the events).
    pub fn last_assistant_message(&self) -> Option<&Map<String, Value>> {
        self.last_message.as_ref()
    }

    /// `system` events: the first `init`, the compaction marker, and the
    /// retry marker of the API.
    fn feed_system(&mut self, value: &Value, signals: &mut Vec<TrackerSignal>) {
        let Some(event) = read_fields::<SystemEvent>(value) else {
            return;
        };
        match event.subtype.as_str() {
            // Only the first init is a signal: one process serves many
            // turns of a session.
            "init" if !self.init_seen => {
                self.init_seen = true;
                signals.push(TrackerSignal::SystemInit(value.clone()));
            }
            "compact_boundary" => signals.push(TrackerSignal::Compacted),
            // The CLI repeats an API request; the partial window is dropped
            // when the new attempt starts (at the next `message_start` or
            // `assistant` event). A stale pending stop or remembered call
            // of the dead attempt is discarded here: it would cut the
            // retried response at its first `assistant` event.
            "api_retry" => {
                self.stop_pending = false;
                self.call_pending = false;
                self.retry_pending = true;
            }
            _ => {}
        }
    }

    /// `assistant` events: the blocks and the usage of the window grow.
    /// The blocks of the window are the blocks of the events with the
    /// message id of the window (anchored at the `message_start` when
    /// there is one, else at the first event with an id); an event
    /// without an id belongs to the window it lands in. Two completion
    /// rules fire here:
    ///
    /// * A remembered call (D30) completes the window with the remembered
    ///   `ToolsCall` at the first `assistant` event after it.
    /// * With a pending stop or the `stream_over` mark of a call (D28),
    ///   the window completes when it holds as many blocks as its
    ///   `content_block_start` count — the signal is `MessageStop` when a
    ///   stop was seen, else `ToolsCall`. The count is load-bearing: the
    ///   CLI can write one event per content block, and a completion at
    ///   the first event would cut the others off.
    fn feed_assistant(&mut self, value: &Value, signals: &mut Vec<TrackerSignal>) {
        // The synthetic notice of an exhausted subscription rides as a
        // normal `assistant` event (04-04, "Fallback reasons", the capture
        // of 2026-12-17): `is_api_error_message` marks it as an error
        // notice, never a model answer. The signal goes out FIRST, so the
        // loop holds whatever this event completes — the loop waits for
        // the exit of the CLI and classifies the turn as the flat runner
        // does. The window processing below stays: the text of the notice
        // is the response that the conservative end (a clean exit without
        // a limit classification) still delivers.
        if value.get("is_api_error_message").and_then(Value::as_bool) == Some(true) {
            signals.push(TrackerSignal::ApiErrorMessage);
        }
        // A new attempt after `system/api_retry` starts a new window here.
        // The marks of the dead attempt are already discarded at the
        // `api_retry` line; the reset below is the second half of the rule.
        if self.retry_pending {
            self.window.clear();
            self.retry_pending = false;
        }
        let Some(event) = read_fields::<AssistantEvent>(value) else {
            return;
        };
        // A null or absent content is an empty content list (the empty
        // reply of the contract; the route retries it).
        let content = event.message.content.clone().unwrap_or_default();
        // A further relay block of the completed response arrives too
        // late. The check runs before any window mutation and before the
        // remembered-call completion: the block belongs to the response
        // that was already handed over, so it must not anchor the new
        // window, must not ride into a completion, and must not consume a
        // remembered call — the probe of the review completed a new window
        // with `tools_call` and replaced the expected call. The signal
        // ends the session with the reason `unrelayed`. Both ids must be
        // present: an event without an id cannot be attributed to the
        // completed response.
        if let (Some(event_id), Some(completed_id)) =
            (&event.message.id, &self.completed_message_id)
            && event_id == completed_id
        {
            let mut late = false;
            for block in &content {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name.starts_with(relay::RELAY_PREFIX))
                {
                    late = true;
                    signals.push(TrackerSignal::LateRelayBlock {
                        tool_use_id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    });
                }
            }
            if late {
                return;
            }
        }
        // The insert answers whether the id is new; the usage of a response
        // counts once, whatever the number of its block events. An event
        // without an id has no group and does not enter the totals.
        if let Some(id) = &event.message.id
            && self.counted_ids.insert(id.clone())
        {
            self.totals.add_usage(&event.message.usage);
        }
        self.last_message = value.get("message").and_then(Value::as_object).cloned();
        // The window anchors its message id at the `message_start` when
        // there is one; the first `assistant` event with an id anchors it
        // otherwise.
        if self.window.message_id.is_none() && event.message.id.is_some() {
            self.window.message_id = event.message.id.clone();
        }
        // An event belongs to the window when it carries the id of the
        // window or no id at all; the blocks of a foreign id are not part
        // of this response.
        let belongs = event.message.id.is_none() || event.message.id == self.window.message_id;
        if self.window.usage.is_none() {
            // The first usage object of the window is the usage of the
            // response; a null becomes an empty object for the message
            // build.
            self.window.usage = Some(if event.message.usage.is_null() {
                json!({})
            } else {
                event.message.usage.clone()
            });
        }
        if belongs {
            self.window.blocks.extend(content.iter().cloned());
        }
        // D30: the first `assistant` event after a remembered call
        // completes the window with the remembered call. Known limit of the
        // plan: without `stream_event` lines the proxy cannot see where the
        // response ends, so this completion carries the blocks of this one
        // event, and a further block of the same response falls into a new
        // window.
        if self.call_pending {
            self.call_pending = false;
            signals.push(self.complete(EndSignal::ToolsCall));
            self.window.clear();
            return;
        }
        // D28: a pending stop or the `stream_over` mark of a call
        // completes the window at the event that makes the count. The
        // blocks of this event ride into the completion.
        if (self.stop_pending || self.window.stream_over) && self.count_is_met() {
            let signal = if self.stop_pending {
                EndSignal::MessageStop
            } else {
                EndSignal::ToolsCall
            };
            self.stop_pending = false;
            signals.push(self.complete(signal));
            self.window.clear();
        }
    }

    /// `stream_event` lines: the per-window stream flag, the block count
    /// of D28, the anchoring of the message id at the `message_start`, the
    /// usage of the passthrough path, and the primary end signal
    /// `message_stop`.
    fn feed_stream_event(&mut self, value: &Value, signals: &mut Vec<TrackerSignal>) {
        // A remembered call (D30) is discarded when the window turns out
        // to have `stream_event` lines (rule 9 of the result buffer). The
        // streamed window is completed by the D28 rules alone, and the
        // call that arrives between the responses — the delivery of the
        // answered exchange — must not arm it: in the order of the real
        // CLI each echo comes before the stop of its block, so the mark
        // from a remembered call met the count at the FIRST echo and a
        // follow-up with two blocks came back with one.
        self.call_pending = false;
        self.window.saw_stream_event = true;
        let inner_type = value
            .get("event")
            .and_then(|event| event.get("type"))
            .and_then(Value::as_str);
        // D28: the next `message_start` ends a window whose stop is
        // pending, with the blocks that it holds at that moment — unless
        // it holds none: a pending stop with no block is the leftover of
        // an empty response, and the next response starts here. The
        // tracker drops it instead of producing a completion without
        // blocks. (A stop pending and a retry pending cannot coexist — the
        // retry discards the stop — so the reset below always runs on the
        // fresh window.)
        if inner_type == Some("message_start") && self.stop_pending {
            self.stop_pending = false;
            if !self.window.blocks.is_empty() {
                signals.push(self.complete(EndSignal::MessageStop));
            }
            self.window.clear();
        }
        // A new attempt after `system/api_retry` starts a new window at the
        // `message_start` of the repeated API request.
        if inner_type == Some("message_start") && self.retry_pending {
            self.window.clear();
            self.retry_pending = false;
            // The clear above reset the flag, and the `message_start` IS a
            // `stream_event` of the new window: without this line, the
            // fallback (`ToolsCall`) would fire for a response that does
            // write stream events.
            self.window.saw_stream_event = true;
        }
        // D28: the `message_start` anchors the message id of the window.
        if inner_type == Some("message_start")
            && self.window.message_id.is_none()
            && let Some(id) = value
                .get("event")
                .and_then(|event| event.get("message"))
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
        {
            self.window.message_id = Some(id.to_string());
        }
        // D28: this window has a `message_start` of its own. A later stop
        // on it is the stop of this response, not a stale one.
        if inner_type == Some("message_start") {
            self.window.saw_message_start = true;
        }
        // The usage of the passthrough path: the last `message_start` and
        // the last `message_delta` merge into one object, as today's proxy
        // merges its `last_usage` dict.
        if inner_type == Some("message_start")
            && let Some(usage) = value
                .get("event")
                .and_then(|event| event.get("message"))
                .and_then(|message| message.get("usage"))
        {
            merge_usage(&mut self.stream_usage, usage);
        }
        if inner_type == Some("message_delta")
            && let Some(usage) = value.get("event").and_then(|event| event.get("usage"))
        {
            merge_usage(&mut self.stream_usage, usage);
        }
        // D28: the window counts its `content_block_start` events.
        if inner_type == Some("content_block_start") {
            self.window.block_start_count += 1;
        }
        // The stop of one block: the block is closed. The quiet period of
        // D32 does not arm while a block of the window is still open (the
        // amendment of 2026-12-17): a pause inside an open block is the
        // argument streaming of that block.
        if inner_type == Some("content_block_stop") {
            self.window.block_stop_count += 1;
        }
        // The primary end signal. The window completes when it holds as
        // many blocks as its count says — a window without `stream_event`
        // lines has a count of zero, so it completes as before. When the
        // window holds fewer blocks, or nothing at all, the stop is
        // pending: the window completes at the `assistant` event that
        // makes the count, at a `result`, at a `user` event, or at the
        // next `message_start`. The tracker must not produce a completion
        // without blocks from a race, which is why an empty window waits.
        //
        // A stop on a window that has no `message_start` of its own and
        // holds no block is the stale stop of a previous response — the
        // completion by the block count fired before this line was read —
        // and is discarded: no pending stop, no completion, no signal.
        if is_message_stop(value) {
            if !self.window.saw_message_start && self.window.blocks.is_empty() {
                return;
            }
            // The stop of this window was seen — completing or pending.
            // The quiet period of D32 does not arm after it (the
            // amendment of 2026-12-17): in the measured order of the real
            // CLI nothing of the response is written after its
            // `message_stop`, so a pause there is a slow writer, not a
            // CLI that is frozen at its call. A stale stop does not set
            // the flag: it lands on a fresh window and must not disarm
            // the response that follows in it.
            self.window.message_stop_seen = true;
            if self.count_is_met() {
                signals.push(self.complete(EndSignal::MessageStop));
                self.window.clear();
            } else {
                self.stop_pending = true;
            }
        }
    }

    /// `user` events: the CLI wrote a `tool_result` for a relay call. The
    /// signal names the ids that answer a relay call — the session loop
    /// tells a denial from the echo of a delivery against its own result
    /// buffer. Two cases exist:
    ///
    /// * The window still holds the response (the denial arrived before any
    ///   end signal): the signal rides together with the completion, which
    ///   carries the signal `user_result`.
    /// * The response is already complete (the documented order: the tool
    ///   runs after the `message_stop` that completed the window): the
    ///   tracker answers `tool_result`s for relay ids of the last
    ///   completed response with the denial signal alone.
    fn feed_user(&mut self, value: &Value, signals: &mut Vec<TrackerSignal>) {
        // D28 (d): a `user` event completes a pending-stop window with the
        // remembered stop. The completion comes first, so the denial logic
        // below reads the ids of the freshly completed response.
        if self.stop_pending {
            self.stop_pending = false;
            signals.push(self.complete(EndSignal::MessageStop));
            self.window.clear();
        }
        let result_ids = user_tool_result_ids(value);
        // The ids that answer a relay call of the window, when the
        // response is not complete yet.
        let window_ids = relay_tool_use_ids(&self.window.blocks);
        let window_answered: Vec<String> = result_ids
            .iter()
            .filter(|id| window_ids.contains(*id))
            .cloned()
            .collect();
        if !window_answered.is_empty() {
            signals.push(TrackerSignal::DeniedCall {
                tool_use_ids: window_answered,
            });
            signals.push(self.complete(EndSignal::UserResult));
            self.window.clear();
            return;
        }
        // The ids that answer a relay call of the last completed response:
        // a denial, or the echo of a delivery — the session loop decides.
        let completed_answered: Vec<String> = result_ids
            .iter()
            .filter(|id| self.completed_relay_ids.contains(*id))
            .cloned()
            .collect();
        if !completed_answered.is_empty() {
            signals.push(TrackerSignal::DeniedCall {
                tool_use_ids: completed_answered,
            });
        }
    }

    /// `result` events: the CLI turn ends. Two completions can fire:
    ///
    /// * A pending stop (D28 c): the window completes with the remembered
    ///   stop — the stream of the response ended, whatever arrived since.
    /// * A window that still holds a response completes with the signal
    ///   `result` — after a `message_stop` the window is empty and only
    ///   the turn ends.
    ///
    /// A remembered call (D30) is discarded here: the turn is over, and no
    /// `assistant` event of its window will arrive.
    fn feed_result(&mut self, value: &Value, signals: &mut Vec<TrackerSignal>) {
        if self.stop_pending {
            self.stop_pending = false;
            signals.push(self.complete(EndSignal::MessageStop));
        }
        self.call_pending = false;
        if !self.window.is_empty() {
            signals.push(self.complete(EndSignal::Result));
        }
        signals.push(TrackerSignal::CliTurnEnded {
            result: value.clone(),
        });
        self.window.clear();
    }

    /// Take the window as one completed response. The relay calls and the
    /// message id of the completed response stay known until `begin_turn`,
    /// so a `user` event that answers one of the calls after the
    /// completion still signals the denial, and a further relay block of
    /// the same response signals `LateRelayBlock`.
    fn complete(&mut self, signal: EndSignal) -> TrackerSignal {
        self.completed_relay_ids = relay_tool_use_ids(&self.window.blocks);
        self.completed_message_id = self.window.message_id.clone();
        TrackerSignal::ResponseComplete {
            signal,
            blocks: std::mem::take(&mut self.window.blocks),
            usage: self.window.usage.take().unwrap_or_else(|| json!({})),
        }
    }
}

/// Merge one usage object into a target object: the keys of the source
/// overwrite the target, the others stay (the dict update of today's
/// proxy).
///
/// * `target` - the merged usage object.
/// * `source` - the usage object of a `message_start` or `message_delta`.
fn merge_usage(target: &mut Value, source: &Value) {
    let (Some(target), Some(source)) = (target.as_object_mut(), source.as_object()) else {
        return;
    };
    for (key, value) in source {
        target.insert(key.clone(), value.clone());
    }
}

/// The `tool_use` ids of the relay calls in a content list: the blocks
/// whose name carries the relay prefix.
///
/// * `blocks` - the content blocks of a response window.
fn relay_tool_use_ids(blocks: &[Value]) -> HashSet<String> {
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter(|block| {
            block
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with(relay::RELAY_PREFIX))
        })
        .filter_map(|block| block.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// The `tool_use` ids of the `tool_result` blocks in a `user` event.
///
/// * `event` - the parsed `user` line.
fn user_tool_result_ids(event: &Value) -> Vec<String> {
    event
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        .filter_map(|block| {
            block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// Build the message of the contract from a completed response: the fields
/// of the last `assistant` event's message stay (the id and the model of
/// the events, and every other field the CLI added), the content becomes
/// the blocks of the window, and the stop reason is filled by
/// `anthropic::fill_stop_reason`.
///
/// * `tracker` - the tracker of the run, for the last assistant message.
/// * `blocks` - the content blocks of the completed response.
/// * `usage` - the usage of the completed response.
pub fn build_collected_message(
    tracker: &ResponseTracker,
    blocks: Vec<Value>,
    usage: Value,
) -> Value {
    let mut message = tracker
        .last_assistant_message()
        .cloned()
        .unwrap_or_default();
    // A message without an id gets `msg_` plus 24 hex characters, as today.
    let id = match message.get("id").and_then(Value::as_str) {
        Some(id) => id.to_string(),
        None => format!("msg_{}", &Uuid::new_v4().simple().to_string()[..24]),
    };
    message.insert("id".to_string(), json!(id));
    message.insert("type".to_string(), json!("message"));
    message.insert("role".to_string(), json!("assistant"));
    if !message.contains_key("model") {
        // The model of the events; without one the field stays empty, as
        // today's synthetic SSE builds it.
        message.insert("model".to_string(), json!(""));
    }
    message.insert("content".to_string(), Value::Array(blocks));
    // The CLI sends a null stop reason; `fill_stop_reason` decides between
    // `end_turn` and `tool_use` below.
    message.insert("stop_reason".to_string(), Value::Null);
    message.insert("stop_sequence".to_string(), Value::Null);
    message.insert("usage".to_string(), usage);
    let mut value = Value::Object(message);
    anthropic::fill_stop_reason(&mut value);
    value
}

/// The result of one flat collect run: the message of the contract, the
/// token counters of the turn, the time of the run, and the signal that
/// ended the response.
#[derive(Debug)]
pub struct FlatRun {
    /// The assistant message in the shape of the contract
    /// (`fill_stop_reason` has filled the stop reason).
    pub message: Value,
    /// The token counters over the distinct message ids of the run.
    pub usage: UsageTotals,
    /// The time from before the spawn to the return, in seconds.
    pub duration_secs: f64,
    /// The signal that completed the returned response.
    pub end_signal: EndSignal,
}

/// Assemble the `FlatRun` of a returned response.
///
/// * `tracker` - the tracker of the run, for the usage totals.
/// * `message` - the built message of the contract.
/// * `signal` - the signal that completed the response.
/// * `started` - the moment before the spawn.
fn flat_run(
    tracker: &ResponseTracker,
    message: Value,
    signal: EndSignal,
    started: Instant,
) -> FlatRun {
    FlatRun {
        usage: tracker.usage_totals(),
        duration_secs: started.elapsed().as_secs_f64(),
        message,
        end_signal: signal,
    }
}

/// Pull the quota side effects of one event into the record of the
/// credential — the one place for the two calls that every runner and the
/// session loop of phase 2 need:
///
/// * A `rate_limit_event` updates the five rate-limit fields and
///   `last_event_at` of the record.
/// * A `result` event adds the cost of its CLI turn to the record. The cost
///   of a turn is the `total_cost_usd` of its `result` event minus the
///   `total_cost_usd` of the previous `result` event of the same process
///   (`last_total`): in streaming input mode the total runs for the whole
///   process, so only the difference is the cost of the turn. The first
///   `result` event of a run uses `0.0` as the previous value.
///
/// A write error is logged and does not fail the run. A field of another
/// form (a total that is not a number) adds nothing and leaves
/// `last_total` where it is.
///
/// * `quota` - the quota record of the credential.
/// * `kind` - the kind of the event (`parse_line`).
/// * `value` - the parsed event line.
/// * `last_total` - the running cost total of the process; the function
///   advances it to every number total it sees.
pub fn ingest_event(quota: &Quota, kind: CliEventKind, value: &Value, last_total: &mut f64) {
    match kind {
        CliEventKind::RateLimitEvent => {
            if let Some(event) = read_fields::<RateLimitEvent>(value)
                && let Err(error) = quota.update_rate_limit(&event.rate_limit_info)
            {
                tracing::warn!("the quota record did not update: {error}");
            }
        }
        CliEventKind::Result => {
            if let Some(event) = read_fields::<ResultEvent>(value)
                && let Some(total) = event.total_cost_usd.as_f64()
            {
                let delta = total - *last_total;
                *last_total = total;
                if delta > 0.0
                    && let Err(error) = quota.add_cost(delta)
                {
                    tracing::warn!("the quota record did not update: {error}");
                }
            }
        }
        // The other kinds carry no quota side effect.
        _ => {}
    }
}

/// Run the collect path of flat mode: one CLI process, one stdin line, the
/// complete response. The route calls it for a non-stream request and for
/// `stream: true` with tools. It writes no log line of a request: the
/// numbers come back for the turn line of the route.
///
/// * `spawn` - the spawn inputs of the CLI process (with the run timeout).
/// * `stdin_line` - the first user turn as one JSON line
///   (`transcript::first_user_line`), with or without its trailing
///   newline; `write_line` frames it with exactly one newline on the
///   wire.
/// * `has_relay_tools` - whether the request carries relay tools. A relay
///   call in the response then stops the CLI at the end of the response.
/// * `credential` - the credential of the request: its quota record gets
///   the `rate_limit_event`s and the cost of the `result` event.
/// * `relay_calls` - the receiving end of the channel of the relay socket.
///   Every message means "the CLI sent a `tools/call` to the relay socket";
///   the runner feeds each one into `tracker.feed_tools_call()`, the
///   fallback end signal of a window without `stream_event`s. The route
///   hands the sender to the socket task; a closed channel (the run has no
///   socket) is fine and is only ever waited on until it closes once.
///
/// Returns the run, or the classified failure of the run, or the 503 when
/// the CLI could not start. A `result` event does not end the run on its
/// own: the runner waits for the exit and answers the classified failure
/// when the exit code is not 0 — the collected response only on exit 0.
/// The route owns the empty-reply retry. The whole
/// run is bounded by `spawn.timeout_secs`: when the deadline passes, the
/// CLI is stopped (SIGKILL) and the run is classified with the return code
/// -9, the real duration and the buffers of the run. Dropping the returned
/// future also stops the CLI (`kill_on_drop`).
pub async fn run_flat_collect(
    spawn: &CliSpawnConfig,
    stdin_line: &str,
    has_relay_tools: bool,
    credential: &Credential,
    relay_calls: mpsc::Receiver<()>,
) -> Result<FlatRun, ApiError> {
    let quota = &credential.quota;
    // The time of the run starts before the spawn.
    let started = Instant::now();
    let mut process =
        CliProcess::start(spawn).map_err(|error| ApiError::CliUnavailable(error.to_string()))?;
    let mut tracker = ResponseTracker::new();
    if let Err(error) = process.write_line(stdin_line).await {
        // The CLI died before reading the stdin line; the event loop below
        // reads the exit and classifies the run with its output.
        tracing::warn!("the stdin line did not reach the CLI: {error}");
    }
    process.close_stdin();

    // The `rate_limit_info` of the last `rate_limit_event` of this run, for
    // the classifier.
    let mut run_rate_limit: Option<Value> = None;
    // The last complete response: the message and the signal that ended it.
    // `CliTurnEnded` returns it.
    let mut last_complete: Option<(Value, EndSignal)> = None;
    // The running cost total of the process, for `ingest_event`.
    let mut last_total = 0.0f64;
    // `None` once the channel is closed: the select below then waits on the
    // stdout of the CLI alone, and the closed channel cannot busy the loop.
    let mut relay_calls = Some(relay_calls);
    // The deadline of the whole run, from its start.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(spawn.timeout_secs);

    // One step of the event loop: an event of the CLI, a relay call from
    // the socket, the quiet period of D32, or the end of the output.
    enum Step {
        Event(CliEventKind, Value),
        RelayCall,
        Quiet,
        Ended,
    }

    // The event loop and the wait of the exit, bounded by the deadline. On
    // a timeout the block is cancelled (its borrows end) and the CLI is
    // stopped below.
    let bounded = async {
        // The quiet period of D32: armed while a relay call was seen and
        // the window holds at least one block whose count is not met;
        // every new line re-arms it. Since the amendment of 2026-12-17 it
        // does not arm after a seen `message_stop` or inside an open
        // block. A pending stop alone never arms it — a healthy answer
        // may pause after its `message_stop` line. Disarmed — the arm is
        // skipped, the future idles — when the window holds nothing to
        // finish, so a CLI that thinks between two lines never fires it.
        let quiet = tokio::time::sleep(Duration::from_millis(QUIET_PERIOD_MS));
        tokio::pin!(quiet);
        let mut quiet_armed = false;
        'events: loop {
            let step = tokio::select! {
                // Biased, with the stdout of the CLI first: when a line and
                // the quiet timer are ready in the same poll, the line
                // always wins, and the response keeps every block it holds.
                biased;
                event = process.next_event() => match event {
                    Some(Ok((kind, value))) => Step::Event(kind, value),
                    // End of the output or a broken pipe: the exit
                    // below classifies the run with what arrived.
                    _ => Step::Ended,
                },
                call = async {
                    match relay_calls.as_mut() {
                        Some(rx) => rx.recv().await,
                        // The channel is closed: no more calls arrive, and
                        // the arm idles until the loop ends.
                        None => std::future::pending().await,
                    }
                } => match call {
                    Some(()) => Step::RelayCall,
                    None => {
                        relay_calls = None;
                        continue;
                    }
                },
                _ = &mut quiet, if quiet_armed => Step::Quiet,
            };
            let signals = match step {
                Step::Ended => break,
                // The CLI asked for a tool result over the relay socket.
                // The tracker rule decides the end signal; no event feeds
                // the quota record here.
                Step::RelayCall => tracker.feed_tools_call(),
                // D32: the quiet period ended without a new line. The
                // window completes with the blocks that it holds, and the
                // response is complete as it stands — the run returns it
                // and stops the CLI (the turn never reached its `result`).
                Step::Quiet => {
                    let mut finished = tracker.finish_window();
                    if let Some(TrackerSignal::ResponseComplete {
                        signal: end,
                        blocks,
                        usage,
                    }) = finished.pop()
                    {
                        // The quiet period ended the window: a first
                        // completion too, so the no-init case of the check
                        // applies before the response goes out.
                        if let Some(message) =
                            missing_init_problem(has_relay_tools, tracker.saw_init())
                        {
                            process.stop().await;
                            return Err(ApiError::Upstream(message));
                        }
                        let message = build_collected_message(&tracker, blocks, usage);
                        process.stop().await;
                        return Ok(flat_run(&tracker, message, end, started));
                    }
                    finished
                }
                Step::Event(kind, value) => {
                    // The quota side effects of the event live in one
                    // function (task of the phase review); the signals
                    // below stay for the run's own rate-limit info and the
                    // response handling.
                    ingest_event(quota, kind, &value, &mut last_total);
                    tracker.feed(kind, &value)
                }
            };
            for signal in signals {
                match signal {
                    TrackerSignal::RateLimitInfo(info) => {
                        // The record is updated by `ingest_event`; the
                        // run keeps the info for the classifier.
                        run_rate_limit = Some(info.clone());
                    }
                    TrackerSignal::ResponseComplete {
                        signal,
                        blocks,
                        usage,
                    } => {
                        // The missing case of the check (D3): a first
                        // completion of a model response without any
                        // `system/init`. The init is the first event of a
                        // healthy CLI; a run that completes without one
                        // never reported its MCP servers.
                        if let Some(message) =
                            missing_init_problem(has_relay_tools, tracker.saw_init())
                        {
                            process.stop().await;
                            return Err(ApiError::Upstream(message));
                        }
                        // The relay decision reads the blocks; the message
                        // build consumes them.
                        let relay = has_relay_tools && relay::message_has_relay_calls(&blocks);
                        let message = build_collected_message(&tracker, blocks, usage);
                        if relay && matches!(signal, EndSignal::MessageStop | EndSignal::ToolsCall)
                        {
                            // The model wants to act. In flat mode the proxy
                            // does not answer the calls: the run is over here,
                            // and the caller executes every block.
                            process.stop().await;
                            return Ok(flat_run(&tracker, message, signal, started));
                        }
                        if matches!(signal, EndSignal::UserResult) {
                            // The CLI produced the result itself; the response
                            // with the relay calls goes to the caller as it is
                            // (the `DeniedCall` signal rode with the same
                            // event, for the log line of the route).
                            return Ok(flat_run(&tracker, message, signal, started));
                        }
                        last_complete = Some((message, signal));
                    }
                    TrackerSignal::CliTurnEnded { result } => {
                        // The debug line of the `result` event
                        // (04-09-observability.md): the numbers of the event
                        // itself — the running cost total and the usage of
                        // the whole CLI turn. A flat run has no session, so
                        // `sess` stays `-`; the observation O7 compares these
                        // lines with the `turn ok` lines.
                        let [input, output, cache_read, cache_write] = result_event_usage(&result);
                        tracing::debug!(
                            "result event sess=- cost_usd={} in={} out={} cache_r={} cache_w={}",
                            number_or_dash(result.get("total_cost_usd")),
                            input,
                            output,
                            cache_read,
                            cache_write
                        );
                        // The missing case of the check at the `result`
                        // event: a turn that ends without an init and
                        // without a completion the first check could ride
                        // on (an empty window at the `result`).
                        if let Some(message) =
                            missing_init_problem(has_relay_tools, tracker.saw_init())
                        {
                            process.stop().await;
                            return Err(ApiError::Upstream(message));
                        }
                        // The cost of the turn went into the quota record
                        // through `ingest_event` at the event itself.
                        // Stop reading and go to the wait of the exit: the
                        // exit code decides, whatever the `result` event
                        // said. A `result` event alone is not a success —
                        // the Python proxy answers the failure of a run
                        // whose exit code is not 0 (`claude exit <code>`,
                        // 04-02-behavior-parity.md, "Failure mapping").
                        break 'events;
                    }
                    // The check at the init event (D3) for a run with
                    // relay tools: a server that is not connected leaves
                    // the model without its tool, so the run fails here
                    // instead of answering without the calls of the
                    // caller. A run without tools takes no check.
                    TrackerSignal::SystemInit(value) => {
                        if has_relay_tools && let Some(message) = relay_init_problem(&value) {
                            process.stop().await;
                            return Err(ApiError::Upstream(message));
                        }
                    }
                    // The route and the session act on these signals; the
                    // collect path does not. The API-error notice needs no
                    // action here either: a failed run is classified at
                    // the exit with the buffers, whatever rode in as an
                    // `assistant` event.
                    TrackerSignal::Compacted
                    | TrackerSignal::DeniedCall { .. }
                    | TrackerSignal::LateRelayBlock { .. }
                    | TrackerSignal::ApiErrorMessage => {}
                }
            }
            // Arm or disarm the quiet period for the state the step left
            // the window in. Every new line (and every call) re-arms it;
            // a window with nothing to finish disarms it.
            if tracker.needs_quiet_period() {
                quiet
                    .as_mut()
                    .set(tokio::time::sleep(Duration::from_millis(QUIET_PERIOD_MS)));
                quiet_armed = true;
            } else {
                quiet_armed = false;
            }
        }

        // The output ended: wait for the exit of the CLI. `wait` joins the
        // stderr drain task, so the classification sees every byte.
        let status = process.wait().await.map_err(|error| {
            ApiError::Upstream(format!("the exit of the CLI was not readable: {error}"))
        })?;
        let duration_secs = started.elapsed().as_secs_f64();
        let code = exit_code(&status);
        if code != 0 {
            return Err(classify_failure(
                None,
                code,
                duration_secs,
                &process.stderr_text(),
                &process.stdout_tail_text(),
                run_rate_limit.as_ref(),
                quota.retry_after_secs(),
            ));
        }
        // Exit 0 with a complete response but without a `result` event: the
        // response is returned, as today's proxy returns its final assistant
        // message.
        if let Some((message, signal)) = last_complete {
            return Ok(flat_run(&tracker, message, signal, started));
        }
        Err(classify_failure(
            Some("no assistant message produced"),
            code,
            duration_secs,
            &process.stderr_text(),
            &process.stdout_tail_text(),
            run_rate_limit.as_ref(),
            quota.retry_after_secs(),
        ))
    };

    match tokio::time::timeout_at(deadline, bounded).await {
        Ok(result) => result,
        // The deadline passed: the CLI is killed (SIGKILL) and the run is
        // classified with the return code -9 — the negated signal number,
        // the way a SIGKILLed child is reported. The buffers of the run
        // (the stderr and the stdout tail) ride into the evidence.
        Err(_elapsed) => {
            process.stop().await;
            Err(classify_failure(
                None,
                -9,
                started.elapsed().as_secs_f64(),
                &process.stderr_text(),
                &process.stdout_tail_text(),
                run_rate_limit.as_ref(),
                quota.retry_after_secs(),
            ))
        }
    }
}

/// One SSE chunk of the passthrough path: the inner event of a
/// `stream_event` line as `event: <type>\ndata: <json>\n\n`.
///
/// * `value` - the parsed `stream_event` line.
///
/// `None` when the line has no inner event with a type (a partial form the
/// CLI wrote; nothing is sent, as today).
fn sse_chunk(value: &Value) -> Option<Bytes> {
    let inner = value.get("event")?;
    let inner_type = inner.get("type")?.as_str()?;
    let data = serde_json::to_string(inner).unwrap_or_else(|_| "{}".to_string());
    Some(Bytes::from(format!(
        "event: {inner_type}\ndata: {data}\n\n"
    )))
}

/// How the body of a passthrough response ended. The generator knows it
/// first, when its last item is written; the route learns it through the
/// outcome of `Passthrough` and turns it into the turn line of the log.
#[derive(Debug, Clone)]
pub enum PassthroughEnd {
    /// Every byte of the response was written (`message_stop` arrived, or
    /// the CLI ended its stream on its own).
    Ok,
    /// The body ended with the SSE `error` event of the contract — a
    /// failure after the first byte, or the run deadline. The status is
    /// the HTTP status of that failure (429 for a rate limit, 502 for
    /// everything else) and the detail is the message of the error event.
    Failed { status: u16, detail: String },
}

/// The outcome of a passthrough body, sent once when the body ends. The
/// route cannot log the turn line after the body — its handler has long
/// returned — so the generator completes this value and a small task of
/// the route writes the line from it. When the body is dropped before the
/// end (the caller went away, or a broken pipe ended the stream), the
/// generator never sends: the route's receiver then errors, and the route
/// logs `passthrough body ended before the stream was complete` instead —
/// no status is invented for a body that never completed.
#[derive(Debug, Clone)]
pub struct PassthroughOutcome {
    /// The token counters at the end of the body.
    pub usage: UsageTotals,
    /// The time from before the spawn to the end of the body, in seconds.
    pub duration_secs: f64,
    /// How the body ended.
    pub end: PassthroughEnd,
}

/// The passthrough response of one flat run: the SSE chunks of the CLI's
/// `stream_event` lines, sent as they arrive. The route calls it for
/// `stream: true` without tools; `Ok` means the first `stream_event`
/// arrived, so the 200 response may start — before that point a failure of
/// the CLI is the `Err` of this function, a real HTTP error status.
///
/// Rust concept: an async stream. `axum::body::Body::from_stream` takes the
/// generator that `async-stream`'s `stream!` builds: the code between the
/// braces runs while the response writes, reading one CLI event at a time.
/// The stream trait itself lives in a crate the manifest does not depend
/// on, so the field holds the body built from the generator instead of the
/// generator's own type.
pub struct Passthrough {
    /// The SSE chunk of the first `stream_event`
    /// (`event: <type>\ndata: <json>\n\n`). It is already the first item of
    /// `body`; the field exists for the tests and for a log line — write it
    /// only when building a body yourself.
    pub first_chunk: Bytes,
    /// The response body: every `stream_event` of the CLI as an SSE chunk,
    /// the first one included, then the failure handling of the contract.
    pub body: Body,
    /// The usage of the response, updated while the body writes. The route
    /// reads the same values through the outcome; the field stays for the
    /// tests and for a log line written before the body ends.
    pub usage: Arc<Mutex<UsageTotals>>,
    /// The receiver of the outcome: the generator (which owns the sender
    /// half) completes it when the body ends; a dropped body completes it
    /// with an error instead. The route spawns a small task on it, so the
    /// turn line is written even after the handler returned.
    pub outcome: oneshot::Receiver<PassthroughOutcome>,
}

impl std::fmt::Debug for Passthrough {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The body is a generator with no readable state; the tests and
        // the error paths only need the first chunk and the usage.
        f.debug_struct("Passthrough")
            .field("first_chunk", &self.first_chunk)
            .field("usage", &self.usage)
            .finish_non_exhaustive()
    }
}

/// Whether a spawn config starts the relay MCP server: the inline
/// `--mcp-config` of its argv names it. The route builds the config with
/// the relay server exactly for a request with tools (04-02-behavior-parity.md:
/// "With tools: ... the `--mcp-config` that starts the shim"; "Without
/// tools: an empty MCP config"), so the argv names `relay` exactly then.
/// The collect runner receives the fact as its `has_relay_tools`
/// parameter; the passthrough runner, whose call site carries no tools
/// flag, reads the same fact from its spawn config — the argv is the
/// request's tool configuration, and the runner sees nothing else of it.
///
/// * `spawn` - the spawn inputs of the CLI process.
fn spawn_has_relay_tools(spawn: &CliSpawnConfig) -> bool {
    // The argv behind the binary. A value-riding flag (`--mcp-config`)
    // consumes the argument after it; the walk reads them in pairs.
    let mut args = spawn.argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--mcp-config"
            && let Some(config) = args.next()
            && let Ok(value) = serde_json::from_str::<Value>(config)
            && value
                .get("mcpServers")
                .and_then(|servers| servers.get(relay::MCP_SERVER_NAME))
                .is_some()
        {
            return true;
        }
    }
    false
}

/// Start the passthrough path of flat mode.
///
/// * `spawn` - the spawn inputs of the CLI process.
/// * `stdin_line` - the first user turn as one JSON line, with or without
///   its trailing newline; `write_line` frames it with exactly one
///   newline on the wire.
/// * `credential` - the credential of the request. The `Arc` rides into the
///   body generator: a stream of `axum` must own everything it uses, and
///   the route holds the credential for the whole response anyway.
///
/// Returns the passthrough, or the classified failure of the run before the
/// first `stream_event` (no byte is on the way, so an HTTP error status is
/// still possible), or the 503 when the CLI could not start. The whole run
/// is bounded by `spawn.timeout_secs`: when the deadline passes before the
/// first byte, the classified failure comes back; after it, the stream ends
/// with the SSE `error` event of the contract.
pub async fn start_passthrough(
    spawn: &CliSpawnConfig,
    stdin_line: &str,
    credential: Arc<Credential>,
) -> Result<Passthrough, ApiError> {
    // The start of the passthrough: whether the run carries relay tools,
    // read from the spawn (see `spawn_has_relay_tools`). The check (D3)
    // applies only to such a run.
    let has_relay_tools = spawn_has_relay_tools(spawn);
    let started = Instant::now();
    let mut process =
        CliProcess::start(spawn).map_err(|error| ApiError::CliUnavailable(error.to_string()))?;
    let mut tracker = ResponseTracker::new();
    if let Err(error) = process.write_line(stdin_line).await {
        tracing::warn!("the stdin line did not reach the CLI: {error}");
    }
    process.close_stdin();

    // The `rate_limit_info` of the last `rate_limit_event` of this run, for
    // the error event of the body.
    let mut run_rate_limit: Option<Value> = None;
    // The running cost total of the process, for `ingest_event`.
    let mut last_total = 0.0f64;
    // Read until the first `stream_event`: the events before it decide a
    // failure with an HTTP status, not with bytes on the way. The whole
    // run is bounded by its deadline, this phase included.
    let mut first_chunk: Option<(Bytes, bool)> = None;
    // The failed `system/init` check (D3) of a run whose spawn started
    // the relay server — the request carried relay tools. Set at the init
    // event or at the missing case; the `Err` below turns it into the
    // HTTP error, because nothing is on the way yet at this point.
    let mut init_failure: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(spawn.timeout_secs);
    let before_first_chunk = async {
        loop {
            let Some(event) = process.next_event().await else {
                break;
            };
            let Ok((kind, value)) = event else {
                break;
            };
            // The quota record gets the events as in the collect path; the
            // run keeps the rate-limit info for the classification.
            ingest_event(&credential.quota, kind, &value, &mut last_total);
            for signal in tracker.feed(kind, &value) {
                match signal {
                    TrackerSignal::RateLimitInfo(info) => {
                        run_rate_limit = Some(info.clone());
                    }
                    // The check at the init event (D3): a run with relay
                    // tools needs the server connected; a run without
                    // tools takes no check.
                    TrackerSignal::SystemInit(value) => {
                        if has_relay_tools && let Some(message) = relay_init_problem(&value) {
                            init_failure = Some(message);
                        }
                    }
                    // The missing case at a `result` event before the
                    // first byte.
                    TrackerSignal::CliTurnEnded { result } => {
                        // The debug line of the `result` event
                        // (04-09-observability.md); a flat run has no
                        // session, so `sess` stays `-`.
                        let [input, output, cache_read, cache_write] = result_event_usage(&result);
                        tracing::debug!(
                            "result event sess=- cost_usd={} in={} out={} cache_r={} cache_w={}",
                            number_or_dash(result.get("total_cost_usd")),
                            input,
                            output,
                            cache_read,
                            cache_write
                        );
                        init_failure = missing_init_problem(has_relay_tools, tracker.saw_init());
                    }
                    _ => {}
                }
            }
            if init_failure.is_some() {
                break;
            }
            if kind == CliEventKind::StreamEvent
                && let Some(chunk) = sse_chunk(&value)
            {
                first_chunk = Some((chunk, is_message_stop(&value)));
                break;
            }
        }
    };
    if tokio::time::timeout_at(deadline, before_first_chunk)
        .await
        .is_err()
    {
        // The deadline passed before the first byte: nothing is on the
        // way, so a real HTTP error status is still possible. The CLI is
        // killed and the run classified with the return code -9.
        process.stop().await;
        return Err(classify_failure(
            None,
            -9,
            started.elapsed().as_secs_f64(),
            &process.stderr_text(),
            &process.stdout_tail_text(),
            run_rate_limit.as_ref(),
            credential.quota.retry_after_secs(),
        ));
    }

    // A failed check before the first byte: the CLI is stopped, and the
    // message of the check is the HTTP error — nothing is on the way.
    if let Some(message) = init_failure {
        process.stop().await;
        return Err(ApiError::Upstream(message));
    }

    let Some((first_chunk, first_is_stop)) = first_chunk else {
        // The CLI died before one `stream_event`: nothing is on the way, so
        // a real HTTP error status is still possible. The classification
        // of the exit comes first, as the collect runner classifies it: a
        // 429 shape stays a 429 with its retry-after, and the missing
        // `system/init` becomes the 502 only when the exit itself is not
        // a rate limit.
        let status = process.wait().await.map_err(|error| {
            ApiError::Upstream(format!("the exit of the CLI was not readable: {error}"))
        })?;
        let duration_secs = started.elapsed().as_secs_f64();
        let code = exit_code(&status);
        let classified = classify_failure(
            (code == 0).then_some("claude produced no stream events"),
            code,
            duration_secs,
            &process.stderr_text(),
            &process.stdout_tail_text(),
            run_rate_limit.as_ref(),
            credential.quota.retry_after_secs(),
        );
        if has_relay_tools && !tracker.saw_init() && classified.status().as_u16() != 429 {
            // The missing case of the check (D3): the process wrote no
            // `system/init` before its death — and its exit is not the
            // 429 the caller must see.
            return Err(ApiError::Upstream(RELAY_INIT_MISSING.to_string()));
        }
        return Err(classified);
    };

    let usage = Arc::new(Mutex::new(UsageTotals::default()));
    // The usage of the first chunk rides into the shared value at once: the
    // route may read it before the body writes further chunks.
    *usage
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = tracker.stream_usage();
    let usage_handle = Arc::clone(&usage);
    // The outcome of the body: the generator completes it when the body is
    // written to its end; the route waits on the receiver in a small task.
    let (outcome_tx, outcome_rx) = oneshot::channel();
    // The generator owns the process, the tracker and the credential:
    // `Body::from_stream` needs a stream that is `Send + 'static`. The
    // first chunk opens the body — the route answers with one body, and a
    // prefix could not be prepended without a stream combinator. The clone
    // happens here, outside the generator: a coroutine captures by move.
    let first_chunk_for_body = first_chunk.clone();
    let body = Body::from_stream(async_stream::stream! {
        yield Ok::<Bytes, io::Error>(first_chunk_for_body);
        // The generator owns a mutable copy of the run's rate-limit info:
        // an event that arrives after the first byte must reach the error
        // event below, like the Python proxy reads its `run_rate_limit`
        // fresh on every event.
        let mut run_rate_limit = run_rate_limit;
        // The running cost total of the process, for `ingest_event`.
        let mut last_total = 0.0f64;
        let mut saw_message_stop = first_is_stop;
        // The deadline of the run stays in force while the body writes:
        // every event read is bounded, so a frozen CLI ends the stream at
        // the deadline with the error event of the contract.
        let mut timed_out = false;
        // How the body ended, sent through the outcome when the stream is
        // written to its end. A body dropped before the end never sends.
        let mut end = PassthroughEnd::Ok;
        loop {
            match tokio::time::timeout_at(deadline, process.next_event()).await {
                Err(_elapsed) => {
                    timed_out = true;
                    process.stop().await;
                    let stderr = process.stderr_text();
                    let (chunk, failed) =
                        passthrough_error_chunk(-9, stderr.trim(), run_rate_limit.as_ref());
                    end = failed;
                    yield Ok(chunk);
                    break;
                }
                Ok(step) => match step {
                    Some(Ok((kind, value))) => {
                        if kind == CliEventKind::StreamEvent && is_message_stop(&value) {
                            saw_message_stop = true;
                        }
                        // The quota side effects of the event live in one
                        // function; the run keeps the rate-limit info for
                        // the error event of this body.
                        ingest_event(&credential.quota, kind, &value, &mut last_total);
                        for signal in tracker.feed(kind, &value) {
                            match signal {
                                TrackerSignal::RateLimitInfo(info) => {
                                    // The info reaches the error event of
                                    // this body, not only the quota record.
                                    run_rate_limit = Some(info.clone());
                                }
                                // The debug line of the `result` event
                                // (04-09-observability.md); a flat run has
                                // no session, so `sess` stays `-`.
                                TrackerSignal::CliTurnEnded { result } => {
                                    let [input, output, cache_read, cache_write] =
                                        result_event_usage(&result);
                                    tracing::debug!(
                                        "result event sess=- cost_usd={} in={} out={} cache_r={} cache_w={}",
                                        number_or_dash(result.get("total_cost_usd")),
                                        input,
                                        output,
                                        cache_read,
                                        cache_write
                                    );
                                }
                                _ => {}
                            }
                        }
                        // The missing case of the check (D3) at the
                        // completion points of the body: the first
                        // `message_stop` (the first completed model
                        // response) or the `result` event of a run with
                        // relay tools, without any `system/init`. The
                        // error event of the contract replaces the rest
                        // of the stream.
                        let completion = (kind == CliEventKind::StreamEvent
                            && is_message_stop(&value))
                            || kind == CliEventKind::Result;
                        if completion && let Some(message) =
                            missing_init_problem(has_relay_tools, tracker.saw_init())
                        {
                            process.stop().await;
                            let (chunk, failed) = passthrough_init_error_chunk(&message);
                            end = failed;
                            yield Ok(chunk);
                            break;
                        }
                        if kind == CliEventKind::StreamEvent
                            && let Some(chunk) = sse_chunk(&value)
                        {
                            // The usage of the turn line: the route reads
                            // the shared value after the body wrote.
                            *usage_handle
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                tracker.stream_usage();
                            yield Ok(chunk);
                        }
                    }
                    // A broken pipe is an item of the stream: the bytes that
                    // are on the way stay written, and the response ends with
                    // the error. The consumer stops pulling after the error
                    // item and drops the generator at this yield — the
                    // outcome stays unsent, which is "the body was never
                    // completed" on the route side.
                    Some(Err(error)) => {
                        yield Err(error);
                        break;
                    }
                    None => break,
                },
            }
        }
        // After the last event: wait for the exit of the process. After a
        // timeout the process is already stopped and the error event is
        // already on the way.
        if !timed_out {
            match process.wait().await {
                Ok(status) => {
                    let code = exit_code(&status);
                    if code != 0 && !saw_message_stop {
                        // The failure rides as the SSE `error` event of the
                        // contract: the type follows the stderr and the run's
                        // own rate-limit info.
                        let stderr = process.stderr_text();
                        let (chunk, failed) =
                            passthrough_error_chunk(code, stderr.trim(), run_rate_limit.as_ref());
                        end = failed;
                        yield Ok(chunk);
                    } else if code == 0 && !saw_message_stop {
                        // The response is incomplete, but the bytes are on the
                        // way. One warning line, as today.
                        tracing::warn!("the stream of the CLI ended without message_stop");
                    }
                }
                // A failed wait cannot classify anything; the response ends.
                Err(error) => {
                    tracing::warn!("the exit of the CLI was not readable: {error}");
                }
            }
        }
        // The body is written to its end: the outcome rides to the route.
        // A send error means the route is gone; nothing to log then.
        let _ = outcome_tx.send(PassthroughOutcome {
            usage: *usage_handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            duration_secs: started.elapsed().as_secs_f64(),
            end,
        });
    });

    Ok(Passthrough {
        first_chunk,
        body,
        usage,
        outcome: outcome_rx,
    })
}

/// The test support of this module, shared with the other modules that
/// hold CLI processes in their tests.
///
/// Rust concept: a `cfg(test)` module. It exists only for `cargo test`,
/// is visible inside the crate (`pub(crate)`), and carries no production
/// code — the binary never links it.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::OnceLock;

    /// The tests that hold a CLI process run as parallel threads of one
    /// test process, and the watchdog test ends EVERY registered CLI
    /// group. A test that holds a CLI process takes this lock for the
    /// life of its process, so the watchdog cannot kill another test's
    /// CLI — whatever module that test lives in. The lock is tokio's: its
    /// guard may be held across `await`s, and the `#[tokio::test]`
    /// futures are single-threaded per test, so no other runtime polls
    /// it.
    static PROCESS_TESTS: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    /// Take the lock for the life of one process-holding test.
    pub(crate) async fn lock_cli_processes() -> tokio::sync::MutexGuard<'static, ()> {
        PROCESS_TESTS
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::credentials::{CredentialPaths, Quota};

    /// A spawn config for one fake CLI: `/bin/sh` runs the script, and the
    /// flags of the argv builder are ignored (the script never reads its
    /// arguments). The timeout is generous — tests that need a short one
    /// override the field.
    fn sh_spawn(script: &str) -> CliSpawnConfig {
        let env = build_env(
            std::env::vars_os(),
            "/tmp/cli-test-home",
            "sk-ant-oat-test-token",
        );
        CliSpawnConfig {
            argv: vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()],
            env,
            oom_score_adj: CLI_OOM_SCORE_ADJ,
            timeout_secs: 60,
        }
    }

    /// The receiving end of a channel whose sender is already dropped: the
    /// runner sees a closed channel, so no relay call ever arrives. Every
    /// test without a relay socket passes this to `run_flat_collect`.
    fn no_relay_calls() -> mpsc::Receiver<()> {
        let (_sender, receiver) = mpsc::channel(1);
        receiver
    }

    /// One sh script line that prints one JSON event line on stdout.
    fn print_event(value: &Value) -> String {
        format!("printf '%s\\n' '{}'", value)
    }

    /// The credential of one test, in a temporary state directory.
    fn test_credential(dir: &Path) -> Credential {
        Credential {
            key: "0123456789abcdef".to_string(),
            paths: CredentialPaths {
                dir: dir.to_path_buf(),
                home: dir.join("home"),
                run: dir.join("run"),
                quota_file: dir.join("quota.json"),
            },
            quota: Quota::open(dir.join("quota.json")).expect("the quota record must open"),
        }
    }

    /// An inherited environment as `build_env` reads it, from pairs of
    /// literals.
    fn inherited_env(pairs: &[(&str, &str)]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect()
    }

    /// The tests of this module run as parallel threads of one test
    /// process, and the watchdog test ends EVERY registered CLI group. A
    /// test that holds a CLI process takes this lock for the life of its
    /// process, so the watchdog cannot kill another test's CLI. The guard
    /// is held across `await`s: a `#[tokio::test]` future runs alone on
    /// its own single-threaded runtime and needs no `Send`.
    // The lock of the process-holding tests is shared with the other
    // modules (`test_support::lock_cli_processes`); the local name keeps
    // the call sites short.
    use super::test_support::lock_cli_processes as lock_processes;

    /// The `MakeWriter` of `capture_logs`: every formatted line lands in
    /// the shared buffer.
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
            CapturedLog(Arc::clone(&self.0))
        }
    }

    /// The log capture of one test: a thread-local subscriber that writes
    /// the formatted lines into the buffer, DEBUG level included — the
    /// debug lines of the contract (`result event`) are part of the
    /// assertions. The guard resets the subscriber on drop.
    fn capture_logs() -> (tracing::subscriber::DefaultGuard, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturedLog(Arc::clone(&buffer)))
            .with_ansi(false)
            .with_target(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        (
            tracing::subscriber::set_default(subscriber),
            Arc::clone(&buffer),
        )
    }

    /// One `text` content block.
    fn text_block(text: &str) -> Value {
        json!({ "type": "text", "text": text })
    }

    /// One relay `tool_use` content block, with the prefixed name.
    fn relay_tool_block(id: &str, name: &str) -> Value {
        json!({
            "type": "tool_use",
            "id": id,
            "name": format!("mcp__relay__{name}"),
            "input": {},
        })
    }

    /// One `assistant` event line: one content block, one id, the usage
    /// that every event of the model response holds.
    fn assistant_line_with_usage(id: &str, blocks: &[Value], input: u64, output: u64) -> String {
        json!({
            "type": "assistant",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": blocks,
                "stop_reason": Value::Null,
                "usage": {
                    "input_tokens": input,
                    "output_tokens": output,
                    "cache_read_input_tokens": 100,
                    "cache_creation_input_tokens": 200,
                },
            }
        })
        .to_string()
    }

    /// One `assistant` event line with the usage of the other lines.
    fn assistant_line(id: &str, blocks: &[Value]) -> String {
        assistant_line_with_usage(id, blocks, 10, 5)
    }

    /// Feed the lines of a fake CLI into a tracker, in order.
    fn feed_lines(tracker: &mut ResponseTracker, lines: &[String]) -> Vec<TrackerSignal> {
        lines
            .iter()
            .flat_map(|line| {
                let (kind, value) = parse_line(line).expect("the test line must parse");
                tracker.feed(kind, &value)
            })
            .collect()
    }

    // ---------- 1.4.1: the argv builder and the system prompt argument

    #[test]
    fn argv_order_matches_the_plan() {
        let arg = SystemPromptArg::Inline("You are terse.".to_string());
        let argv = build_argv("claude", "sonnet", &arg, "{\"mcpServers\":{}}");
        // The argv of v2 differs from the argv of the Python proxy by one
        // flag: `--allowedTools mcp__relay__*`, the remedy of the check P3
        // — without it, the CLI denies every call of the relay server,
        // with it, the calls pass. The Python proxy needs no flag, because
        // its `claude` runs never carried an MCP server.
        assert_eq!(
            argv,
            vec![
                "claude",
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--include-partial-messages",
                "--verbose",
                "--no-session-persistence",
                "--model",
                "sonnet",
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                "{\"mcpServers\":{}}",
                "--disable-slash-commands",
                "--exclude-dynamic-system-prompt-sections",
                "--setting-sources",
                "",
                "--append-system-prompt",
                "You are terse.",
                // The list of allowed tools runs to the end of the command.
                "--allowedTools",
                "mcp__relay__*",
            ]
        );
        // The exact argv of a live session, for the record: the builder
        // above with the prompt argument the route passes.
        println!("argv of a live session: {argv:?}");
    }

    #[test]
    fn system_prompt_inline_up_to_8192_bytes() {
        let text = "x".repeat(SYSTEM_PROMPT_INLINE_MAX_BYTES);
        let arg = system_prompt_arg(&text).expect("the file system must serve the test");
        assert!(matches!(
            arg,
            SystemPromptArg::Inline(text) if text.len() == SYSTEM_PROMPT_INLINE_MAX_BYTES
        ));
    }

    #[test]
    fn system_prompt_file_above_8192_bytes() {
        let text = "x".repeat(SYSTEM_PROMPT_INLINE_MAX_BYTES + 1);
        let arg = system_prompt_arg(&text).expect("the file system must serve the test");
        let SystemPromptArg::File(file) = &arg else {
            panic!("a long prompt must ride in a file");
        };
        let path = file.path().to_path_buf();
        // The file holds the text.
        assert_eq!(
            std::fs::read_to_string(&path).expect("the file must read"),
            text
        );
        // The path rides in the argv, behind the file flag.
        let argv = build_argv("claude", "sonnet", &arg, "{\"mcpServers\":{}}");
        let position = argv
            .iter()
            .position(|part| part == "--append-system-prompt-file")
            .expect("the file flag must ride");
        assert_eq!(argv[position + 1], path.display().to_string());
        // Ownership does the cleanup: the file is gone after the drop.
        drop(arg);
        assert!(!path.exists(), "the file must be gone after the drop");
    }

    #[test]
    fn system_prompt_none_when_empty() {
        let arg = system_prompt_arg("").expect("an empty prompt builds no file");
        assert!(matches!(arg, SystemPromptArg::None));
        let argv = build_argv("claude", "sonnet", &arg, "{}");
        assert!(
            !argv
                .iter()
                .any(|part| part.contains("append-system-prompt")),
            "no system prompt argument rides: {argv:?}"
        );
    }

    // ---------- 1.4.2: the environment builder

    #[test]
    fn env_removes_four_and_sets_six() {
        let inherited = inherited_env(&[
            ("ANTHROPIC_API_KEY", "stale-key"),
            ("ANTHROPIC_AUTH_TOKEN", "stale-auth"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "stale-oauth"),
            ("MCP_TOOL_TIMEOUT", "60000"),
            ("CLAUDE_CONFIG_DIR", "/stale/config"),
            ("HOME", "/stale/home"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        ]);
        let env = build_env(inherited, "/state/creds/key/home", "sk-ant-oat-token");
        let get = |name: &str| {
            env.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        // The credential variables of the container and the timeout of the
        // CLI are removed.
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "MCP_TOOL_TIMEOUT",
        ] {
            assert_eq!(get(name), None, "{name} must be removed");
        }
        // The variables of the contract arrive with the values of the
        // request.
        assert_eq!(get("CLAUDE_CODE_OAUTH_TOKEN"), Some("sk-ant-oat-token"));
        assert_eq!(get("CLAUDE_CONFIG_DIR"), Some("/state/creds/key/home"));
        assert_eq!(get("HOME"), Some("/state/creds/key/home"));
        assert_eq!(get("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT"), Some("0"));
        assert_eq!(get("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS"), Some("0"));
        assert_eq!(get("MAX_MCP_OUTPUT_TOKENS"), Some("100000"));
        // Every other variable stays.
        assert_eq!(get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"), Some("1"));
        // A removed-and-set variable rides exactly once: no stale value
        // survives next to the new one.
        assert_eq!(
            env.iter()
                .filter(|(key, _)| key == "CLAUDE_CODE_OAUTH_TOKEN")
                .count(),
            1
        );
    }

    #[test]
    fn env_keeps_the_other_variables() {
        let inherited = inherited_env(&[
            ("PATH", "/usr/bin"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("SOME_SERVICE_SETTING", "value"),
        ]);
        let env = build_env(inherited, "/home", "token");
        for (name, value) in [
            ("PATH", "/usr/bin"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("SOME_SERVICE_SETTING", "value"),
        ] {
            assert!(
                env.iter()
                    .any(|(key, existing)| key == name && existing == value),
                "{name} must stay with its value"
            );
        }
    }

    #[test]
    fn the_spawn_debug_redacts_the_environment() {
        let spawn = CliSpawnConfig {
            argv: vec!["claude".to_string(), "--print".to_string()],
            env: vec![
                (
                    "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
                    "sk-ant-oat-secret-token".to_string(),
                ),
                ("PATH".to_string(), "/usr/bin".to_string()),
            ],
            oom_score_adj: CLI_OOM_SCORE_ADJ,
            timeout_secs: 60,
        };
        let text = format!("{spawn:?}");
        assert!(
            !text.contains("sk-ant-oat-secret-token"),
            "the token never rides in the Debug text: {text}"
        );
        // The other fields stay readable.
        assert!(text.contains("claude"), "debug: {text}");
        assert!(
            text.contains("redacted"),
            "the environment is marked: {text}"
        );
    }

    #[test]
    fn env_survives_a_variable_that_is_not_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        // One pair whose value is not UTF-8 (`std::env::vars` would panic
        // on it) and one normal pair.
        let inherited = vec![
            (
                OsString::from("BAD_VAR"),
                OsString::from_vec(vec![0xcf, 0x28]),
            ),
            (OsString::from("PATH"), OsString::from("/usr/bin")),
        ];
        let env = build_env(inherited, "/home", "token");
        assert!(
            env.iter()
                .any(|(name, value)| name == "BAD_VAR" && value.contains('\u{FFFD}')),
            "the pair rides with replacement characters: {env:?}"
        );
        assert!(
            env.iter()
                .any(|(name, value)| name == "PATH" && value == "/usr/bin"),
            "the normal pair rides unchanged"
        );
    }

    // ---------- 1.4.3: the process start

    #[tokio::test]
    async fn child_gets_the_oom_score() {
        let _process = lock_processes().await;
        let spawn = sh_spawn("cat /proc/self/oom_score_adj");
        let mut child = spawn_cli(&spawn.argv, &spawn.env, 500).expect("the child must start");
        let mut stdout = child.stdout.take().expect("the test spawn pipes stdout");
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut text)
            .await
            .expect("the read must serve the test");
        let status = child.wait().await.expect("the child must exit");
        assert!(status.success());
        assert_eq!(text.trim(), "500");
    }

    #[tokio::test]
    async fn child_runs_in_tmp() {
        let _process = lock_processes().await;
        let spawn = sh_spawn("pwd");
        let mut child = spawn_cli(&spawn.argv, &spawn.env, 500).expect("the child must start");
        let mut stdout = child.stdout.take().expect("the test spawn pipes stdout");
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut text)
            .await
            .expect("the read must serve the test");
        let status = child.wait().await.expect("the child must exit");
        assert!(status.success());
        assert_eq!(text.trim(), "/tmp");
    }

    #[tokio::test]
    async fn child_gets_only_the_given_environment() {
        let _process = lock_processes().await;
        let env = vec![
            ("MARKER_VAR".to_string(), "yes".to_string()),
            (
                "PATH".to_string(),
                std::env::var("PATH").unwrap_or_default(),
            ),
        ];
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), "env".to_string()];
        let mut child = spawn_cli(&argv, &env, 500).expect("the child must start");
        let mut stdout = child.stdout.take().expect("the test spawn pipes stdout");
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut text)
            .await
            .expect("the read must serve the test");
        child.wait().await.expect("the child must exit");
        // The given variables arrive.
        assert!(text.contains("MARKER_VAR=yes"), "env: {text}");
        // The environment of the test process is not inherited.
        assert!(!text.contains("CARGO_"), "env: {text}");
        assert!(!text.contains("CLAUDE_CODE_OAUTH_TOKEN"), "env: {text}");
    }

    #[tokio::test]
    async fn begin_turn_empties_the_output_buffers() {
        let _process = lock_processes().await;
        // A CLI that prints prose on stdout (it rides into the stdout
        // tail) and diagnostics on stderr.
        let spawn = sh_spawn("echo not-an-event; echo boom >&2");
        let mut process = CliProcess::start(&spawn).expect("the child must start");
        // The output ends: the stdout tail holds the prose line, the
        // stderr tail holds the diagnostic.
        while process.next_event().await.is_some() {}
        process.wait().await.expect("the child must exit");
        assert!(
            !process.stdout_tail_text().is_empty(),
            "the stdout tail holds the line"
        );
        assert!(
            !process.stderr_text().is_empty(),
            "the stderr tail holds the diagnostic"
        );
        // The start of a request turn cuts both buffers: the
        // classification of a failed turn reads only what this turn
        // printed.
        process.begin_turn();
        assert!(process.stdout_tail_text().is_empty());
        assert!(process.stderr_text().is_empty());
    }

    #[tokio::test]
    async fn interrupt_ends_a_cli_that_traps_sigint() {
        let _process = lock_processes().await;
        // The CLI traps SIGINT, reports it on stderr and exits on its own:
        // the turn ends through the signal, before the grace is over. The
        // busy loop gives the shell command boundaries, where dash runs
        // its traps; the short sleep keeps the trap installed before the
        // signal arrives.
        let spawn = sh_spawn("trap 'echo got-int >&2; exit 0' INT; sleep 0.3; while :; do :; done");
        let mut process = CliProcess::start(&spawn).expect("the child must start");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = Instant::now();
        process.interrupt_and_stop(2).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "the trapped SIGINT ends the process before the grace: {elapsed:?}"
        );
        assert!(
            process.stderr_text().contains("got-int"),
            "SIGINT was delivered and trapped (a SIGKILL cannot print): {}",
            process.stderr_text()
        );
    }

    #[tokio::test]
    async fn a_cli_that_ignores_sigint_is_killed_after_the_grace() {
        let _process = lock_processes().await;
        // The CLI ignores SIGINT: the grace runs out, SIGKILL ends the
        // process, and the caller returns.
        let spawn = sh_spawn("trap '' INT; sleep 0.3; while :; do :; done");
        let mut process = CliProcess::start(&spawn).expect("the child must start");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = Instant::now();
        process.interrupt_and_stop(1).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "the grace ran before the SIGKILL: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the SIGKILL ended the wait: {elapsed:?}"
        );
        // The process is reaped: a second wait returns at once.
        process.wait().await.expect("the process is gone");
    }

    #[tokio::test]
    async fn stop_ends_the_cli_and_its_group() {
        let _process = lock_processes().await;
        // D27: the shim (here: a grandchild `sleep` on the inherited
        // stderr) ends with the CLI. The probe `kill(-pgid, 0)` answers 0
        // while a member lives and -1 (ESRCH) when the group is empty.
        let spawn = sh_spawn("sleep 30 &; while :; do :; done");
        let mut process = CliProcess::start(&spawn).expect("the child must start");
        let pgid = process.id() as libc::pid_t;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let alive = unsafe { libc::kill(-pgid, 0) };
        assert_eq!(alive, 0, "the group lives before the stop");
        process.stop().await;
        let probe = unsafe { libc::kill(-pgid, 0) };
        assert_eq!(probe, -1, "the group is empty after the stop");
    }

    #[tokio::test]
    async fn interrupt_and_stop_ends_a_cli_and_its_child() {
        let _process = lock_processes().await;
        // The SIGINT of the turn goes to the group: the CLI and its
        // grandchild end together.
        let spawn = sh_spawn("sleep 30 &; while :; do :; done");
        let mut process = CliProcess::start(&spawn).expect("the child must start");
        let pgid = process.id() as libc::pid_t;
        tokio::time::sleep(Duration::from_millis(200)).await;
        process.interrupt_and_stop(2).await;
        let probe = unsafe { libc::kill(-pgid, 0) };
        assert_eq!(probe, -1, "the group is empty after the interrupt");
    }

    #[tokio::test]
    async fn the_watchdog_ends_the_registered_group() {
        let _process = lock_processes().await;
        // A CLI that runs longer than the budget: the watchdog of the
        // start (`end_all_cli_processes`) ends its group, because
        // `std::process::exit` drops no values and `kill_on_drop` would
        // not run.
        let spawn = sh_spawn("exec sleep 30");
        let mut process = CliProcess::start(&spawn).expect("the child must start");
        let pgid = process.id() as libc::pid_t;
        tokio::time::sleep(Duration::from_millis(100)).await;
        end_all_cli_processes();
        // The group kill is SIGKILL. The wait reaps the child — a zombie
        // would still answer a `kill -0` probe — and reports the signal.
        let status = process.wait().await.expect("the process is reaped");
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.signal(),
                Some(libc::SIGKILL),
                "the watchdog sent SIGKILL to the group"
            );
        }
        let probe = unsafe { libc::kill(-pgid, 0) };
        assert_eq!(probe, -1, "the watchdog ended the group");
    }

    // ---------- 1.4.4: the event reader

    #[test]
    fn event_lines_keep_their_kinds() {
        // The event lines of the example file.
        let lines = [
            (
                r#"{"type":"system","subtype":"init","mcp_servers":[]}"#,
                CliEventKind::System,
            ),
            (
                r#"{"type":"assistant","message":{"id":"msg_1","content":[],"usage":{}}}"#,
                CliEventKind::Assistant,
            ),
            (
                r#"{"type":"user","message":{"role":"user","content":[]}}"#,
                CliEventKind::User,
            ),
            (
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#,
                CliEventKind::StreamEvent,
            ),
            (
                r#"{"type":"result","subtype":"success","total_cost_usd":0.01}"#,
                CliEventKind::Result,
            ),
            (
                r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
                CliEventKind::RateLimitEvent,
            ),
        ];
        for (line, kind) in lines {
            let (parsed_kind, value) = parse_line(line).expect("the line must parse");
            assert_eq!(parsed_kind, kind, "line: {line}");
            // The typed fields read back through the generic reader.
            match kind {
                CliEventKind::System => {
                    let fields = read_fields::<SystemEvent>(&value).expect("the fields");
                    assert_eq!(fields.subtype, "init");
                }
                CliEventKind::Assistant => {
                    let fields = read_fields::<AssistantEvent>(&value).expect("the fields");
                    assert_eq!(fields.message.id.as_deref(), Some("msg_1"));
                    // The content rides as it came; the tracker treats a
                    // null as the empty reply.
                    assert!(fields.message.content.is_some());
                }
                CliEventKind::Result => {
                    let fields = read_fields::<ResultEvent>(&value).expect("the fields");
                    assert_eq!(fields.subtype, "success");
                    assert_eq!(fields.total_cost_usd.as_f64(), Some(0.01));
                }
                CliEventKind::RateLimitEvent => {
                    let fields = read_fields::<RateLimitEvent>(&value).expect("the fields");
                    assert_eq!(fields.rate_limit_info["status"], "allowed");
                }
                _ => {}
            }
        }
    }

    #[test]
    fn message_stop_is_recognized() {
        let stop = parse_line(r#"{"type":"stream_event","event":{"type":"message_stop"}}"#)
            .expect("the line must parse")
            .1;
        assert!(is_message_stop(&stop));
        let delta = parse_line(r#"{"type":"stream_event","event":{"type":"message_delta"}}"#)
            .expect("the line must parse")
            .1;
        assert!(!is_message_stop(&delta));
        let assistant = parse_line(r#"{"type":"assistant","message":{"id":"m"}}"#)
            .expect("the line must parse")
            .1;
        assert!(!is_message_stop(&assistant));
    }

    #[test]
    fn a_result_line_of_another_form_keeps_its_kind() {
        // A `result` line without its fields: the kind comes from the type
        // alone and stays valid, and the fields read back as `None`.
        let (kind, value) = parse_line(r#"{"type":"result"}"#).expect("the line must parse");
        assert_eq!(kind, CliEventKind::Result);
        assert!(read_fields::<ResultEvent>(&value).is_none());
    }

    #[test]
    fn an_assistant_event_with_a_null_content_or_without_an_id_is_read() {
        // The shapes of a dying generation: the typed reader must accept
        // them, so the route sees an empty reply and retries it, instead
        // of a `502 no assistant message produced`.
        let (kind, value) = parse_line(r#"{"type":"assistant","message":{"content":null}}"#)
            .expect("the line must parse");
        assert_eq!(kind, CliEventKind::Assistant);
        let fields = read_fields::<AssistantEvent>(&value).expect("the null shape reads");
        assert!(fields.message.id.is_none(), "no id rides");
        assert!(
            fields.message.content.is_none(),
            "a null content reads as none"
        );

        let (kind, value) = parse_line(
            r#"{"type":"assistant","message":{"id":"msg_1","content":null,"usage":{}}}"#,
        )
        .expect("the line must parse");
        assert_eq!(kind, CliEventKind::Assistant);
        let fields = read_fields::<AssistantEvent>(&value).expect("the shape reads");
        assert_eq!(fields.message.id.as_deref(), Some("msg_1"));
        assert!(fields.message.content.is_none());
    }

    #[test]
    fn lines_that_are_not_events_are_rejected() {
        assert!(parse_line("not json").is_none());
        assert!(parse_line("").is_none());
        assert!(
            parse_line("[1, 2, 3]").is_none(),
            "a JSON array is not an object"
        );
        // A type that a newer CLI added: the kind is `Other`, and the line
        // still parses.
        let parsed = parse_line(r#"{"type":"something_new"}"#).expect("the line must parse");
        assert_eq!(parsed.0, CliEventKind::Other);
    }

    // ---------- 1.4.5: the failure classifier

    #[test]
    fn a_cut_rate_limit_event_line_does_not_match_the_wording() {
        // The tail is byte-capped (2048), so the FIRST line of the tail can
        // be a cut `rate_limit_event`: it parses as no JSON, but its type
        // name — or the fields of the part the cap kept — still matches the
        // wording regex. The filter drops the line whatever the cap did to
        // it (04-02, "Failure mapping", the amendment of 2026-12-17): a
        // crash after a healthy response stays a 502. The evidence of the
        // detail is untouched — the full tail rides under the one cut.
        let healthy = r#"{"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"the healthy answer"}],"stop_reason":null,"usage":{}}}"#;
        // The cap cut into the middle of the event line: the kept part
        // holds the fields without the type.
        let cut_at_fields = concat!(
            r#""rate_limit_info":{"status":"allowed","resetsAt":1797529800,"rateLimitType":"five_hour"},"#,
            r#""session_id":"test"}"#
        );
        // The cap cut before the type key: the kept part holds the whole
        // object with the type (Python spacing of a newer CLI).
        let cut_before_type = concat!(
            r#"{"type": "rate_limit_event", "rate_limit_info": {"status": "allowed","resetsAt": 1797529800,"rateLimitType": "five_hour"},"#,
            r#""session_id": "test"}"#
        );
        // The complete compact line (the common shape of a short tail).
        let complete = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1797529800,"rateLimitType":"five_hour"},"session_id":"test"}"#;
        for tail in [cut_at_fields, cut_before_type, complete] {
            let tail = format!("{healthy}\n{tail}");
            let error = classify_failure(None, 3, 0.2, "", &tail, None, None);
            assert!(
                matches!(error, ApiError::Upstream(_)),
                "the death after a healthy response stays a 502, tail:\n{tail}\n{error:?}"
            );
        }
        // The evidence keeps every byte of the tail: the event line rides
        // into the detail of the failure, dropped only from the wording
        // input.
        let tail = format!("{healthy}\n{complete}");
        let error = classify_failure(None, 3, 0.2, "", &tail, None, None);
        let ApiError::Upstream(detail) = error else {
            panic!("the death stays a 502");
        };
        assert!(
            detail.contains("rate_limit_event"),
            "the evidence carries the event line: {detail}"
        );
    }

    #[test]
    fn the_notice_line_stays_in_the_wording() {
        // The captured notice of the CLI carries `rate_limit_info` and
        // `rateLimitType` (inside `api_error_params`), so the drop markers
        // of the filter would take its line — but a tail that holds ONLY
        // the notice must stay a 429 by wording (04-02, "Failure mapping",
        // the plan row: a line that carries `is_api_error_message` `true`
        // stays). The shape without a `rate_limit_event` line is the
        // probe's `lim:notice-without-event`.
        let notice = concat!(
            r#"{"type":"assistant","message":{"id":"msg_1","model":"<synthetic>","role":"assistant","#,
            r#""stop_reason":"stop_sequence","type":"message","usage":{},"content":[{"type":"text","#,
            r#""text":"You've hit your org's monthly spend limit · your 5-hour limit resets 5:50pm (UTC)"}]},"#,
            r#""error":"rate_limit","is_api_error_message":true,"api_error_status":429,"#,
            r#""api_error":"usage_limit_reached","api_error_type":"rate_limit_error","#,
            r#""api_error_origin":"first_party","api_error_params":{"rate_limit_info":{"status":"rejected","#,
            r#""resetsAt":1797529800},"rateLimitType":"five_hour"}},"session_id":"test"}"#
        );
        let error = classify_failure(None, 1, 0.2, "", notice, None, None);
        assert!(
            matches!(error, ApiError::RateLimited { .. }),
            "the notice-only tail is a 429 by wording: {error:?}"
        );
        // The spaced form of a newer CLI stays as well.
        let spaced = notice.replace(
            "\"is_api_error_message\":true",
            "\"is_api_error_message\": true",
        );
        let error = classify_failure(None, 1, 0.2, "", &spaced, None, None);
        assert!(
            matches!(error, ApiError::RateLimited { .. }),
            "the spaced notice-only tail is a 429 by wording: {error:?}"
        );
        // The evidence is untouched: the notice line rides into the detail
        // of the 429 (the one 300-character cut of the contract lands
        // inside the line — its text is the readable part that survives).
        let ApiError::RateLimited { detail, .. } = error else {
            panic!("the notice-only tail is a 429");
        };
        assert!(
            detail.contains("monthly spend limit"),
            "the notice is the evidence of the failure: {detail}"
        );
        // A HEALTHY answer that only quotes the markers (a log quoted
        // verbatim, escaped quotes and all) stays dropped: its wording
        // must not turn a crash into a 429 (the probe's
        // `lim:quoted-log-death`).
        let quoted = concat!(
            r#"{"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","#,
            r#""model":"claude-sonnet-5-5","content":[{"type":"text","text":"the log says "#,
            r#"{\"rate_limit_info\":{\"status\":\"allowed\"},\"rateLimitType\":\"five_hour\"} and: "#,
            r#"usage limit reached"}],"stop_reason":null,"usage":{}}}"#
        );
        let error = classify_failure(None, 3, 0.2, "", quoted, None, None);
        assert!(
            matches!(error, ApiError::Upstream(_)),
            "a healthy answer that quotes a log stays a 502: {error:?}"
        );
    }

    #[test]
    fn rate_limit_rejected_shapes() {
        // The inputs of `RateLimitClassification.test_rate_limit_rejected_shapes`.
        assert!(rate_limit_rejected(&json!({"status": "rejected"})));
        assert!(rate_limit_rejected(&json!({
            "status": "rejected",
            "errorCode": "credits_required",
            "resetsAt": 1797000000,
        })));
        assert!(rate_limit_rejected(
            &json!({"errorCode": "credits_required"})
        ));
        assert!(rate_limit_rejected(&json!({"status": "denied"})));
        assert!(!rate_limit_rejected(&json!({"status": "allowed"})));
        assert!(!rate_limit_rejected(&json!({"status": "allowed_warning"})));
        assert!(!rate_limit_rejected(&Value::Null), "null is not an object");
        assert!(!rate_limit_rejected(&json!("not a dict")));
        assert!(!rate_limit_rejected(&json!({})));
    }

    #[test]
    fn the_rejection_statuses_are_the_flat_classifier_ones() {
        // The loop's limit flag (04-04, "Fallback reasons") reads the same
        // function the flat classifier reads, so the accepted statuses are
        // exactly the ones a failed run turns into the 429. Every status
        // the CLIs report: the three rejections, and the healthy ones that
        // must stay healthy (`allowed_warning` is the near-limit heads-up
        // of a request that went through).
        for status in ["rejected", "denied", "throttled"] {
            let info = json!({ "status": status, "resetsAt": 1797529800 });
            assert!(
                rate_limit_rejected(&info),
                "{status} marks an exhausted subscription"
            );
            let error = classify_failure(None, 1, 0.1, "", "", Some(&info), None);
            assert!(
                matches!(error, ApiError::RateLimited { .. }),
                "the flat classifier answers the 429 for {status}"
            );
        }
        for status in ["allowed", "allowed_warning"] {
            let info = json!({ "status": status });
            assert!(!rate_limit_rejected(&info), "{status} is no rejection");
        }
    }

    #[test]
    fn the_api_error_notice_is_a_signal_and_no_answer() {
        // The synthetic notice of an exhausted subscription (the capture
        // of 2026-12-17): the event carries `is_api_error_message` on the
        // event itself. The tracker signals it, so the session loop can
        // hold the turn's response and classify it at the exit.
        let mut tracker = ResponseTracker::new();
        let notice = json!({
            "type": "assistant",
            "message": {
                "id": "msg_notice",
                "type": "message",
                "role": "assistant",
                "model": "<synthetic>",
                "stop_reason": "stop_sequence",
                "usage": { "input_tokens": 0, "output_tokens": 0 },
                "content": [
                    { "type": "text", "text": "You've hit your org's monthly spend limit" }
                ],
            },
            "error": "rate_limit",
            "is_api_error_message": true,
            "api_error_status": 429,
        });
        let signals = tracker.feed(CliEventKind::Assistant, &notice);
        assert!(
            matches!(signals.first(), Some(TrackerSignal::ApiErrorMessage)),
            "the notice is a signal of its own: {signals:?}"
        );
        // An ordinary assistant event of a model answer carries no such
        // signal: the field decides, nothing else.
        let ordinary = json!({
            "type": "assistant",
            "message": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-5-5",
                "content": [{ "type": "text", "text": "the answer" }],
                "usage": {},
            }
        });
        let signals = tracker.feed(CliEventKind::Assistant, &ordinary);
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, TrackerSignal::ApiErrorMessage)),
            "a model answer is no notice: {signals:?}"
        );
    }

    #[test]
    fn event_rejection_with_empty_stderr_is_429() {
        // The input of
        // `RateLimitClassification.test_event_rejection_with_empty_stderr_is_429`.
        let info = json!({"status": "rejected", "errorCode": "credits_required"});
        let error = classify_failure(
            None,
            1,
            0.52,
            "",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#,
            Some(&info),
            Some(3599),
        );
        assert_eq!(error.status().as_u16(), 429);
        assert_eq!(error.error_type(), "rate_limit_error");
        assert!(
            error
                .headers()
                .iter()
                .any(|(name, value)| *name == "x-should-retry" && value == "true")
        );
        assert!(
            error
                .headers()
                .iter()
                .any(|(name, value)| *name == "retry-after" && value == "3599")
        );
        // The event line rides into the detail as the evidence.
        assert!(
            error.message().contains("rate_limit_event"),
            "detail: {}",
            error.message()
        );
    }

    #[test]
    fn limit_wording_in_stdout_tail_is_429() {
        // The input of
        // `RateLimitClassification.test_limit_wording_in_stdout_tail_is_429`.
        let error = classify_failure(
            None,
            1,
            0.5,
            "",
            "You've hit your usage limit; resets at 5pm",
            None,
            None,
        );
        assert_eq!(error.status().as_u16(), 429);
    }

    #[test]
    fn silent_failure_is_502_with_honest_detail() {
        // The input of
        // `RateLimitClassification.test_silent_failure_is_502_with_honest_detail`.
        let error = classify_failure(None, 1, 0.52, "", "", None, None);
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(error.error_type(), "upstream_error");
        assert_eq!(error.message(), "claude exit 1 in 0.52s: <no output>");
    }

    #[test]
    fn stdout_tail_rides_into_detail() {
        // The input of
        // `RateLimitClassification.test_stdout_tail_rides_into_detail`.
        let error = classify_failure(None, 1, 0.4, "", "some random cli error", None, None);
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(
            error.message(),
            "claude exit 1 in 0.40s: some random cli error"
        );
    }

    #[test]
    fn stdout_tail_is_capped() {
        // The input of `RateLimitClassification.test_stdout_tail_is_capped`:
        // 200 lines of about 105 bytes each.
        let mut tail = StdoutTail::new(STDOUT_TAIL_CAP_BYTES);
        for i in 0..200 {
            tail.push(&format!("line-{i}-{}", "x".repeat(100)));
        }
        let text = tail.text();
        assert!(
            text.len() < STDOUT_TAIL_CAP_BYTES + 200,
            "the tail is capped: {} bytes",
            text.len()
        );
        assert!(text.contains("line-199-"), "the last line stays");
    }

    // ---------- 1.4.6: the response tracker

    #[test]
    fn three_blocks_count_the_usage_once() {
        let mut tracker = ResponseTracker::new();
        // One model response, one id, three `assistant` events: the CLI
        // writes one event per content block. The array keeps the blocks
        // in order; the slices below hand out one block per event.
        let blocks = [text_block("a"), text_block("b"), text_block("c")];
        let signals = feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &blocks[..1]),
                assistant_line("msg_1", &blocks[1..2]),
                assistant_line("msg_1", &blocks[2..]),
            ],
        );
        assert!(signals.is_empty(), "assistant events carry no signal");
        let totals = tracker.usage_totals();
        assert_eq!(totals.input, 10, "the usage counts once per id");
        assert_eq!(totals.output, 5);
        assert_eq!(totals.cache_read, 100);
        assert_eq!(totals.cache_write, 200);
    }

    #[test]
    fn message_stop_ends_the_window() {
        let mut tracker = ResponseTracker::new();
        let mut signals = feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[text_block("I'll check.")]),
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        assert_eq!(signals.len(), 1, "one signal: {signals:?}");
        let TrackerSignal::ResponseComplete {
            signal,
            blocks,
            usage,
        } = signals.pop().expect("one signal")
        else {
            panic!("the signal is a ResponseComplete");
        };
        assert_eq!(signal, EndSignal::MessageStop);
        assert_eq!(blocks.len(), 2, "the blocks stay in order");
        assert_eq!(blocks[0]["text"], "I'll check.");
        assert_eq!(blocks[1]["name"], "mcp__relay__read");
        assert_eq!(usage["input_tokens"], 10);
        // The window is closed afterwards: a second message_stop completes
        // nothing.
        let again = feed_lines(
            &mut tracker,
            &[r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string()],
        );
        assert!(again.is_empty(), "the window is closed: {again:?}");
    }

    #[test]
    fn the_block_count_completes_a_pending_stop() {
        let mut tracker = ResponseTracker::new();
        // The stream-events-first order, with one `assistant` event per
        // content block: the stop lands in an empty window and becomes
        // pending, and the window completes when the `assistant` events of
        // its message id are as many as its `content_block_start` events —
        // a completion at the first event would cut the second block off.
        let signals = feed_lines(
            &mut tracker,
            &[
                r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{}}}}"#.to_string(),
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}"#.to_string(),
                r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"mcp__relay__read","input":{}}}}"#.to_string(),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        assert!(signals.is_empty(), "the stop is pending: {signals:?}");
        // The first `assistant` event: one of two blocks, the window stays.
        let signals = feed_lines(
            &mut tracker,
            &[assistant_line("msg_1", &[text_block("answer")])],
        );
        assert!(
            signals.is_empty(),
            "one of two blocks does not complete: {signals:?}"
        );
        // The second `assistant` event: the counts meet, and the window
        // completes with both blocks.
        let mut signals = feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[relay_tool_block("toolu_1", "read")],
            )],
        );
        assert_eq!(signals.len(), 1, "one signal: {signals:?}");
        let TrackerSignal::ResponseComplete {
            signal,
            blocks,
            usage,
        } = signals.pop().expect("one signal")
        else {
            panic!("the block count completes the pending stop");
        };
        assert_eq!(signal, EndSignal::MessageStop);
        assert_eq!(blocks.len(), 2, "every block rides: {blocks:?}");
        assert_eq!(blocks[1]["name"], "mcp__relay__read");
        assert_eq!(usage["input_tokens"], 10);
        // The usage counts once, over the distinct id of the response.
        assert_eq!(tracker.usage_totals().input, 10);
    }

    #[test]
    fn a_result_completes_a_pending_stop() {
        let mut tracker = ResponseTracker::new();
        // The stream-events-first order, with ONE `assistant` event that
        // carries all blocks: the count is met at that event, and the
        // window completes there — with the remembered `MessageStop` —
        // before the `result` ends the turn.
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_1")),
                content_block_start(),
                content_block_start(),
                stream_event("message_stop", None),
                assistant_line(
                    "msg_1",
                    &[
                        relay_tool_block("toolu_1", "read"),
                        relay_tool_block("toolu_2", "search"),
                    ],
                ),
                r#"{"type":"result","subtype":"success","total_cost_usd":0.0}"#.to_string(),
            ],
        );
        assert_eq!(signals.len(), 2, "completion plus turn end: {signals:?}");
        let TrackerSignal::ResponseComplete { signal, blocks, .. } = &signals[0] else {
            panic!("the response completes");
        };
        assert_eq!(*signal, EndSignal::MessageStop);
        assert_eq!(blocks.len(), 2, "every block rides");
        assert!(matches!(signals[1], TrackerSignal::CliTurnEnded { .. }));
    }

    #[test]
    fn a_delivery_call_does_not_arm_the_window_that_follows() {
        // Rule 9 of the result buffer: the delivery call of the answered
        // exchange — the second call of a two-call response dispatched one
        // call at a time — arrives between the responses. Fed to the
        // tracker, it is remembered (D30) on the fresh window; it must NOT
        // complete the window of the next response before its own
        // `message_stop`. In the order of the real CLI each echo comes
        // before the stop of its block, so the count is met at every echo
        // and a mark from the remembered call would cut the follow-up to
        // one block.
        let mut tracker = ResponseTracker::new();
        assert!(
            tracker.feed_tools_call().is_empty(),
            "the call is remembered on the empty window"
        );
        // The captured order of one response with two blocks: per block
        // the `content_block_start`, the deltas, the echo of THAT block,
        // then its `content_block_stop`; `message_stop` after the last
        // stop. (The raw captures of CLI 2.1.345, the review of
        // 2026-12-17.)
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_2")),
                content_block_start_at(0, text_block("step two")),
                assistant_line("msg_2", &[text_block("step two")]),
                content_block_stop_at(0),
                content_block_start_at(1, relay_tool_block("toolu_c", "read")),
                assistant_line("msg_2", &[relay_tool_block("toolu_c", "read")]),
                content_block_stop_at(1),
                stream_event("message_stop", None),
            ],
        );
        let signal = assert_one_completion(&signals, 2);
        assert_eq!(
            signal,
            EndSignal::MessageStop,
            "the captured order completes at its own message_stop"
        );
    }

    /// One `stream_event` line of the fixture window: `message_start` with
    /// the message id of the response, or one of the end/inner types.
    fn stream_event(inner_type: &str, message_id: Option<&str>) -> String {
        match (inner_type, message_id) {
            ("message_start", Some(id)) => json!({
                "type": "stream_event",
                "event": {
                    "type": "message_start",
                    "message": { "id": id, "usage": {} },
                }
            })
            .to_string(),
            (_, _) => json!({
                "type": "stream_event",
                "event": { "type": inner_type },
            })
            .to_string(),
        }
    }

    /// One `content_block_start` line of the fixture window.
    fn content_block_start() -> String {
        json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "text", "text": "" },
            }
        })
        .to_string()
    }

    /// One `content_block_start` line with the index and the content
    /// block of the script: the fixture of the real-CLI-order tests, where
    /// the two blocks differ (text, relay call).
    fn content_block_start_at(index: usize, block: Value) -> String {
        json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_start",
                "index": index,
                "content_block": block,
            }
        })
        .to_string()
    }

    /// One `content_block_stop` line with the index of the block it
    /// closes.
    fn content_block_stop_at(index: usize) -> String {
        json!({
            "type": "stream_event",
            "event": { "type": "content_block_stop", "index": index },
        })
        .to_string()
    }

    /// Assert that the collected signals are exactly one completion with
    /// `blocks_count` blocks, and return the signal.
    fn assert_one_completion(signals: &[TrackerSignal], blocks_count: usize) -> EndSignal {
        assert_eq!(signals.len(), 1, "exactly one completion: {signals:?}");
        let TrackerSignal::ResponseComplete { signal, blocks, .. } = &signals[0] else {
            panic!("the signal is a ResponseComplete: {signals:?}");
        };
        assert_eq!(blocks.len(), blocks_count, "every block rides: {blocks:?}");
        *signal
    }

    /// The fixture window of the landing-position tests: `message_start`,
    /// three `content_block_start` events, `message_stop`, and the
    /// `assistant` events — one per block (text, relay call, relay call).
    /// The call of the test lands at `position` lines into that sequence.
    fn window_with_call_at(position: usize) -> (Vec<TrackerSignal>, EndSignal) {
        let assistant_events = [
            assistant_line("msg_1", &[text_block("answer")]),
            assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
            assistant_line("msg_1", &[relay_tool_block("toolu_2", "search")]),
        ];
        // The landing position 0 puts the call before the `message_start`
        // (the marker line moves to the front below).
        let mut lines = vec![
            stream_event("message_start", Some("msg_1")),
            content_block_start(),
            content_block_start(),
            content_block_start(),
        ];
        if position == 0 {
            lines.insert(0, "__call__".to_string());
        }
        lines.push(stream_event("message_stop", None));
        for (index, event) in assistant_events.iter().enumerate() {
            // The positions 1..=3 put the call after one of the events.
            if position == index + 1 {
                lines.push("__call__".to_string());
            }
            lines.push(event.clone());
        }
        if position == 4 {
            // The call after all events.
            lines.push("__call__".to_string());
        }
        let mut tracker = ResponseTracker::new();
        let mut signals = Vec::new();
        for line in &lines {
            if line == "__call__" {
                signals.extend(tracker.feed_tools_call());
            } else {
                let (kind, value) = parse_line(line).expect("the test line must parse");
                signals.extend(tracker.feed(kind, &value));
            }
        }
        let signal = assert_one_completion(&signals, 3);
        (signals, signal)
    }

    #[test]
    fn the_call_lands_before_the_message_start() {
        // The call arrives before any line of the response: it marks the
        // window that follows, and the count rule completes the window
        // with every block.
        let (_, signal) = window_with_call_at(0);
        assert_eq!(signal, EndSignal::MessageStop, "the stop was seen");
    }

    #[test]
    fn the_call_lands_between_the_stream_events() {
        let (_, signal) = window_with_call_at(1);
        assert_eq!(signal, EndSignal::MessageStop, "the stop was seen");
    }

    #[test]
    fn the_call_lands_after_the_stop() {
        let (_, signal) = window_with_call_at(2);
        assert_eq!(signal, EndSignal::MessageStop, "the stop was seen");
    }

    #[test]
    fn the_call_lands_after_one_of_the_block_events() {
        let (_, signal) = window_with_call_at(3);
        assert_eq!(signal, EndSignal::MessageStop, "the stop was seen");
    }

    #[test]
    fn the_call_lands_after_all_events() {
        // The count is met at the last `assistant` event, before the call
        // is processed: the completion happens there, and the late call
        // finds a closed window and signals nothing.
        let (signals, signal) = window_with_call_at(4);
        assert_eq!(signal, EndSignal::MessageStop, "the stop was seen");
        assert!(
            signals
                .iter()
                .all(|signal| matches!(signal, TrackerSignal::ResponseComplete { .. })),
            "the late call signals nothing: {signals:?}"
        );
    }

    #[test]
    fn the_review_order_stream_first_one_event_with_text_and_call() {
        // The stand-in of the review, order 1: the stream events first,
        // then ONE `assistant` event that holds the text and the call.
        // The count is met at that event.
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_1")),
                content_block_start(),
                content_block_start(),
                stream_event("message_stop", None),
                assistant_line(
                    "msg_1",
                    &[
                        text_block("Working on it."),
                        relay_tool_block("toolu_1", "read"),
                    ],
                ),
            ],
        );
        assert_one_completion(&signals, 2);
    }

    #[test]
    fn the_review_order_stream_first_one_event_per_block() {
        // The stand-in of the review, order 2: the stream events first,
        // then one `assistant` event per content block.
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_1")),
                content_block_start(),
                content_block_start(),
                stream_event("message_stop", None),
                assistant_line("msg_1", &[text_block("Working on it.")]),
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
            ],
        );
        assert_one_completion(&signals, 2);
    }

    #[test]
    fn the_review_order_assistants_first_stream_after() {
        // The stand-in of the review, order 3: the `assistant` events
        // first, the stream events after. The count is met at the
        // `message_stop`, with every block of the response — no early
        // completion with the text block, no false `LateRelayBlock`.
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[text_block("Working on it.")]),
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
                stream_event("message_start", Some("msg_1")),
                content_block_start(),
                content_block_start(),
                stream_event("message_stop", None),
            ],
        );
        assert_one_completion(&signals, 2);
    }

    #[test]
    fn a_pending_stop_survives_no_retry() {
        let mut tracker = ResponseTracker::new();
        // The sequence of the review: a stop goes pending, then the API
        // retries. The stale stop of the dead attempt must not cut the
        // retried response at its first `assistant` event: the window
        // completes once, at the last `message_stop`, with both blocks.
        let signals = feed_lines(
            &mut tracker,
            &[
                r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{}}}}"#.to_string(),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
                r#"{"type":"system","subtype":"api_retry"}"#.to_string(),
                r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_2","usage":{}}}}"#.to_string(),
                assistant_line("msg_2", &[text_block("first")]),
                assistant_line("msg_2", &[relay_tool_block("toolu_1", "read")]),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        assert_eq!(signals.len(), 1, "exactly one completion: {signals:?}");
        let TrackerSignal::ResponseComplete {
            signal,
            blocks,
            usage,
        } = &signals[0]
        else {
            panic!("the retried response completes");
        };
        assert_eq!(*signal, EndSignal::MessageStop);
        assert_eq!(blocks.len(), 2, "both blocks ride: {blocks:?}");
        assert_eq!(blocks[0]["text"], "first");
        assert_eq!(blocks[1]["name"], "mcp__relay__read");
        // The usage rides from the window of the completed response.
        assert_eq!(usage["input_tokens"], 10);
    }

    #[test]
    fn the_retry_reset_keeps_the_message_start_a_stream_event() {
        let mut tracker = ResponseTracker::new();
        // After an `api_retry`, the `message_start` of the new attempt is
        // a `stream_event` of its window: a relay `tools/call` then does
        // not end the window as a fallback — the `message_stop` does.
        let signals = feed_lines(
            &mut tracker,
            &[
                r#"{"type":"system","subtype":"api_retry"}"#.to_string(),
                r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{}}}}"#.to_string(),
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
            ],
        );
        assert!(signals.is_empty(), "no signal before the call: {signals:?}");
        let signals = tracker.feed_tools_call();
        assert!(
            signals.is_empty(),
            "the fallback must not fire for a window with stream events: {signals:?}"
        );
        let mut signals = feed_lines(
            &mut tracker,
            &[r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string()],
        );
        assert_eq!(signals.len(), 1, "one signal: {signals:?}");
        let TrackerSignal::ResponseComplete { signal, .. } = signals.pop().expect("one signal")
        else {
            panic!("the stop completes the window");
        };
        assert_eq!(signal, EndSignal::MessageStop, "not the fallback");
    }

    #[test]
    fn a_stale_stop_after_a_count_completion_is_discarded() {
        let mut tracker = ResponseTracker::new();
        // The race of D28: the count is met (the mark of a call), the
        // completion fires, and the `message_stop` line of that response
        // arrives afterwards — on the fresh window, which has no
        // `message_start` of its own and holds no block. The stale stop is
        // discarded, and the next response completes normally at its own
        // stop.
        let mut signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_1")),
                content_block_start(),
                content_block_start(),
            ],
        );
        assert!(signals.is_empty());
        // The call over the second channel marks the stream over.
        assert!(tracker.feed_tools_call().is_empty());
        // The `assistant` event meets the count: one completion, both
        // blocks.
        signals = feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[text_block("a"), relay_tool_block("toolu_1", "read")],
            )],
        );
        let signal = assert_one_completion(&signals, 2);
        assert_eq!(signal, EndSignal::ToolsCall, "no stop was seen");
        // The stop of that response lands on the fresh window: stale, no
        // signal.
        let signals = feed_lines(&mut tracker, &[stream_event("message_stop", None)]);
        assert!(
            signals.is_empty(),
            "the stale stop signals nothing: {signals:?}"
        );
        // The next response completes normally at its own stop.
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_2")),
                assistant_line("msg_2", &[text_block("next")]),
                stream_event("message_stop", None),
            ],
        );
        let signal = assert_one_completion(&signals, 1);
        assert_eq!(signal, EndSignal::MessageStop);
    }

    #[test]
    fn a_pending_stop_with_no_block_is_discarded_at_the_next_message_start() {
        let mut tracker = ResponseTracker::new();
        // The stop of an empty response goes pending — and the next
        // response starts before an `assistant` event arrived. The empty
        // pending window is dropped at the `message_start`: it must not
        // produce a completion without blocks, and the new response
        // completes at its own stop with its own block.
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_1")),
                stream_event("message_stop", None),
            ],
        );
        assert!(signals.is_empty(), "the stop is pending: {signals:?}");
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_2")),
                assistant_line("msg_2", &[text_block("next")]),
                stream_event("message_stop", None),
            ],
        );
        let signal = assert_one_completion(&signals, 1);
        assert_eq!(signal, EndSignal::MessageStop);
        let TrackerSignal::ResponseComplete { blocks, .. } = &signals[0] else {
            panic!("the signal is a ResponseComplete");
        };
        assert_eq!(blocks, &[text_block("next")]);
    }

    #[test]
    fn no_quiet_period_without_a_block() {
        // A call seen on a window that holds no block: the quiet period is
        // not armed (D32), and the last resort gives nothing — the window
        // ends at its own end signals.
        let mut tracker = ResponseTracker::new();
        assert!(
            tracker.feed_tools_call().is_empty(),
            "the call is remembered on the empty window"
        );
        assert!(!tracker.needs_quiet_period(), "no block, no quiet period");
        assert!(
            tracker.finish_window().is_empty(),
            "the last resort gives nothing"
        );
        // The same for the mark of a call on a window with stream events.
        let mut tracker = ResponseTracker::new();
        feed_lines(
            &mut tracker,
            &[stream_event("message_start", Some("msg_1"))],
        );
        assert!(
            tracker.feed_tools_call().is_empty(),
            "the call marks the stream over"
        );
        assert!(
            !tracker.needs_quiet_period(),
            "the mark alone and no block: no quiet period"
        );
        assert!(
            tracker.finish_window().is_empty(),
            "the last resort gives nothing"
        );
    }

    #[test]
    fn echoes_after_the_stop_do_not_arm_the_quiet_period() {
        // The echoes after the `message_stop` — the shape of the PLAN's
        // order (every start and stop first, then the echoes), which the
        // rule must hold for as well: in the MEASURED order of the real
        // CLI 2.1.345 (the raw captures of 2026-12-17) the echo of every
        // block precedes the stop of its block, the call goes out at that
        // stop, about 4 ms before the `message_stop`, and the
        // `message_stop` follows the last stop. Whatever the order, a
        // pause between the echoes is a slow writer, not a CLI frozen at
        // its call (the amendment of D32, 2026-12-17). Before the
        // amendment the first echo armed the
        // timer here, and a slow second echo truncated the window to the
        // text block — the trailing block then signalled `LateRelayBlock`
        // and the session ended.
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_1")),
                content_block_start_at(0, json!({ "type": "text", "text": "" })),
                content_block_stop_at(0),
                content_block_start_at(
                    1,
                    json!({
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "mcp__relay__read",
                        "input": {},
                    }),
                ),
                content_block_stop_at(1),
            ],
        );
        assert!(
            signals.is_empty(),
            "the stream announces the blocks: {signals:?}"
        );
        // The call of the response marks the stream over — before the
        // stop of its own window.
        assert!(tracker.feed_tools_call().is_empty());
        // `message_stop` goes pending: no echo has arrived yet.
        let signals = feed_lines(&mut tracker, &[stream_event("message_stop", None)]);
        assert!(signals.is_empty(), "the stop is pending: {signals:?}");
        // The first echo: one of two blocks. The window saw its
        // `message_stop`: the quiet period does not arm, and the last
        // resort ends nothing.
        let signals = feed_lines(
            &mut tracker,
            &[assistant_line("msg_1", &[text_block("Working on it.")])],
        );
        assert!(
            signals.is_empty(),
            "one of two blocks does not complete: {signals:?}"
        );
        assert!(
            !tracker.needs_quiet_period(),
            "the echoes after the stop are a slow writer, not a frozen CLI"
        );
        assert!(
            tracker.finish_window().is_empty(),
            "the last resort gives nothing"
        );
        // The second echo meets the count: the window completes with both
        // blocks and the remembered stop.
        let mut signals = feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[relay_tool_block("toolu_1", "read")],
            )],
        );
        assert_eq!(signals.len(), 1, "one signal: {signals:?}");
        let TrackerSignal::ResponseComplete { signal, blocks, .. } =
            signals.pop().expect("one signal")
        else {
            panic!("the count completes the window");
        };
        assert_eq!(signal, EndSignal::MessageStop);
        assert_eq!(blocks.len(), 2, "both blocks come back: {blocks:?}");
    }

    #[test]
    fn an_open_block_keeps_the_quiet_period_disarmed() {
        // The second gate of the amendment of 2026-12-17: a call was
        // seen, one block echo is collected — and the next
        // `content_block_start` arrives without its `content_block_stop`.
        // A pause while a block of the window is open is the argument
        // streaming of that block (the real CLI's argument deltas pause
        // above 100 ms), so the quiet period does not arm while the block
        // is open; it arms once the block closed again.
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                stream_event("message_start", Some("msg_1")),
                content_block_start_at(0, json!({ "type": "text", "text": "" })),
                content_block_stop_at(0),
                content_block_start_at(
                    1,
                    json!({
                        "type": "tool_use",
                        "id": "toolu_1",
                        "name": "mcp__relay__read",
                        "input": {},
                    }),
                ),
                content_block_stop_at(1),
                assistant_line("msg_1", &[text_block("Working on it.")]),
            ],
        );
        assert!(
            signals.is_empty(),
            "one of two blocks does not complete: {signals:?}"
        );
        assert!(tracker.feed_tools_call().is_empty());
        // No `message_stop` was seen and both announced blocks are
        // closed: the quiet period arms (the domain the amendment leaves
        // D32).
        assert!(
            tracker.needs_quiet_period(),
            "a call with a partial window and no stop arms the timer"
        );
        // The next block starts without its stop: open — the timer
        // disarms.
        let signals = feed_lines(
            &mut tracker,
            &[content_block_start_at(
                2,
                json!({ "type": "text", "text": "" }),
            )],
        );
        assert!(signals.is_empty(), "a start signals nothing: {signals:?}");
        assert!(
            !tracker.needs_quiet_period(),
            "a pause inside an open block is not the end of the stream"
        );
        assert!(
            tracker.finish_window().is_empty(),
            "the last resort ends nothing"
        );
        // The block closes: the quiet period arms again.
        let signals = feed_lines(&mut tracker, &[content_block_stop_at(2)]);
        assert!(signals.is_empty(), "a stop signals nothing: {signals:?}");
        assert!(
            tracker.needs_quiet_period(),
            "with every announced block closed the timer arms again"
        );
    }

    #[test]
    fn a_tools_call_before_the_blocks_is_remembered() {
        let mut tracker = ResponseTracker::new();
        // D30: a window without `stream_event` lines receives the relay
        // call before any `assistant` event (the CLI froze at the call).
        // The call is remembered, and the first `assistant` event after it
        // completes the window with the remembered call.
        let signals = tracker.feed_tools_call();
        assert!(
            signals.is_empty(),
            "the call is remembered, not dropped: {signals:?}"
        );
        let mut signals = feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[relay_tool_block("toolu_1", "read")],
            )],
        );
        assert_eq!(signals.len(), 1, "one signal: {signals:?}");
        let TrackerSignal::ResponseComplete { signal, blocks, .. } =
            signals.pop().expect("one signal")
        else {
            panic!("the remembered call completes at the first assistant event");
        };
        assert_eq!(signal, EndSignal::ToolsCall);
        assert_eq!(blocks.len(), 1, "the blocks of this one event ride");
        // The known limit of the plan: a second block of the same response
        // falls into a new window that no end signal completes before the
        // `result`. A text block signals nothing.
        let second = feed_lines(
            &mut tracker,
            &[assistant_line("msg_1", &[text_block("late")])],
        );
        assert!(
            second.is_empty(),
            "the second block falls into a new window"
        );
        // The turn ends, and the remembered state is gone. The window of
        // the second block completes with the `result` signal.
        let end = feed_lines(
            &mut tracker,
            &[r#"{"type":"result","subtype":"success"}"#.to_string()],
        );
        assert_eq!(end.len(), 2, "completion plus turn end: {end:?}");
        assert!(matches!(
            end[0],
            TrackerSignal::ResponseComplete {
                signal: EndSignal::Result,
                ..
            }
        ));
        assert!(matches!(end[1], TrackerSignal::CliTurnEnded { .. }));
    }

    #[test]
    fn a_late_relay_block_signals_the_session() {
        let mut tracker = ResponseTracker::new();
        // The CLI writes one event per block, and the second relay block
        // arrives after the completion: the block is late, and the session
        // of phase 2 ends with the reason `unrelayed`.
        feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        let signals = feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[relay_tool_block("toolu_2", "search")],
            )],
        );
        assert_eq!(signals.len(), 1, "one signal: {signals:?}");
        let TrackerSignal::LateRelayBlock { tool_use_id } = &signals[0] else {
            panic!("the late block signals");
        };
        assert_eq!(tool_use_id, "toolu_2");
        // An `assistant` event of another id is not late.
        let other = feed_lines(
            &mut tracker,
            &[assistant_line("msg_2", &[text_block("next")])],
        );
        assert!(other.is_empty(), "another id signals nothing: {other:?}");
    }

    #[test]
    fn an_assistant_event_with_a_null_content_completes_as_an_empty_reply() {
        let mut tracker = ResponseTracker::new();
        // The shape of a dying generation: the event reads, the window
        // completes without blocks at the `result`, and the route sees an
        // empty reply to retry.
        let signals = feed_lines(
            &mut tracker,
            &[
                r#"{"type":"assistant","message":{"content":null}}"#.to_string(),
                r#"{"type":"result","subtype":"success"}"#.to_string(),
            ],
        );
        assert_eq!(signals.len(), 2, "completion plus turn end: {signals:?}");
        let TrackerSignal::ResponseComplete { blocks, usage, .. } = &signals[0] else {
            panic!("the empty response completes");
        };
        assert!(blocks.is_empty(), "no blocks ride: {blocks:?}");
        assert_eq!(usage, &json!({}));
        assert!(matches!(signals[1], TrackerSignal::CliTurnEnded { .. }));
    }

    #[test]
    fn tools_call_ends_a_window_without_stream_events() {
        let mut tracker = ResponseTracker::new();
        feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[relay_tool_block("toolu_1", "read")],
            )],
        );
        let mut signals = tracker.feed_tools_call();
        let TrackerSignal::ResponseComplete { signal, blocks, .. } =
            signals.pop().expect("one signal")
        else {
            panic!("the call ends the window");
        };
        assert_eq!(signal, EndSignal::ToolsCall);
        assert_eq!(blocks.len(), 1);
    }

    #[test]
    fn tools_call_does_not_end_a_window_with_stream_events() {
        let mut tracker = ResponseTracker::new();
        feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{}}}"#
                    .to_string(),
            ],
        );
        assert!(
            tracker.feed_tools_call().is_empty(),
            "the window has a stream_event line"
        );
    }

    #[test]
    fn user_result_is_a_denied_call() {
        let mut tracker = ResponseTracker::new();
        feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[relay_tool_block("toolu_1", "read")],
            )],
        );
        let signals = feed_lines(
            &mut tracker,
            &[r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"denied"}]}}"#
                .to_string()],
        );
        assert_eq!(signals.len(), 2, "denied plus complete: {signals:?}");
        let TrackerSignal::DeniedCall { tool_use_ids } = &signals[0] else {
            panic!("the signal is a DeniedCall: {signals:?}");
        };
        assert_eq!(tool_use_ids, &["toolu_1".to_string()]);
        let TrackerSignal::ResponseComplete { signal, blocks, .. } = &signals[1] else {
            panic!("the response completes");
        };
        assert_eq!(*signal, EndSignal::UserResult);
        assert_eq!(blocks.len(), 1);
        // A result for an id that is not a relay call of the window
        // signals nothing.
        let other = feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_2", &[relay_tool_block("toolu_2", "read")]),
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_unknown","content":"x"}]}}"#
                    .to_string(),
            ],
        );
        assert!(other.is_empty(), "an unknown id signals nothing: {other:?}");
    }

    #[test]
    fn a_denied_call_after_the_completed_response() {
        let mut tracker = ResponseTracker::new();
        // The documented order: the response completes at the
        // `message_stop`, then the tool runs, and the CLI writes the
        // `tool_result` itself.
        let signals = feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        assert_eq!(signals.len(), 1, "the stop completed the window");
        assert!(matches!(
            signals[0],
            TrackerSignal::ResponseComplete {
                signal: EndSignal::MessageStop,
                ..
            }
        ));
        // The window is already closed; the tracker remembers the relay id
        // of the completed response, and the `user` event answers it with
        // the denial signal alone — the completion happened earlier.
        let signals = feed_lines(
            &mut tracker,
            &[r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"denied"}]}}"#
                .to_string()],
        );
        assert_eq!(signals.len(), 1, "the denial rides alone: {signals:?}");
        let TrackerSignal::DeniedCall { tool_use_ids } = &signals[0] else {
            panic!("the signal is a DeniedCall: {signals:?}");
        };
        assert_eq!(tool_use_ids, &["toolu_1".to_string()]);
        // An id that is not a relay call of the last completed response
        // signals nothing.
        let other = feed_lines(
            &mut tracker,
            &[r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_unknown","content":"x"}]}}"#
                .to_string()],
        );
        assert!(other.is_empty(), "an unknown id signals nothing");
        // `begin_turn` forgets the ids of the turn: the next request's
        // `user` events answer nothing of this turn.
        tracker.begin_turn();
        let after = feed_lines(
            &mut tracker,
            &[r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"x"}]}}"#
                .to_string()],
        );
        assert!(after.is_empty(), "begin_turn forgets the ids");
    }

    #[test]
    fn a_denied_call_names_two_ids() {
        let mut tracker = ResponseTracker::new();
        // A response with two relay calls, completed by its stop; the CLI
        // denies both in one `user` event. The signal names both ids, so
        // the session loop can check its buffer for each of them.
        feed_lines(
            &mut tracker,
            &[
                assistant_line(
                    "msg_1",
                    &[
                        relay_tool_block("toolu_1", "read"),
                        relay_tool_block("toolu_2", "search"),
                    ],
                ),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        let signals = feed_lines(
            &mut tracker,
            &[r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"denied"},{"type":"tool_result","tool_use_id":"toolu_2","content":"denied"}]}}"#
                .to_string()],
        );
        assert_eq!(signals.len(), 1, "the denial rides alone: {signals:?}");
        let TrackerSignal::DeniedCall { tool_use_ids } = &signals[0] else {
            panic!("the signal is a DeniedCall: {signals:?}");
        };
        assert_eq!(
            tool_use_ids,
            &["toolu_1".to_string(), "toolu_2".to_string()]
        );
    }

    #[test]
    fn a_late_block_is_not_a_remembered_call_completion() {
        let mut tracker = ResponseTracker::new();
        // The probe of the review: a session that awaits its results has a
        // remembered call (D30) on the fresh window — and a late relay
        // block of the completed response arrives. The block signals
        // `LateRelayBlock` and does NOT consume the remembered call: the
        // completion of the new window with `tools_call` would replace the
        // expected call.
        feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[relay_tool_block("toolu_1", "read")]),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        assert!(
            tracker.feed_tools_call().is_empty(),
            "the call is remembered"
        );
        let signals = feed_lines(
            &mut tracker,
            &[assistant_line(
                "msg_1",
                &[relay_tool_block("toolu_2", "search")],
            )],
        );
        assert_eq!(signals.len(), 1, "one signal: {signals:?}");
        assert!(matches!(
            &signals[0],
            TrackerSignal::LateRelayBlock { tool_use_id } if tool_use_id == "toolu_2"
        ));
        // The remembered call is untouched: a `result` discards it and
        // ends the turn — no second completion was produced.
        let end = feed_lines(
            &mut tracker,
            &[r#"{"type":"result","subtype":"success"}"#.to_string()],
        );
        assert_eq!(end.len(), 1, "only the turn ends: {end:?}");
        assert!(matches!(end[0], TrackerSignal::CliTurnEnded { .. }));
    }

    #[test]
    fn result_ends_the_turn() {
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[text_block("done")]),
                r#"{"type":"result","subtype":"success","total_cost_usd":0.02}"#.to_string(),
            ],
        );
        assert_eq!(signals.len(), 2, "complete plus turn end: {signals:?}");
        let TrackerSignal::ResponseComplete { signal, blocks, .. } = &signals[0] else {
            panic!("the response completes first");
        };
        assert_eq!(*signal, EndSignal::Result);
        assert_eq!(blocks.len(), 1);
        let TrackerSignal::CliTurnEnded { result } = &signals[1] else {
            panic!("the turn ends second");
        };
        assert_eq!(result["subtype"], "success");

        // A `result` after a `message_stop` only ends the turn: the window
        // was closed by the stop.
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                assistant_line("msg_1", &[text_block("done")]),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
                r#"{"type":"result","subtype":"success"}"#.to_string(),
            ],
        );
        assert_eq!(
            signals.len(),
            2,
            "the stop completed the window; only the turn ends: {signals:?}"
        );
        assert!(matches!(
            signals[0],
            TrackerSignal::ResponseComplete {
                signal: EndSignal::MessageStop,
                ..
            }
        ));
        assert!(matches!(signals[1], TrackerSignal::CliTurnEnded { .. }));
    }

    #[test]
    fn api_retry_starts_a_new_window() {
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                // The first attempt dies with an API error; the CLI writes
                // the retry marker and repeats.
                assistant_line("msg_1", &[text_block("partial")]),
                r#"{"type":"system","subtype":"api_retry"}"#.to_string(),
                assistant_line("msg_2", &[text_block("complete")]),
                r#"{"type":"stream_event","event":{"type":"message_stop"}}"#.to_string(),
            ],
        );
        assert_eq!(
            signals.len(),
            1,
            "only the second attempt completes: {signals:?}"
        );
        let TrackerSignal::ResponseComplete { blocks, .. } = &signals[0] else {
            panic!("the second attempt completes");
        };
        assert_eq!(blocks.len(), 1, "the partial attempt is dropped");
        assert_eq!(blocks[0]["text"], "complete");
        // Both attempts consumed tokens: the totals sum the distinct ids.
        assert_eq!(tracker.usage_totals().input, 20);
    }

    #[test]
    fn compact_boundary_is_signaled() {
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[r#"{"type":"system","subtype":"compact_boundary"}"#.to_string()],
        );
        assert!(matches!(signals.as_slice(), [TrackerSignal::Compacted]));
        // The init event signals once, and only the first one.
        let mut tracker = ResponseTracker::new();
        let signals = feed_lines(
            &mut tracker,
            &[
                r#"{"type":"system","subtype":"init","mcp_servers":[]}"#.to_string(),
                r#"{"type":"system","subtype":"init","mcp_servers":[]}"#.to_string(),
            ],
        );
        assert_eq!(signals.len(), 1, "only the first init signals");
        assert!(matches!(&signals[0], TrackerSignal::SystemInit(_)));
    }

    #[test]
    fn usage_is_summed_per_message_id() {
        let mut tracker = ResponseTracker::new();
        feed_lines(
            &mut tracker,
            &[
                assistant_line_with_usage("msg_1", &[text_block("a")], 10, 5),
                assistant_line_with_usage("msg_2", &[text_block("b")], 20, 7),
                assistant_line_with_usage("msg_2", &[text_block("c")], 20, 7),
            ],
        );
        let totals = tracker.usage_totals();
        assert_eq!(totals.input, 30, "each id counts once");
        assert_eq!(totals.output, 12);
    }

    #[test]
    fn begin_turn_empties_the_turn_but_keeps_the_init_flag() {
        let mut tracker = ResponseTracker::new();
        feed_lines(
            &mut tracker,
            &[
                r#"{"type":"system","subtype":"init","mcp_servers":[]}"#.to_string(),
                assistant_line("msg_1", &[text_block("done")]),
            ],
        );
        tracker.begin_turn();
        // The usage of the turn is gone.
        assert_eq!(tracker.usage_totals(), UsageTotals::default());
        // The init flag survives: the next turn signals no second init.
        let signals = feed_lines(
            &mut tracker,
            &[r#"{"type":"system","subtype":"init","mcp_servers":[]}"#.to_string()],
        );
        assert!(signals.is_empty(), "the init signals once per process");
        // The next response counts into a fresh turn.
        feed_lines(&mut tracker, &[assistant_line("msg_2", &[text_block("b")])]);
        assert_eq!(tracker.usage_totals().input, 10);
    }

    #[test]
    fn ingest_event_sums_the_cost_deltas() {
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        let mut last_total = 0.0f64;
        // Two `result` events of one process: the totals run 0.30, 0.45 —
        // the record gets the differences, 0.30 then 0.15.
        for total in [0.30, 0.45] {
            let line =
                json!({"type":"result","subtype":"success","total_cost_usd":total}).to_string();
            let (kind, value) = parse_line(&line).expect("the line must parse");
            ingest_event(&credential.quota, kind, &value, &mut last_total);
        }
        assert!((last_total - 0.45).abs() < 1e-9, "the total advanced");
        let snapshot = credential.quota.snapshot();
        assert!(
            (snapshot.state.session_cost_usd - 0.45).abs() < 1e-9,
            "cost: {}",
            snapshot.state.session_cost_usd
        );
        // A total that is not a number adds nothing and does not move the
        // running total.
        let line = json!({"type":"result","subtype":"success","total_cost_usd":null}).to_string();
        let (kind, value) = parse_line(&line).expect("the line must parse");
        ingest_event(&credential.quota, kind, &value, &mut last_total);
        assert!((last_total - 0.45).abs() < 1e-9, "the total stayed");
        let snapshot = credential.quota.snapshot();
        assert!(
            (snapshot.state.session_cost_usd - 0.45).abs() < 1e-9,
            "cost: {}",
            snapshot.state.session_cost_usd
        );
        // A rate limit event updates the record through the same function.
        let line =
            json!({"type":"rate_limit_event","rate_limit_info":{"status":"throttled"}}).to_string();
        let (kind, value) = parse_line(&line).expect("the line must parse");
        ingest_event(&credential.quota, kind, &value, &mut last_total);
        let snapshot = credential.quota.snapshot();
        assert_eq!(snapshot.state.status, "throttled");
    }

    // ---------- 1.4.6: the runners of flat mode

    /// The script of a fake CLI that answers one final turn and exits 0.
    fn final_answer_script() -> String {
        [
            "cat > /dev/null".to_string(),
            print_event(&json!({"type":"system","subtype":"init","mcp_servers":[]})),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Hello, caller."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":200}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0123})),
        ]
        .join("\n")
    }

    #[tokio::test]
    async fn final_answer_through_a_fake_cli() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        let run = run_flat_collect(
            &sh_spawn(&final_answer_script()),
            r#"{"type":"user"}"#,
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the run must answer");
        assert_eq!(run.message["content"][0]["text"], "Hello, caller.");
        assert_eq!(run.message["stop_reason"], "end_turn");
        assert_eq!(run.message["id"], "msg_1");
        assert_eq!(run.message["model"], "claude-sonnet-5-5");
        assert_eq!(run.end_signal, EndSignal::MessageStop);
        assert_eq!(run.usage.input, 10);
        assert_eq!(run.usage.output, 5);
        assert_eq!(run.usage.cache_read, 100);
        assert_eq!(run.usage.cache_write, 200);
        // The cost of the `result` event landed in the quota record.
        let snapshot = credential.quota.snapshot();
        assert!(
            (snapshot.state.session_cost_usd - 0.0123).abs() < 1e-9,
            "cost: {}",
            snapshot.state.session_cost_usd
        );
    }

    #[tokio::test]
    async fn relay_call_stops_the_cli_and_returns_every_block() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The fake CLI prints a text block and two relay tool_use blocks,
        // then freezes (the sleep stands for the MCP call that is never
        // answered). `exec` replaces the shell with the sleep, so the stop
        // of the CLI ends the sleep too and no process stays behind.
        let script = [
            "cat > /dev/null".to_string(),
            // The init event with the relay server connected: a real CLI
            // with tools writes it first, and the system/init check (D3)
            // needs it before the response.
            print_event(&json!(
                {"type":"system","subtype":"init","mcp_servers":[{"name":"relay","status":"connected"}]}
            )),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Working on it."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"toolu_1","name":"mcp__relay__read","input":{}}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"toolu_2","name":"mcp__relay__search","input":{}}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            "exec sleep 30".to_string(),
        ]
        .join("\n");
        let started = Instant::now();
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            true,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the run must return the calls");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(15),
            "the stop of the CLI must end the run early: {elapsed:?}"
        );
        assert_eq!(run.end_signal, EndSignal::MessageStop);
        assert_eq!(run.message["stop_reason"], "tool_use");
        assert_eq!(
            run.message["content"].as_array().map(Vec::len),
            Some(3),
            "every block returns: {}",
            run.message
        );
        assert_eq!(run.message["content"][0]["text"], "Working on it.");
        assert_eq!(run.message["content"][1]["name"], "mcp__relay__read");
        assert_eq!(run.message["content"][2]["name"], "mcp__relay__search");
    }

    #[tokio::test]
    async fn a_relay_call_on_the_channel_ends_the_window() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        // The fake CLI prints one assistant relay block and no
        // `stream_event`, then waits (the sleep stands for the CLI waiting
        // at the shim for a result that flat mode never sends).
        let script = [
            "cat > /dev/null".to_string(),
            // The init event with the relay server connected (D3).
            print_event(&json!(
                {"type":"system","subtype":"init","mcp_servers":[{"name":"relay","status":"connected"}]}
            )),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"toolu_1","name":"mcp__relay__read","input":{}}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            "sleep 2".to_string(),
            "exec sleep 30".to_string(),
        ]
        .join("\n");
        let (calls_tx, calls_rx) = mpsc::channel(4);
        let credential = Arc::new(test_credential(dir.path()));
        let spawn = sh_spawn(&script);
        let run = tokio::spawn(async move {
            run_flat_collect(&spawn, "{}", true, &credential, calls_rx).await
        });
        // The assistant block is on stdout long before the two seconds of
        // the script's first sleep pass; the wait below makes the send
        // deterministically later than the block.
        tokio::time::sleep(Duration::from_millis(500)).await;
        calls_tx
            .send(())
            .await
            .expect("the socket task sends while the run waits");
        let started = Instant::now();
        let run = run
            .await
            .expect("the task must join")
            .expect("the run must answer");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the fallback signal must end the run early: {:?}",
            started.elapsed()
        );
        assert_eq!(run.end_signal, EndSignal::ToolsCall);
        assert_eq!(run.message["stop_reason"], "tool_use");
        assert_eq!(run.message["content"][0]["name"], "mcp__relay__read");
    }

    #[tokio::test]
    async fn the_run_timeout_kills_and_classifies() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // A CLI that never answers, and a run limit of one second. The
        // script execs the sleep, so the SIGKILL of the run ends the
        // process itself (a forked child would keep the stderr pipe open,
        // which the bounded join of the drain task then adds to the
        // duration — its own test covers that case).
        let mut spawn = sh_spawn("exec sleep 30");
        spawn.timeout_secs = 1;
        let started = Instant::now();
        let error = run_flat_collect(&spawn, "{}", false, &credential, no_relay_calls())
            .await
            .expect_err("the run must hit its deadline");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the deadline must end the run early: {:?}",
            started.elapsed()
        );
        // The return code -9: the negated signal number of the SIGKILL.
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error.message().starts_with("claude exit -9 in"),
            "detail: {}",
            error.message()
        );
        assert!(
            error.message().contains("<no output>"),
            "the buffers of the run are the evidence: {}",
            error.message()
        );
    }

    #[tokio::test]
    async fn the_quiet_period_completes_a_partial_window() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = Arc::new(test_credential(dir.path()));
        // The plan's case for D32 in the domain the amendment of
        // 2026-12-17 leaves it: the stream announces two blocks and closes
        // both, no `message_stop` arrives — the CLI froze before the end of
        // its stream — one block echo arrives, and the relay `tools/call`
        // marks the stream over. The call marks the stream over, the quiet
        // period arms, and 100 ms of silence end the window with the block
        // that it holds. After a seen `message_stop` the quiet period no
        // longer applies (a pause there is a slow writer, not a CLI frozen
        // at its call), so the scenario carries no `message_stop` line.
        let script = [
            "cat > /dev/null".to_string(),
            // The init event with the relay server connected (D3).
            print_event(&json!(
                {"type":"system","subtype":"init","mcp_servers":[{"name":"relay","status":"connected"}]}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":5}}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_stop","index":0}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_stop","index":1}}
            )),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"partial"}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            // Silence: the CLI holds the second block event back and stays
            // alive for five seconds, so the runner is still waiting when
            // the test sends the call — under any plausible scheduler
            // delay.
            "sleep 5".to_string(),
        ]
        .join("\n");
        let (calls_tx, calls_rx) = mpsc::channel(4);
        let spawn = sh_spawn(&script);
        let run = tokio::spawn(async move {
            run_flat_collect(&spawn, "{}", true, &credential, calls_rx).await
        });
        // One second of run time before the call: the events of the script
        // were read by then even under load, and the window sits with one
        // of two blocks and no call — nothing arms the timer yet. The
        // landing position of the call is not load-bearing for the
        // outcome: an earlier call is remembered and turns into the
        // `stream_over` mark at the first stream line, and the window
        // completes the same way (D28) — the assertions below are
        // outcome-based, so the test does not depend on the ordering.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let started = Instant::now();
        calls_tx
            .send(())
            .await
            .expect("the socket task sends while the run waits");
        let run = run
            .await
            .expect("the task must join")
            .expect("the quiet period must end the run");
        // The lower bound is structural: the timer cannot fire before its
        // deadline, and it arms only after the send above. The upper bound
        // is generous on purpose — under parallel load the scheduler can
        // delay the wake-up well past 100 ms. The regression this test
        // guards against (the quiet period never arming) is caught by the
        // outcome, not by the clock: without the completion the run would
        // wait for the CLI's exit after the five seconds of script silence
        // and answer `no assistant message produced`.
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(QUIET_PERIOD_MS),
            "the timer holds its deadline: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(15),
            "the quiet period ends the run long before the CLI exits: {elapsed:?}"
        );
        // No `message_stop` was seen: the last resort completes with the
        // fallback signal `ToolsCall` (D32).
        assert_eq!(run.end_signal, EndSignal::ToolsCall, "no stop was seen");
        assert_eq!(
            run.message["content"].as_array().map(Vec::len),
            Some(1),
            "the window holds one block: {}",
            run.message
        );
        assert_eq!(run.message["content"][0]["text"], "partial");
    }

    #[tokio::test]
    async fn a_final_answer_that_pauses_after_message_stop_comes_back_whole() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // A healthy final answer that pauses 300 ms between its
        // `message_stop` line and its `assistant` event. No call was seen,
        // so the quiet period is not armed: the answer comes back whole
        // after the pause, in one CLI run.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":5}}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            "sleep 0.3".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"the whole answer"}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let started = Instant::now();
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the pause must not cut the answer");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(300),
            "the run waits out the pause: {elapsed:?}"
        );
        // The answer is whole: one CLI run, the text block, `end_turn`.
        assert_eq!(run.message["content"][0]["text"], "the whole answer");
        assert_eq!(run.message["stop_reason"], "end_turn");
        assert_eq!(run.end_signal, EndSignal::MessageStop);
    }

    #[tokio::test]
    async fn a_relay_answer_that_pauses_after_message_stop_comes_back_whole() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The same pause in a relay answer: the stream announces two
        // blocks, the stop goes pending, 300 ms of silence — and then one
        // `assistant` event holds the text block and the relay call. Both
        // blocks come back.
        let script = [
            "cat > /dev/null".to_string(),
            // The init event with the relay server connected (D3).
            print_event(&json!(
                {"type":"system","subtype":"init","mcp_servers":[{"name":"relay","status":"connected"}]}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":5}}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"mcp__relay__read","input":{}}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            "sleep 0.3".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Working on it."},{"type":"tool_use","id":"toolu_1","name":"mcp__relay__read","input":{}}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
        ]
        .join("\n");
        let started = Instant::now();
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            true,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the pause must not cut the calls");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(300),
            "the run waits out the pause: {elapsed:?}"
        );
        assert_eq!(run.end_signal, EndSignal::MessageStop);
        assert_eq!(run.message["stop_reason"], "tool_use");
        assert_eq!(
            run.message["content"].as_array().map(Vec::len),
            Some(2),
            "both blocks come back: {}",
            run.message
        );
        assert_eq!(run.message["content"][0]["text"], "Working on it.");
        assert_eq!(run.message["content"][1]["name"], "mcp__relay__read");
    }

    #[tokio::test]
    async fn one_event_per_block_with_a_pause_between_the_events_comes_back_whole() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // One `assistant` event per content block, with the second block
        // 300 ms after the first: the window between the events holds one
        // of two blocks and no call, so the quiet period stays unarmed and
        // both blocks come back.
        let script = [
            "cat > /dev/null".to_string(),
            // The init event with the relay server connected (D3).
            print_event(&json!(
                {"type":"system","subtype":"init","mcp_servers":[{"name":"relay","status":"connected"}]}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":5}}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"mcp__relay__read","input":{}}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"first"}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            "sleep 0.3".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"tool_use","id":"toolu_1","name":"mcp__relay__read","input":{}}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
        ]
        .join("\n");
        let started = Instant::now();
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            true,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the pause must not cut the second block");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(300),
            "the run waits out the pause: {elapsed:?}"
        );
        assert_eq!(run.end_signal, EndSignal::MessageStop);
        assert_eq!(
            run.message["content"].as_array().map(Vec::len),
            Some(2),
            "both blocks come back: {}",
            run.message
        );
        assert_eq!(run.message["content"][0]["text"], "first");
        assert_eq!(run.message["content"][1]["name"], "mcp__relay__read");
    }

    #[tokio::test]
    async fn no_quiet_period_without_a_stop_or_a_call() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The control of the pause tests: the stream announces one block,
        // 300 ms of silence with NO `message_stop` and NO call — nothing
        // marks the window, so nothing completes it. The window reaches
        // its `result` after the silence, and the answer carries the text
        // block with the signal `Result`.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":5}}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}
            )),
            "sleep 0.3".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"whole at the result"}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let started = Instant::now();
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the run must answer at the result");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(300),
            "the run waits out the silence: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(15),
            "the run ends at the result: {elapsed:?}"
        );
        assert_eq!(run.end_signal, EndSignal::Result);
        assert_eq!(run.message["content"][0]["text"], "whole at the result");
        assert_eq!(run.message["stop_reason"], "end_turn");
    }

    #[tokio::test]
    async fn exit_one_is_classified() {
        let _process = lock_processes().await;
        // (a) A rate_limit_event then exit 1: the 429 of the contract.
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let resets_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock must run")
            .as_secs()
            + 3600;
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":resets_at,"errorCode":"credits_required"}}
            )),
            "exit 1".to_string(),
        ]
        .join("\n");
        let credential = test_credential(dir.path());
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 429);
        assert_eq!(error.error_type(), "rate_limit_error");
        // The retry-after comes from the quota record, which the event
        // updated.
        let retry_after = error
            .headers()
            .iter()
            .find(|(name, _)| *name == "retry-after")
            .map(|(_, value)| value.clone())
            .expect("the record knows the reset");
        let retry_after: u64 = retry_after.parse().expect("a number header");
        assert!(
            retry_after > 3500 && retry_after <= 3600,
            "retry-after: {retry_after}"
        );
        assert!(
            error.message().contains("rate_limit_event"),
            "the event is the evidence: {}",
            error.message()
        );

        // (b) Exit 1 with no output: the 502 with the honest marker.
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        let error = run_flat_collect(
            &sh_spawn("cat > /dev/null; exit 1"),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error.message().contains("claude exit 1 in"),
            "detail: {}",
            error.message()
        );
        assert!(
            error.message().contains("<no output>"),
            "detail: {}",
            error.message()
        );
    }

    #[tokio::test]
    async fn no_assistant_message_is_502() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The CLI exits 0 with events but no assistant message.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!({"type":"system","subtype":"init"})),
        ]
        .join("\n");
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error
                .message()
                .starts_with("no assistant message produced in"),
            "detail: {}",
            error.message()
        );
    }

    // ---------- the system/init check of the flat runners (D3)

    #[test]
    fn relay_init_check_messages() {
        // Connected and unblamed: no problem.
        let connected = json!({
            "mcp_servers": [{ "name": "relay", "status": "connected" }],
        });
        assert_eq!(relay_init_problem(&connected), None);

        // A status that is not `connected`: the message names the status.
        let failed = json!({
            "mcp_servers": [{ "name": "relay", "status": "failed" }],
        });
        assert_eq!(
            relay_init_problem(&failed),
            Some("relay MCP server not connected: failed".to_string())
        );

        // No entry for the relay server at all: the message of the
        // missing case — the same text a runner uses for a run that wrote
        // no init event at all.
        let empty = json!({ "mcp_servers": [] });
        assert_eq!(
            relay_init_problem(&empty),
            Some(RELAY_INIT_MISSING.to_string())
        );
        assert_eq!(
            RELAY_INIT_MISSING,
            format!("{RELAY_INIT_MESSAGE_PREFIX}missing")
        );

        // An error that names the relay server: the message names the
        // error, even when the entry itself says `connected`.
        let blamed = json!({
            "mcp_servers": [{ "name": "relay", "status": "connected" }],
            "mcp_server_errors": [{ "name": "relay", "error": "the shim did not start" }],
        });
        assert_eq!(
            relay_init_problem(&blamed),
            Some("relay MCP server not connected: the shim did not start".to_string())
        );
    }

    #[tokio::test]
    async fn with_tools_an_init_without_the_relay_entry_is_502() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The fake CLI reports its MCP servers without the relay entry —
        // the shape of a CLI whose relay server did not start. The run
        // fails at the init line, before the response.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!({"type":"system","subtype":"init","mcp_servers":[]})),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Hello, caller."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            true,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("the check must fail the run");
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(
            error.message(),
            "relay MCP server not connected: missing",
            "detail: {}",
            error.message()
        );
    }

    #[tokio::test]
    async fn with_tools_a_connected_relay_answers_as_today() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The relay server connected: the check passes and the run
        // answers as before the check existed.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"system","subtype":"init","mcp_servers":[{"name":"relay","status":"connected"}]}
            )),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Hello, caller."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            true,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the connected relay must not fail the run");
        assert_eq!(run.message["content"][0]["text"], "Hello, caller.");
        assert_eq!(run.end_signal, EndSignal::MessageStop);
    }

    #[tokio::test]
    async fn with_tools_a_run_without_an_init_is_502_missing() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // No init line at all: the run fails at its first completion —
        // the `message_stop` that completes the model response — with the
        // missing message of the check.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Hello, caller."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            true,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("a run with tools and no init must fail");
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(error.message(), "relay MCP server not connected: missing");
    }

    #[tokio::test]
    async fn a_result_without_an_init_is_502_missing() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The second trigger of the missing case: a `result` event
        // without any completion the first check could ride on.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            true,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("a result event without an init must fail the run");
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(error.message(), "relay MCP server not connected: missing");
    }

    #[tokio::test]
    async fn without_tools_a_run_without_an_init_answers_as_today() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The same script as the failing test above, but the request has
        // no relay tools: no relay server to find, so no check — the run
        // answers as before the check existed. This is the path of the
        // title, summary and compaction requests.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Hello, caller."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("a run without tools takes no check");
        assert_eq!(run.message["content"][0]["text"], "Hello, caller.");
        assert_eq!(run.end_signal, EndSignal::MessageStop);
    }

    #[tokio::test]
    async fn the_result_event_line_names_the_cost_and_the_usage() {
        let _process = lock_processes().await;
        let (_guard, buffer) = capture_logs();
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The debug line of the `result` event (04-09): the numbers of
        // the event itself — the running cost total, and the usage object
        // the event carries, which covers the whole CLI turn. The usage
        // below DIFFERS from the usage of the assistant events (the turn
        // totals of the tracker): the line must print the event's
        // numbers, not the ones the `turn ok` line repeats. A flat run
        // has no session, so `sess` stays `-`.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Hello, caller."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":200}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0123,"usage":{"input_tokens":30,"output_tokens":4,"cache_read_input_tokens":300,"cache_creation_input_tokens":400}})),
        ]
        .join("\n");
        run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the run must answer");
        let text = String::from_utf8_lossy(
            &buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
        .into_owned();
        assert!(
            text.contains(
                "result event sess=- cost_usd=0.0123 in=30 out=4 cache_r=300 cache_w=400"
            ),
            "the result event line names the numbers of the event: {text}"
        );
        assert!(
            !text.contains("in=10 out=5"),
            "the line does not repeat the turn totals: {text}"
        );

        // A `result` event without the usage object: every counter prints
        // the dash of the contract.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_2","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Again."}],"stop_reason":null,"usage":{"input_tokens":7,"output_tokens":3,"cache_read_input_tokens":11,"cache_creation_input_tokens":13}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success"})),
        ]
        .join("\n");
        run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the run must answer");
        let text = String::from_utf8_lossy(
            &buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
        .into_owned();
        assert!(
            text.contains("result event sess=- cost_usd=- in=- out=- cache_r=- cache_w=-"),
            "the numbers the event does not hold print the dash: {text}"
        );
    }

    // ---------- review: a `result` event is not a success

    #[tokio::test]
    async fn a_result_event_with_a_bad_exit_is_a_failure() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The CLI answers completely, ends the turn with a `result` event
        // and exits 1: the run is a failure, the response never reaches
        // the caller (the Python proxy answers the same way).
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"looks fine"}],"stop_reason":null,"usage":{}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
            "exit 1".to_string(),
        ]
        .join("\n");
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("the exit code decides, not the result event");
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error.message().starts_with("claude exit 1 in"),
            "detail: {}",
            error.message()
        );
    }

    #[tokio::test]
    async fn an_error_result_with_a_bad_exit_is_a_failure() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The CLI reports its own failure shape (`error_during_execution`)
        // and exits 1: classified like every other non-zero exit.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"partial"}],"stop_reason":null,"usage":{}}}
            )),
            print_event(
                &json!({"type":"result","subtype":"error_during_execution","total_cost_usd":0.0}),
            ),
            "exit 1".to_string(),
        ]
        .join("\n");
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error.message().starts_with("claude exit 1 in"),
            "detail: {}",
            error.message()
        );
    }

    #[tokio::test]
    async fn a_rejected_event_before_a_result_event_is_429() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        let resets_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock must run")
            .as_secs()
            + 3600;
        // The exhausted-subscription shape: the rejection rides as a
        // `rate_limit_event`, the CLI answers and ends the turn, then
        // exits 1 — a 429 with the retry-after of the quota record.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":resets_at}}
            )),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"answer"}],"stop_reason":null,"usage":{}}}
            )),
            print_event(&json!({"type":"result","subtype":"success"})),
            "exit 1".to_string(),
        ]
        .join("\n");
        let error = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 429);
        assert_eq!(error.error_type(), "rate_limit_error");
        let retry_after = error
            .headers()
            .iter()
            .find(|(name, _)| *name == "retry-after")
            .map(|(_, value)| value.clone())
            .expect("the record knows the reset");
        let retry_after: u64 = retry_after.parse().expect("a number header");
        assert!(
            retry_after > 3500 && retry_after <= 3600,
            "retry-after: {retry_after}"
        );
    }

    // ---------- review: lossy stdout lines

    #[tokio::test]
    async fn a_line_that_is_not_utf8_does_not_end_the_run() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // One line with a bare 0xff byte, then a complete answer: the bad
        // line is skipped with replacement characters, the run answers.
        let script = [
            "cat > /dev/null".to_string(),
            r#"printf '\xff\n'"#.to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"still here"}],"stop_reason":null,"usage":{}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success"})),
        ]
        .join("\n");
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the run must answer");
        assert_eq!(run.message["content"][0]["text"], "still here");
        assert_eq!(run.message["stop_reason"], "end_turn");
    }

    // ---------- review: the stderr join has a limit

    #[tokio::test]
    async fn a_grandchild_on_stderr_does_not_hold_the_run() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = test_credential(dir.path());
        // The grandchild keeps the stderr pipe open for ten seconds after
        // the CLI exited; the bounded join of the drain task must end the
        // run anyway, with the answer of the turn.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"done"}],"stop_reason":null,"usage":{}}}
            )),
            print_event(&json!({"type":"result","subtype":"success"})),
            // stdout goes to /dev/null so the stdout pipe reaches EOF at
            // the exit of the CLI; the stderr of the grandchild stays on
            // the pipe of the CLI.
            "sleep 10 >/dev/null &".to_string(),
            "exit 0".to_string(),
        ]
        .join("\n");
        let started = Instant::now();
        let run = run_flat_collect(
            &sh_spawn(&script),
            "{}",
            false,
            &credential,
            no_relay_calls(),
        )
        .await
        .expect("the run must answer");
        // The process group of the CLI ends with its exit, so the
        // grandchild cannot hold the stderr open: the run returns at once.
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the group end frees the run: {:?}",
            started.elapsed()
        );
        assert_eq!(run.message["content"][0]["text"], "done");
    }

    #[tokio::test]
    async fn passthrough_starts_at_the_first_stream_event() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = Arc::new(test_credential(dir.path()));
        // A non-stream event first: it does not start the response.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"assistant","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Hello."}],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":5}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":100,"cache_creation_input_tokens":200}}}}
            )),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}}
            )),
            print_event(&json!({"type":"stream_event","event":{"type":"message_stop"}})),
            print_event(&json!({"type":"result","subtype":"success","total_cost_usd":0.0})),
        ]
        .join("\n");
        let passthrough = start_passthrough(&sh_spawn(&script), "{}", credential)
            .await
            .expect("the run must stream");
        assert!(
            passthrough
                .first_chunk
                .starts_with(b"event: message_start\n"),
            "first chunk: {:?}",
            passthrough.first_chunk
        );
        // The body carries the first chunk and the later ones, in order.
        let body = axum::body::to_bytes(passthrough.body, usize::MAX)
            .await
            .expect("the body must collect");
        let text = String::from_utf8(body.to_vec()).expect("the body is UTF-8");
        assert!(text.starts_with("event: message_start\n"), "body: {text}");
        assert!(text.contains("event: message_delta\n"), "body: {text}");
        assert!(text.contains("event: message_stop\n"), "body: {text}");
        assert!(
            !text.contains("event: assistant"),
            "non-stream events do not ride: {text}"
        );
        // The usage: the last `message_start` merged with the last
        // `message_delta`.
        let usage = *passthrough
            .usage
            .lock()
            .expect("no poisoned lock in the test");
        assert_eq!(usage.input, 10);
        assert_eq!(usage.output, 7, "the delta overwrites the start");
        assert_eq!(usage.cache_read, 100);
        assert_eq!(usage.cache_write, 200);
    }

    #[tokio::test]
    async fn passthrough_failure_before_the_first_event_is_an_error() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = Arc::new(test_credential(dir.path()));
        // Exit 1 with no output and no stream event: a real HTTP error.
        let error = start_passthrough(&sh_spawn("cat > /dev/null; exit 1"), "{}", credential)
            .await
            .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error.message().contains("claude exit 1 in"),
            "detail: {}",
            error.message()
        );
        assert!(
            error.message().contains("<no output>"),
            "detail: {}",
            error.message()
        );
    }

    #[tokio::test]
    async fn passthrough_failure_after_the_first_event_is_an_error_event() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        // The first stream_event arrives (the response is on the way), then
        // the CLI dies with limit wording on stderr.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{}}}}
            )),
            "echo 'you hit your usage limit' >&2".to_string(),
            "exit 1".to_string(),
        ]
        .join("\n");
        let credential = Arc::new(test_credential(dir.path()));
        let passthrough = start_passthrough(&sh_spawn(&script), "{}", credential)
            .await
            .expect("the first event must arrive");
        let body = axum::body::to_bytes(passthrough.body, usize::MAX)
            .await
            .expect("the body must collect");
        let text = String::from_utf8(body.to_vec()).expect("the body is UTF-8");
        // The error event carries the rate-limit type and the exit
        // evidence.
        assert!(text.contains("event: error\n"), "body: {text}");
        assert!(text.contains("rate_limit_error"), "body: {text}");
        assert!(
            text.contains("claude exit 1: you hit your usage limit"),
            "body: {text}"
        );

        // Without limit wording the error event is an upstream error.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{}}}}
            )),
            "echo 'boom' >&2".to_string(),
            "exit 1".to_string(),
        ]
        .join("\n");
        let credential = Arc::new(test_credential(dir.path()));
        let passthrough = start_passthrough(&sh_spawn(&script), "{}", credential)
            .await
            .expect("the first event must arrive");
        let body = axum::body::to_bytes(passthrough.body, usize::MAX)
            .await
            .expect("the body must collect");
        let text = String::from_utf8(body.to_vec()).expect("the body is UTF-8");
        assert!(text.contains("upstream_error"), "body: {text}");
        assert!(text.contains("claude exit 1: boom"), "body: {text}");
    }

    #[tokio::test]
    async fn passthrough_rate_limit_event_after_the_first_event_is_rate_limit_error() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        // The 2026-12-15 shape: the first stream_event is on the way, then
        // the rejection arrives as a `rate_limit_event`, then the CLI
        // exits 1 with an empty stderr. The error event of the body must
        // be a rate-limit error — the event rides into the classification
        // even though it came after the first byte.
        let resets_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock must run")
            .as_secs()
            + 3600;
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{}}}}
            )),
            print_event(&json!(
                {"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":resets_at}}
            )),
            "exit 1".to_string(),
        ]
        .join("\n");
        let credential = Arc::new(test_credential(dir.path()));
        let passthrough = start_passthrough(&sh_spawn(&script), "{}", credential)
            .await
            .expect("the first event must arrive");
        let body = axum::body::to_bytes(passthrough.body, usize::MAX)
            .await
            .expect("the body must collect");
        let text = String::from_utf8(body.to_vec()).expect("the body is UTF-8");
        assert!(text.contains("event: error\n"), "body: {text}");
        assert!(text.contains("rate_limit_error"), "body: {text}");
        assert!(
            text.contains("claude exit 1: <empty>"),
            "the stderr is empty, the marker is honest: {text}"
        );
    }

    #[tokio::test]
    async fn passthrough_without_a_stream_event_is_502() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = Arc::new(test_credential(dir.path()));
        // Exit 0 with events but without one stream_event.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!({"type":"system","subtype":"init"})),
        ]
        .join("\n");
        let error = start_passthrough(&sh_spawn(&script), "{}", credential)
            .await
            .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 502);
        assert!(
            error
                .message()
                .starts_with("claude produced no stream events in"),
            "detail: {}",
            error.message()
        );
    }

    #[tokio::test]
    async fn passthrough_with_relay_tools_and_a_bad_init_is_502() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let credential = Arc::new(test_credential(dir.path()));
        // The runner reads "the request has relay tools" from its spawn:
        // the route builds the `--mcp-config` with the relay server
        // exactly for a request with tools. The fake CLI reports an init
        // without the relay entry, and the check fails the run before the
        // first byte.
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!({"type":"system","subtype":"init","mcp_servers":[]})),
        ]
        .join("\n");
        let mut spawn = sh_spawn(&script);
        // The arguments behind the script: `sh -c script a b …` binds
        // them to $0, $1, …, and the script ignores them, so the argv
        // below is what `spawn_has_relay_tools` reads.
        spawn.argv.extend([
            "--mcp-config".to_string(),
            r#"{"mcpServers":{"relay":{"command":"/bin/true","args":[]}}}"#.to_string(),
        ]);
        let error = start_passthrough(&spawn, "{}", credential)
            .await
            .expect_err("the check must fail the run");
        assert_eq!(error.status().as_u16(), 502);
        assert_eq!(error.message(), "relay MCP server not connected: missing");
    }

    #[tokio::test]
    async fn passthrough_with_relay_tools_a_rate_limit_event_and_no_init_is_429() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        // The classification of the exit comes before the missing-init
        // check (as the collect runner classifies): the CLI writes a
        // `rate_limit_event`, exits 1, and never wrote the init. The run
        // answers 429 with its retry-after — the shape the caller must
        // see — not the 502 of the failed check.
        let resets_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock must run")
            .as_secs()
            + 3600;
        let script = [
            "cat > /dev/null".to_string(),
            print_event(&json!(
                {"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":resets_at,"errorCode":"credits_required"}}
            )),
            "exit 1".to_string(),
        ]
        .join("\n");
        let credential = Arc::new(test_credential(dir.path()));
        let mut spawn = sh_spawn(&script);
        spawn.argv.extend([
            "--mcp-config".to_string(),
            r#"{"mcpServers":{"relay":{"command":"/bin/true","args":[]}}}"#.to_string(),
        ]);
        let error = start_passthrough(&spawn, "{}", credential)
            .await
            .expect_err("the run must fail");
        assert_eq!(error.status().as_u16(), 429);
        assert_eq!(error.error_type(), "rate_limit_error");
        let retry_after = error
            .headers()
            .iter()
            .find(|(name, _)| *name == "retry-after")
            .map(|(_, value)| value.clone())
            .expect("the record knows the reset");
        let retry_after: u64 = retry_after.parse().expect("a number header");
        assert!(
            retry_after > 0 && retry_after <= 3600,
            "the retry-after holds the reset of the event: {retry_after}"
        );
    }

    /// The stdin newline at the choke point: `write_line` frames the line
    /// with exactly one newline, whatever the caller passes — the same
    /// bytes go out with and without the trailing newline of the line.
    #[tokio::test]
    async fn write_line_frames_the_line_with_exactly_one_newline() {
        let _process = lock_processes().await;
        let dir = tempfile::tempdir().expect("the temp dir must exist");
        let log = dir.path().join("stdin.log");
        // The stub copies its stdin into the file, byte for byte, and
        // exits at the end of stdin. The path of the tempdir carries no
        // shell metacharacters.
        let spawn = sh_spawn(&format!("cat > {}", log.display()));
        // The rendering of the transcript: the line WITH its newline.
        let mut process = CliProcess::start(&spawn).expect("the process must start");
        process.write_line("{\"a\":1}\n").await.expect("the write");
        process.close_stdin();
        let _ = process.wait().await;
        let with_newline = std::fs::read(&log).expect("the log must read");
        // The same line without its newline.
        std::fs::remove_file(&log).expect("the log must go");
        let mut process = CliProcess::start(&spawn).expect("the process must start");
        process.write_line("{\"a\":1}").await.expect("the write");
        process.close_stdin();
        let _ = process.wait().await;
        let without_newline = std::fs::read(&log).expect("the log must read");
        assert_eq!(
            with_newline, without_newline,
            "the same bytes with and without the trailing newline"
        );
        assert_eq!(
            with_newline,
            b"{\"a\":1}\n".to_vec(),
            "exactly one newline frames the line: {:?}",
            String::from_utf8_lossy(&with_newline)
        );
    }
}
