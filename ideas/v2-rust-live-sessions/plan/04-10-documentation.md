# 4.10. Documentation and the learning goal

## Contract

The README of v2 is a new document for a new product. Its first reader is the
author. The author knows the gateway and the job of the proxy and is new to
Rust (Decisions, questions 4 and 5). The plan and the code comments have the
same goal: they explain each Rust concept at the place where the code uses it.

- The README teaches the service to a reader who is new to Rust.
- The README states the status honestly.
- The README of v2 is the README of the code repository
  `Neunerlei/claude-subscription-proxy` (D35). `piglet/README.md` loses the
  row of the service: `ops` houses only the compose file.

Source: Part 10 of `IDEA.md`.

## Parts of the README

| # | Part | Content |
|---|---|---|
| 1 | Purpose | What v2 is. The chain: client → gateway → proxy → CLI. The job of each part. |
| 2 | How it works | Flat mode with one diagram. Live mode with one diagram: the session, the relay channel, the tool results as MCP results. |
| 3 | Endpoints and authentication | The table of [01-01-contracts-and-stability.md](01-01-contracts-and-stability.md). |
| 4 | Configuration | One table of each `PROXY_*` variable with its default and its meaning. |
| 5 | Operation | The log lines. How to read the cache numbers. When a request runs in flat mode. `/health`. The memory lines. |
| 6 | The session header | Which headers the proxy reads. The gateway setting. |
| 7 | Rollback | Back to the previous image: pin its tag in the compose file of `ops`. Back to the Python proxy: build it from `history/` (D34, D35). |
| 8 | The checks against the upstream | How to run the acceptance task. How to run the report. |
| 9 | The image and the pipeline | The two stages. The pipeline: the jobs, the version rule and the tags. The pinned version of the CLI and how to change it. |
| 10 | The plugin example | The OpenCode plugin that sends the session header. An example, not a part of the product. |
| 11 | Rust concepts | See below. |
| 12 | Development | The gates. The stub CLI. The layout of the crate. The probes. The pipeline. |

## Rules for the README

- The README documents the deployment: the pipeline makes the image after a
  merged pull request (D36), and Dokploy deploys the compose file of `ops`.
  It does not document a manual first-time setup on piglet.
- A part "Local verification" shows the commands for a development machine:
  the gates, the image build, and `curl http://localhost/health` from a
  local container (through nginx, port 80).
- The README copies no text from the README of the PoC. The PoC README shows
  the tone: it explains the compilation model and cargo next to the code.
- The README names no colleague and no review.

## The Rust concepts

| Concept | What the README says | The file that uses it |
|---|---|---|
| Ownership | Each value has one owner. The owner goes away, and `drop` runs. | `session.rs`: the session owns the child process. `kill_on_drop`. |
| Borrowing | A function can use a value through a reference without a copy. | `matching.rs`: `&Value`. |
| Enums with data and `match` | A type with a fixed set of variants. A variant can hold values. | `session.rs`: `SessionState`, `FallbackReason`. |
| Traits and derive | A trait is a set of methods. `derive` makes the compiler write them. | `anthropic.rs`: `Deserialize`. `error.rs`: `IntoResponse`. |
| `Result` and `?` | A function gives a value or an error. `?` gives the error to the caller. | `config.rs`. |
| async and await | A task waits without a thread. The runtime drives many tasks. | `routes.rs`, `session.rs`. |
| Tasks and channels | Tasks talk through channels: `mpsc`, `oneshot`, `watch`. | `session.rs`: the session loop. |
| Cancellation by drop | A task that is not needed anymore is dropped. Its guards run. | `session.rs`: the attached guard. |
| `Arc` and atomics | A value shared by many tasks. A counter without a lock. | `session.rs`: the attached requests. |
| Serde | JSON becomes a struct, and a struct becomes JSON. | `cli.rs`, `anthropic.rs`. |
| Synchronous against asynchronous | The shim is synchronous. The server is asynchronous. | `shim.rs`, `main.rs`. |
| `unsafe` | Code with a rule that the compiler cannot check. | `cli.rs`: `pre_exec`. |

## Status in the README

The README states:

- the version: v2.0;
- the number of users: one;
- v2 serves live mode only; the way back is a pinned image tag or the Python
  proxy from `history/` (D34, D35);
- the pinned version of the CLI;
- which checks against the upstream passed, with the date;
- the open points of [07-open-questions.md](07-open-questions.md) that concern the operation.

## Other documents

| Document | Change |
|---|---|
| `piglet/README.md` | The row of the service goes away: `ops` houses only the compose file (D35). |
| `piglet/ai/litellm/README.md` | One sentence: the gateway forwards the client headers of the two claude groups. |
| `ideas/v2-rust-live-sessions/agent-notes.md` | The process state, at the end of each phase. |
