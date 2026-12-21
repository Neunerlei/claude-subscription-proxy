# 4.7. Rust shape examples

These examples show the skeleton of the crate and two functions with a Rust
concept that the code needs at that place. They are not complete
implementations. The code compiles as shown. The tests of the scratch build
ran `spawn_cli` and the parser.

## `Cargo.toml`

The manifest declares the library and the two binaries. `required-features`
keeps the stub CLI out of a release build.

```toml
[package]
name = "claude-subscription-proxy"
version = "2.0.0"
edition = "2024"

[lib]
name = "claude_subscription_proxy"
path = "src/lib.rs"

[[bin]]
name = "claude-subscription-proxy"
path = "src/main.rs"

[[bin]]
name = "stub-claude"
path = "src/bin/stub_claude.rs"
required-features = ["test-stubs"]

[features]
test-stubs = []

[dependencies]
axum = "0.8"
tokio = { version = "1", features = ["full"] }
serde = { version = "1", features = ["derive"] }
serde_json = { version = "1", features = ["preserve_order"] }
sha2 = "0.10"
hex = "0.4"
uuid = { version = "1", features = ["v4"] }
regex = "1"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
libc = "0.2"
anyhow = "1"
tempfile = "3"
async-stream = "0.3"
```

The entry of the binary is in
[04-03-relay.example.md](04-03-relay.example.md).

## `rust-toolchain.toml`

```toml
[toolchain]
channel = "1.97"
```

## `src/lib.rs`

Rust has a module tree. A module is part of the build only when a file
declares it. `pub` makes a module visible to the other crates and to the tests.

```rust
//! claude-subscription-proxy v2: the library behind the binary.
//! The integration tests in `tests/` use this library.

pub mod anthropic;
pub mod auth;
pub mod cli;
pub mod config;
pub mod credentials;
pub mod error;
pub mod matching;
pub mod memory;
pub mod relay;
pub mod routes;
pub mod session;
pub mod shim;
pub mod transcript;
```

## Reading the output of the CLI

`src/cli.rs`. Each line of the CLI is a JSON object. The proxy reads the type
of the line first. Then it reads the fields. A field of another form then
cannot hide the type of the event: a `result` line always ends a CLI turn.

```rust
use serde::Deserialize;
use serde_json::Value;

/// The `type` of one output line of the CLI. The type decides what the proxy
/// does with the line.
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

/// Read the line as JSON and get its type. `None` when the line is not a JSON
/// object. The fields of the event are read in a second step.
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
pub fn is_message_stop(value: &Value) -> bool {
    value.get("event").and_then(|e| e.get("type")).and_then(Value::as_str)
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
    pub id: String,
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default)]
    pub usage: Value,
}

/// `result`: ends a CLI turn. `subtype` is `success` or `error_*`.
#[derive(Debug, Deserialize)]
pub struct ResultEvent {
    pub subtype: String,
    /// A running total for the process, as a number. `Null` when the field is
    /// absent. The cost of a CLI turn is the difference to the previous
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

/// Read the fields of an event. `None` when a field has another form. The kind
/// of the event stays valid in that case.
pub fn read_fields<T: serde::de::DeserializeOwned>(value: &Value) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}
```

- `#[derive(Deserialize)]` makes the struct read itself from JSON. This is
  serde.
- `#[serde(default)]` gives an absent field the default value of its type.
- `read_fields` is generic: `T` can be any type that reads itself from JSON.
- `Option` is the type for "a value or nothing". `?` gives `None` back to the
  caller when the line is not JSON.
- `CliEventKind::Other` is load-bearing. A new version of the CLI can add an
  event type. The proxy must not stop on an unknown type.

## Start of a CLI process with the OOM score

`src/cli.rs`. The function is in the library. `pre_exec` is the only `unsafe`
code of the crate.

```rust
/// The working directory of every CLI. `/tmp` is inert for the model.
pub const CLI_CWD: &str = "/tmp";

/// Start one CLI process.
///
/// * `argv` - the complete command, `argv[0]` is the binary.
/// * `env` - the complete environment of the child. The caller removed the
///   credential variables of the container and added the ones of the request.
/// * `oom_score_adj` - the OOM score of the child: 500 for a CLI, so that the
///   kernel stops a CLI before it stops the proxy.
pub fn spawn_cli(
    argv: &[String],
    env: &[(String, String)],
    oom_score_adj: i32,
) -> std::io::Result<tokio::process::Child> {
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
    // and `exec`: it must not allocate and must not lock.
    let text = format!("{oom_score_adj}\n");
    let path = c"/proc/self/oom_score_adj";
    // SAFETY: the closure runs in the child before `exec`. It calls only
    // `open`, `write` and `close`, which are safe to call at that point.
    unsafe {
        command.pre_exec(move || {
            let fd = libc::open(path.as_ptr(), libc::O_WRONLY);
            if fd >= 0 {
                let mut written = 0usize;
                while written < text.len() {
                    let n = libc::write(
                        fd,
                        text[written..].as_ptr().cast(),
                        text.len() - written,
                    );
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
```

- `env_clear` and `envs` give the child a complete environment. The proxy
  computes the list: the environment of the container without four variables,
  plus the variables of the request.
- `kill_on_drop(true)` stops the CLI when the owner of the `Child` value goes
  away. This is ownership: the `Session` owns the child.
- `pre_exec` is a method of the `Command` of tokio. The closure moves `text`
  and `path` into the child. `format!` runs in the parent: a closure between
  `fork` and `exec` must not allocate memory.
- `move` makes the closure the owner of `text` and `path`.
- `c"..."` is a C string literal: the bytes end with a NUL byte, which
  `libc::open` needs. A plain string literal gives no guarantee for that
  byte, and the call then reads past the end of the path.
- `text[written..]` is a slice of the text: a borrow, not a copy.
