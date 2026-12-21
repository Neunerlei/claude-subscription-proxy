# 4.7. Rust shape

## Contract

v2 is one new crate. The crate builds one library and two binaries. The
library holds the complete service. One binary is the service: the HTTP server
and the `relay` subcommand. The other binary is the stub CLI for tests.

- Stack: axum, tokio, serde. The dependencies are locked in `Cargo.lock`.
- v2 does not copy code from the Python proxy or from the Rust PoC. Both are
  references for behavior and for the container pattern.
- Flat mode and live mode share one `Session` type.
- Each module has one concern.
- The README and the plan explain each Rust concept at the place where the code
  uses it.

Source: Part 7 of `IDEA.md`. Examples: [04-07-rust-shape.example.md](04-07-rust-shape.example.md).

## Crate layout

```
claude-subscription-proxy/
├── Cargo.toml
├── Cargo.lock
├── rust-toolchain.toml
├── .dockerignore
├── .gitignore
├── Dockerfile
├── .github/scripts/sync-cargo-lock.js   the hook of the release pipeline
├── .github/workflows/release.yml
├── README.md
├── container/custom/nginx/proxy/   the nginx snippet of the service
├── src/
│   ├── lib.rs
│   ├── main.rs
│   ├── config.rs
│   ├── error.rs
│   ├── auth.rs
│   ├── credentials.rs
│   ├── anthropic.rs
│   ├── transcript.rs
│   ├── matching.rs
│   ├── cli.rs
│   ├── session.rs
│   ├── relay.rs
│   ├── shim.rs
│   ├── memory.rs
│   ├── routes.rs
│   └── bin/stub_claude.rs
├── tests/
│   ├── common/mod.rs
│   ├── endpoints.rs
│   ├── flat_relay.rs
│   ├── relay_binary.rs
│   ├── live_flow.rs
│   ├── live_sessions.rs
│   └── shim.rs
├── probes/
│   ├── acceptance_report.py
│   ├── test_acceptance_report.py
│   ├── upstream_checks.py
│   └── test_upstream_checks.py
└── ideas/v2-rust-live-sessions/
```

## Modules

| File | Responsibility | Rust concept |
|---|---|---|
| `lib.rs` | The module tree. The integration tests use the library. | Modules and visibility |
| `main.rs` | The entry. `relay` runs the shim. Otherwise the server starts. | `Option` |
| `config.rs` | Every `PROXY_*` variable in one struct. The validation runs at start. | A struct, `Result` |
| `error.rs` | `ApiError`: the Anthropic error bodies and the status codes. | A trait (`IntoResponse`) |
| `auth.rs` | The Bearer token and `x-api-key`. The prefix check. | `Option` and `?` |
| `credentials.rs` | The credential registry, the quota record, the state directories. | Ownership, a file write with rename |
| `anthropic.rs` | The request and response types, `is_empty_reply`, the synthetic SSE, the model list. | Serde derive |
| `transcript.rs` | The messages of a request as the first user message. | Iterators and closures |
| `matching.rs` | Canonical JSON, hashes, the match view, the candidate selection. | `BTreeMap`, recursion on `Value` |
| `cli.rs` | The process start, the environment, the event parsing, the failure classifier, the buffers. | `tokio::process`, an internally tagged enum |
| `session.rs` | The `Session` type, the states, the registry, the session loop, the limits. | An actor task, `tokio::select!`, channels, `Drop` |
| `relay.rs` | The entries of `tools/list`, the name map, the translation, the result buffer, the conversion. | A map, pattern matching |
| `shim.rs` | The `relay` subcommand: the pipe. | One `poll` loop over two descriptors; `unsafe` for `poll` |
| `memory.rs` | The reader of the cgroup files and the admission rule. | A function with a path parameter (for the tests) |
| `routes.rs` | The handlers and the flow of a request. | async handlers, extractors |

## Dependencies

| Crate | Use |
|---|---|
| `axum` 0.8 | The HTTP server and the router. A path parameter has the form `{model_id}`. |
| `tokio` 1, features `full` | The runtime: tasks, timers, processes, signals, Unix sockets, channels. |
| `serde` 1, `serde_json` 1 (`preserve_order`) | JSON. The order of the input stays, so `matching.rs` sorts the keys. |
| `sha2` 0.10, `hex` 0.4 | The credential key and the content hashes. |
| `uuid` 1 (`v4`) | The session ids and the `request_id` of a 429. |
| `regex` 1 | The rate-limit regex of the failure classifier. |
| `tracing` 0.1, `tracing-subscriber` 0.3 (`env-filter`) | The log lines. `PROXY_LOG_LEVEL` is the filter. |
| `libc` 0.2 | `oom_score_adj`, SIGINT, SIGKILL. |
| `anyhow` 1 | The errors of the start of the server. Not on the request path. |
| `tempfile` 3 | The file of a long system prompt. |
| `async-stream` 0.3 | The SSE body of the passthrough path. |

