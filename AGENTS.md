# Agents

This file is the entry point for coding agents that work in this repository.

## Read before you change

| Read this file | Before you |
| --- | --- |
| [ideas/v2-rust-live-sessions/plan/README.md](ideas/v2-rust-live-sessions/plan/README.md) | any change: the plan is the contract. Its terminology table gives one term for one concept; the task ids are in `plan/06-implementation-phases.md` |
| [ideas/v2-rust-live-sessions/plan/07-open-questions.md](ideas/v2-rust-live-sessions/plan/07-open-questions.md) | a change near a decision: D1 to D35. A sealed decision stays closed until the author reopens it |
| [README.md](README.md) | a question on an endpoint, a variable, a log line, the image or the pipeline. Part 2 has the measured order of the events of the real CLI; part 12 has the module table and the stub CLI |
| [ideas/v2-rust-live-sessions/research/upstream-checks-local-2026-12-17.md](ideas/v2-rust-live-sessions/research/upstream-checks-local-2026-12-17.md) | a change in `cli.rs`, in `session.rs` or in the stub: what the real CLI did in the local checks |
| [ideas/v2-rust-live-sessions/agent-notes.md](ideas/v2-rust-live-sessions/agent-notes.md) | a code comment that names a review date: the build log. It is long. Search it; do not read it |

## The gates

```text
cargo fmt --check
cargo clippy --locked --all-targets --features test-stubs -- -D warnings
cargo test --locked --features test-stubs
cargo test --locked --lib
cargo build --release --locked
```

Run the five gates before you report a change as complete. The pipeline
(`.github/workflows/release.yml`) runs the same five.

- Gate 3 needs the feature `test-stubs`: it builds the stub CLI `stub-claude`, and the tests start it through `CLAUDE_BIN`. No test needs the real `claude` CLI or a credential.
- Gate 4 is the build without the feature: the production configuration, the one the image ships. `PROXY_SESSION_MODE` does not exist there (D34).
- Do not run `cargo test` without the feature and without `--lib`. Without `PROXY_SESSION_MODE`, the tests of the flat path cannot pin the flat mode.
- One integration test: `cargo test --locked --features test-stubs --test <binary> <name>`. The binaries are `endpoints`, `flat_relay`, `live_flow`, `live_sessions`, `relay_binary` and `shim`.
- One unit test: `cargo test --locked --lib <name>`.
- `probes/` has its own suite. No gate and no pipeline job runs it: `python3 -m unittest discover -s probes -p 'test_*.py'`. Run it when you change `probes/`.
- After the suite, no process may stay alive. Sweep for `stub-claude`, `claude-subscription-proxy relay` and `/bin/sh` stand-ins, and for `/tmp/claude-subscription-proxy-*` and `/tmp/session-tests`.
- A local image check: `docker build -t claude-subscription-proxy:local .`, then `docker run -d --name claude-proxy-local -p 127.0.0.1:8080:80 -v claude-proxy-local:/claude-config claude-subscription-proxy:local`. `curl -fsS http://127.0.0.1:8080/health` must show `"mode":"live"`. nginx owns port 80; the proxy listens on the loopback only.

## Rules for each change

1. The author commits and pushes. Do not run a git command that changes the index or the history unless the author asks you to. Never push. When the author asks for a commit: conventional commits, a concise body, no marker of a model or a harness.
2. The plan is the contract. Each change refers to a task id or a plan section. When the plan and the code disagree, report the conflict; do not pick a winner. The author decides. Ask before a change of the scope, a public contract, data, credentials or infrastructure.
3. No credential in a file that Git tracks, in a log, in a document or in your output. The subscription token (`sk-ant-oat…`) rides with each request; the repository and the image hold none. A token for a local check lives outside the repository, with the mode 600. No log line holds a token or a forwarded header.
4. Verify before you assert: a claim needs the command and its result. The handoff of a subagent is a claim. A flake is reported, not retried until green.
5. Comments say why. Each module starts with a `//!` doc comment that names the Rust concepts it uses. Each public function has a `///` doc comment with one line per argument and one for the return value. The author is new to Rust and reads the code to learn it. No `unwrap` on the path of a request. `unsafe` only where `plan/04-07-rust-shape.md` names it, and with a `SAFETY` comment. Names in code and in comments are English.
6. A new dependency needs a line in the table of `plan/04-07-rust-shape.md`. `Cargo.lock` is committed; each build uses `--locked`.
7. The field names and the field order of the log lines are a contract. `probes/acceptance_report.py` reads `turn ok mode= sess= turn= in= out= cache_r= cache_w=` with a regex. A change of a log line needs a change of the probe and of `plan/04-09-observability.md`.
8. The image pins the CLI (`ARG CLAUDE_CODE_VERSION` in `Dockerfile`). A new CLI version needs a new run of the checks against the upstream (README part 8): the events, the permission gate and the timers of the CLI can change.
9. Write each document in ASD-STE100 Simplified Technical English: short sentences, active voice, the imperative for rules, tables for rules, one term for one concept (the terminology table of the plan). A table row is one line. A row over two lines silently ends the table.