- Commit `Cargo.lock`. Build with `--locked`. This is the equivalent of the
  `uv.lock` file of the Python proxy.
- The feature `test-stubs` builds the binary `stub-claude`. The release build
  does not have the feature.

## Toolchain

| Rule | Detail |
|---|---|
| Edition | 2024. |
| Channel | `rust-toolchain.toml` with `channel = "1.97"`. The dev machine has 1.97.1. |
| Builder image | `rust:1.97-slim-trixie`. The base image is Debian 13 (trixie). See [04-08-container-and-deployment.md](04-08-container-and-deployment.md). |

## The stub CLI

The stub CLI speaks the protocol of the CLI without a model and without a
credential.

| Rule | Detail |
|---|---|
| Binary | `src/bin/stub_claude.rs`, name `stub-claude`, feature `test-stubs`. |
| Input | The path of a JSON script in the variable `STUB_SCRIPT`. |
| stdin | The stub reads user lines, as the CLI does. |
| stdout | The stub writes the events of the script: `system`, `assistant`, `user`, `stream_event`, `result`, `rate_limit_event`. |
| MCP | The stub starts the shim that `--mcp-config` names. It sends `initialize` and `tools/list`. It sends the `tools/call` requests of the script in parallel or one after the other. |
| Control | The script sets: the number of content blocks, the exit code, a sleep, a compaction event, an empty reply, the size of a result. |

Reason: the pattern exists in `test_proxy.py` (`test_relay_capture_kills_stub`).
The stub makes the tests complete without the real CLI and without a
credential.

## Kinds of tests

| Kind | Place | Content |
|---|---|---|
| Unit tests | In the module files, under `#[cfg(test)]` | The 22 ported tests of [04-02-behavior-parity.md](04-02-behavior-parity.md), and each pure function. |
| Integration tests | `tests/` | The real server in the test process. The real `relay` subcommand: `PROXY_RELAY_BIN` is `env!("CARGO_BIN_EXE_claude-subscription-proxy")`. The stub CLI as `CLAUDE_BIN`. |
| Checks after the deploy | `probes/` | See [04-11-probes.md](04-11-probes.md). |

## Scenarios of the integration tests

Flat mode:

1. Each endpoint: 401 with no credential and with another prefix, 400 for the
   two bodies, 413 above the limit, `/v1/models`, `/v1/models/{id}`, `/health`, `/quota`.
2. A relay response with two content blocks: text, then two `tool_use` blocks.
   The caller receives every block.
3. A final answer: text and `end_turn`.
4. The passthrough stream, with a failure before the first event and after it.
5. The empty reply, then a reply. The empty reply two times.
6. The 429 contract with the three shapes of the classifier. The 502 contract.

Live mode:

7. A session over three turns: tool results, a new user message, a final answer.
8. Parallel dispatch of two calls. Dispatch one call at a time.
9. Two identical calls.
10. Each fallback reason of the table in
    [04-04-session-lifecycle.md](04-04-session-lifecycle.md).
11. A result above 500,000 characters. A result with more than 32 images. A
    result with a `document` block. Each one is a fallback (`oversize`,
    `shape`) and then a fresh start (D1); flat mode when admission refuses.
12. An error result: the marker line, `isError: false`.
13. The corrective turn, and the flat retry after a second empty reply.
14. The caller goes away: the grace time, a request that attaches in the grace
    time, and the close after the grace time.
15. A repeated request during a turn, and after the turn.
16. A compaction event: the response is complete, then the session closes.
17. `system/init` without the relay server: 502.
18. A denied call: the `user` event with a tool result. A late block.
19. The idle time, the held time, the maximum age, the two caps.
20. The memory line with a false cgroup directory in a temporary directory.
21. A live session with `stream_event` lines on one model response and without them on the response with relay calls. The fallback signal ends that response.

## Gates

A change is complete when these commands pass without a message:

```text
cargo fmt --check
cargo clippy --locked --all-targets --features test-stubs -- -D warnings
cargo test --locked --features test-stubs
cargo test --locked --lib
cargo build --release --locked
```

## Code conventions

| Rule |
|---|
| Each module starts with a doc comment (`//!`). The comment says what the module does and names the Rust concept that the module uses. |
| A comment says why the code does something. |
| Each public function has a doc comment (`///`) with one line per argument. |
| `unsafe` is only in the control of the CLI process and the socket directory: `pre_exec`, the signals and `poll` in `cli.rs` and `shim.rs`, `geteuid` in `relay.rs`, and a signal that an integration test sends to a process. Each block has a `SAFETY` comment. |
| No `unwrap` on the path of a request. An HTTP error is an `ApiError`. The start of the server uses `anyhow`. |
| The service is a library with a thin binary. The integration tests use the library. |
| Names in code and in comments are English. |
| A new dependency needs a line in the table above. |