## Structure

- One crate. The library `src/lib.rs` holds the complete service. The binary `src/main.rs` is thin: it starts the server, and its `relay` subcommand is the shim that the CLI starts as its only MCP server. The integration tests use the library.
- `src/session.rs` is the session loop (an actor that owns the CLI process), the registry and the admission. It is the largest and the most delicate module. `src/cli.rs` is the CLI engine: the process, the response tracker, the failure classifier.
- `history/` holds the Python proxy and the first Rust draft. Git ignores it, and it exists only on the machine of the author: a clone and a worktree have no `history/`. Nothing in this repository builds it.
- The deployment files are not in this repository. The compose file and `_dokploy.env` are in the `ops` repository, in `piglet/ai/claude-subscription-proxy/`. The gateway configuration is `piglet/ai/litellm/config.yaml` there.
- The pipeline is `.github/workflows/release.yml`. It runs on pull requests to `main` only (D36). An open pull request runs the five gates. A merged pull request makes a new version: `TriPSs/conventional-changelog-action` bumps `version` in `Cargo.toml`, the hook `.github/scripts/sync-cargo-lock.js` copies it into `Cargo.lock`, the job pushes the public image `ghcr.io/neunerlei/claude-subscription-proxy` with the tags `v<version>`, `latest` and `sha-<short sha>`, pushes the release commit and its tag to `main`, and opens the GitHub release. The pipeline deploys nothing and reads no secret.
- A merge makes a release through its commit messages only: `feat` is a minor version, `fix` and `perf` are a patch, `!` or a `BREAKING CHANGE:` footer is a major version (the preset `conventionalcommits`). The default preset `angular` of the action reads no `!`. With a squash merge, the title of the pull request is the commit message.

## Traps

- Never run `TriPSs/conventional-changelog-action` in the repository itself, not even with `git-push: false`. It bumps `Cargo.toml` in its working directory, then runs `git add .`, commits and tags. A local check runs in a clone under `/tmp/opencode/`, with its remote removed.
- `STUB_SCRIPT` is one variable of the process, thus each test that reaches the stub holds one lock (`stub_guard()` in `tests/common/mod.rs`). The integration tests of one binary do not run in parallel. That is the design.
- A test that needs the flat path uses `flat_config`: it pins `PROXY_SESSION_MODE=flat`. With the default `live`, a flat stub reads stdin to the end against the open stdin of a live session. The stub does not answer, and the test wedges.
- A stand-in that reads stdin to the end hangs in a live session. stdin stays open there.
- The stand-ins of the unit tests run on dash (`/bin/sh`). `read -t` is not POSIX: the arm exits at once, and the test passes for the wrong reason. Poll a signal file with `sleep 0.05`.
- A blocking wait in a tokio task (`std::thread::sleep`) stalls a worker thread: its timers and its I/O stop. Use `tokio::time::sleep` in all that a request runs.
- The stub covers the shapes of the CLI that are known. The real CLI is the final judge. When the behavior of the CLI is in question, measure it, and record the result in `ideas/v2-rust-live-sessions/research/`.
- After a move of the crate, the test binaries can be stale: `env!("CARGO_BIN_EXE_…")` bakes an absolute path into them, and a `mv` keeps the modification times. The integration tests then fail with `claude could not start: No such file or directory`. Touch the sources, or run `cargo clean`, before you trust a gate.
