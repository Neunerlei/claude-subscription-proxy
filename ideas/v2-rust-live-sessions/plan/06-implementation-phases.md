# 6. Implementation phases

Each phase is one deliverable boundary. Each task names the Rust concept that
it introduces, when the task introduces one. The checks against the upstream
run after the deploy (decision of the author, 2026-12-16).

## Phase 0 — Work location

> **Goal:** v2 has its final directory, `ideas/` is safe, and no repository
> has a commit until the push. The final location is the code repository
> `Neunerlei/claude-subscription-proxy` (D35).

### Phase 0.1 — The move

Rules of [04-08-container-and-deployment.md](04-08-container-and-deployment.md), part "Work location".

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 0.1.1 | Record `git status --short` and `git rev-parse HEAD` in `agent-notes.md`. | — | The Python proxy is in git at `0588904`. |
| 0.1.2 | Copy `ideas/` to `/tmp/opencode/claude-proxy-ideas-backup/` with `cp -a`. | 0.1.1 | Verify with `diff -r`. The directory is not in git. |
| 0.1.3 | Rename `piglet/ai/claude-subscription-proxy` to `claude-subscription-proxy-python`. | 0.1.2 | Git shows the tracked files as deleted. This is expected. |
| 0.1.4 | Create the directory `piglet/ai/claude-subscription-proxy/`. | 0.1.3 | `mkdir`. |
| 0.1.5 | Move `ideas/` from the moved directory into the new directory. | 0.1.4 | Verify: `ideas/v2-rust-live-sessions/plan/README.md` exists in the new directory. |
| 0.1.6 | Write the rule "no commit, add by path" at the top of `agent-notes.md`. | 0.1.5 | The rule holds until task 4.1.4. |
| 0.1.7 | Second move: everything left `ops` and went into the code repository `Neunerlei/claude-subscription-proxy`. The crate, `probes/`, `ideas/` and the old directories are there; the old directories are in `history/`. `ops` keeps the compose file. | 0.1.6 | Done on 2026-12-18 (D35). |

## Phase 1 — Crate and flat mode

> **Goal:** The new crate serves every request of today in flat mode. The 22
> ported tests and the stub-CLI integration tests pass. The crate builds an
> image.

### Phase 1.1 — Crate skeleton

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 1.1.1 | Create `Cargo.toml`, `rust-toolchain.toml`, `src/lib.rs`, `src/main.rs`, `.gitignore`, `.dockerignore`. | 0.1.5 | Dependencies and features of [04-07-rust-shape.example.md](04-07-rust-shape.example.md). Rust concept: the module tree. |
| 1.1.2 | Implement `config.rs`: one `Config` struct from each `PROXY_*` variable. | 1.1.1 | An invalid value stops the start. One unit test per invalid value. Rust concept: a struct, `Result`, `?`. |
| 1.1.3 | Implement `error.rs`: `ApiError` with the bodies and the status codes of the contract. | 1.1.2 | One unit test per status. Rust concept: a trait (`IntoResponse`). |
| 1.1.4 | Implement the logger: `PROXY_LOG_LEVEL` as the filter, the start line. | 1.1.2 | Level names are case-insensitive. |
| 1.1.5 | Write the first version of the stub CLI `src/bin/stub_claude.rs`. | 1.1.1 | A JSON script names the events, the exit code and a sleep. Scenarios for flat mode: one `assistant` event with a relay call and then a sleep; a final answer; a `rate_limit_event` with exit code 1; limit wording on stdout; exit code 1 without output. |

### Phase 1.2 — Authentication, credentials, quota

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 1.2.1 | Implement `auth.rs`: the Bearer token, `x-api-key` without a Bearer token, the prefix `sk-ant-oat`. | 1.1.3 | Tests: no credential, another prefix, Bearer over `x-api-key`, accepted. |
| 1.2.2 | Implement `credentials.rs`: the credential key and the directories `home/` and `run/`. | 1.2.1 | Tests with a temporary `PROXY_STATE_DIR`. Rust concept: ownership of a value that holds a directory. |
| 1.2.3 | Implement the quota record: the fields, the window, the write with rename, `retry-after`. | 1.2.2 | Tests: load, reset of the window, update from `rate_limit_info`, `retry_after_secs`. |

### Phase 1.3 — Anthropic types and transcript

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 1.3.1 | Implement `anthropic.rs`: the request types, `normalize_system`, the composition with the tool instruction block, `is_empty_reply`, the synthetic SSE. | 1.1.3 | Tests: `IsEmptyReply` (2). Rust concept: serde derive, iterators. |
| 1.3.2 | Implement `transcript.rs`: the rendering of the first user message. | 1.3.1 | Tests: `NativeTranscriptRendering` (2) and the example in [01-01-contracts.example.md](01-01-contracts.example.md). |

### Phase 1.4 — CLI process engine

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 1.4.1 | Implement the argv builder and the system prompt argument. | 1.3.1 | Tests: inline, file, none. |
| 1.4.2 | Implement the environment builder. | 1.4.1 | Test: the four removed variables and the variables that are set. |
| 1.4.3 | Implement `spawn_cli` with the OOM score. | 1.4.2 | Test: the child prints `/proc/self/oom_score_adj` and gives `500`. Rust concept: `pre_exec`, `unsafe`. |
| 1.4.4 | Implement the event reader: `parse_line`, `is_message_stop`, `read_fields`. | 1.4.1 | Tests with the event lines of [04-07-rust-shape.example.md](04-07-rust-shape.example.md). Rust concept: generics. |
| 1.4.5 | Implement the failure classifier: the regex, `rate_limit_rejected`, the stdout tail, the stderr buffer, the detail text. | 1.4.4 | Tests: `RateLimitClassification` (6). Rust concept: `regex`. |
| 1.4.6 | Implement the collect path and the passthrough path of flat mode. | 1.4.3, 1.4.5 | The signals of "End of a model response" in [04-03-live-sessions.md](04-03-live-sessions.md). Rust concept: async streams. |

### Phase 1.5 — Relay in flat mode and the shim

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 1.5.1 | Implement `relay.rs`: the sanitized names, the name map, the translation back, the entries of `tools/list` with `_meta`. | 1.3.1 | Tests: `ToolNameSanitization` (1), `RelayTranslation` (3), `RelayMcpConfig` (2). |
| 1.5.2 | Implement `shim.rs` and the `relay` branch of `main.rs`. | 1.1.1 | Integration test: the pipe in both directions, and each end of the pipe ends the shim. Rust concept: one `poll` loop over two descriptors. |
| 1.5.3 | Implement the socket of a session and the JSON-RPC answers: `initialize`, `ping`, `tools/list`. | 1.5.1, 1.5.2 | Test: the intent of `McpRelayProtocol`. |
| 1.5.4 | Implement the flat relay: collect each block up to the end of the response, stop the CLI, translate. | 1.4.6, 1.5.3 | Integration tests with the stub: `RelayRunnerIntegration` (2) and a response with two calls. |

### Phase 1.6 — Routes and start

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 1.6.1 | Implement `routes.rs`: the order of the checks, the body limit, the five endpoints, the empty-reply retry. | 1.3.1, 1.4.6 | Integration tests: each status of the contract. Rust concept: async handlers, extractors. |
| 1.6.2 | Implement the start: the listener and the shutdown on SIGTERM. | 1.6.1 | Test: SIGTERM ends the process with code 0. |
| 1.6.3 | Port `ExhaustedCliIntegration` (3) with the stub CLI. | 1.6.1, 1.5.4 | The stub runs as `CLAUDE_BIN`. |

### Phase 1.7 — First image

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 1.7.1 | Read the Debian version of the runtime base image. | — | Done by the orchestrator on 2026-12-16: `neunerlei/python-nginx:3.15` is Debian 13 (trixie). Builder tag `rust:1.97-slim-trixie`. The runtime base image changed to `neunerlei/nginx:1.31` on 2026-12-18 (D35), also Debian 13. |
| 1.7.2 | Write the Dockerfile with two stages. | 1.6.2, 1.7.1 | Done. Rules 1 to 12 of [04-08-container-and-deployment.md](04-08-container-and-deployment.md). No startup hook: `USER_OWNED_DIRECTORIES` prepares the volume (D35). The pipeline keeps the Dockerfile current. |
| 1.7.3 | Write the compose file. | 1.7.2 | `docker compose config` is valid. |
| 1.7.4 | Build the image. Start one local container. | 1.7.3 | Done. `curl http://localhost/health` (port 80, through nginx) answers. No credential is necessary. The pipeline now builds the image after each merged pull request (D36; before that date: on each push, D35). |

**Acceptance of phase 1:**

- The five gates pass.
- The 22 ported tests pass. The stub-CLI integration tests of flat mode pass.
- The local container answers `/health`.

## Phase 2 — Live sessions

> **Goal:** A conversation with tools runs in one CLI process. Each fallback reason, each limit and the admission control work with the stub CLI.

### Phase 2.1 — Session loop

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 2.1.1 | Implement the `Session` type, `SessionState`, the registry and the housekeeping task. Also: at start, remove every stale `*.sock` file below `creds/*/run/` and below the short directory of D26, and check the length of the socket path. | 1.6.2 | Rust concept: an actor task that owns the state. Socket rules: `04-03-live-sessions.md`, "Socket and shim". |
| 2.1.2 | Implement the session loop with `tokio::select!` and the three channels. | 2.1.1 | Shape: [04-04-session-lifecycle.example.md](04-04-session-lifecycle.example.md). Rust concept: tasks and channels. |
| 2.1.3 | Implement the stdin protocol: the first user turn, the two continuation kinds, the corrective turn. | 2.1.2 | stdin stays open in live mode. |
| 2.1.4 | Implement the end-of-response signals per response window and the grouping by `message.id`. | 2.1.2 | Debug line `response end`. One stub test per signal. |
| 2.1.5 | Implement the buffers of one request and the usage over distinct message ids. | 2.1.2 | Test: a response with three blocks counts its usage once. |
| 2.1.6 | Implement the `system/init` check. | 2.1.4 | Test: `system/init` without the relay server gives 502. |

### Phase 2.2 — Matching

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 2.2.1 | Implement `matching.rs`: canonical JSON, `content_hash`, the match view with each rule. | 1.3.1 | Tests: key order, string against a block, `cache_control`, `is_error`, reasoning blocks. Rust concept: `BTreeMap`, recursion. |
| 2.2.2 | Implement the candidate selection and the classification of the continuation. | 2.2.1 | Tests: prefix, longest wins, most recently used wins, the four kinds. |
| 2.2.3 | Implement the session header: the accepted names, the smaller candidate set, `hint=` in the log lines. | 2.2.2 | Tests: a foreign session id continues nothing. No log line holds the value. |

### Phase 2.3 — Result buffer and relay logic

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 2.3.1 | Implement the conversion of a `tool_result` to MCP content. | 1.5.3 | One test per row of the table in [04-03-live-sessions.md](04-03-live-sessions.md). |
| 2.3.2 | Implement the size checks: 500,000 characters and 32 images. | 2.3.1 | Tests: at the limit and one above. |
| 2.3.3 | Implement the result buffer and the matching rule for `tools/call`. | 2.1.2, 2.3.2 | Tests: parallel, one at a time, identical calls, a call before its block, a late call. |
| 2.3.4 | Implement the detection of a denied call and of a late block: the reason `unrelayed`. | 2.3.3 | Tests: a `user` event with a tool result; a block after the response. |

### Phase 2.4 — Lifecycle

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 2.4.1 | Implement the flow of a live request in `routes.rs`: candidate, continuation, fresh start, outcome. | 2.1.3, 2.2.2 | Test: scenario 7. |
| 2.4.2 | Implement the limits and the eviction order. | 2.4.1 | Tests with small values: scenario 19. |
| 2.4.3 | Implement the repeated request: the attach to a running turn, the stored response. | 2.4.1 | Tests: scenario 15. |
| 2.4.4 | Implement the attached requests and the grace time of "Caller gone". | 2.4.3 | Tests: scenario 14. Rust concept: `Drop`, `Arc`, atomics, `watch`. |
| 2.4.5 | Implement compaction, the held time, the death of the process and the turn limit. | 2.4.2 | Tests: scenarios 16 and 18, and the rows `dead`, `timeout`, `held_ttl`, `compacted`. |
| 2.4.6 | Implement the empty reply of live mode: the corrective turn, then the flat retry. | 2.4.1 | Tests: scenario 13. |

### Phase 2.5 — Admission control

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 2.5.1 | Implement `memory.rs`: the reader of `memory.max` and `anon`. The root path is a parameter. | 2.1.1 | Tests with a temporary directory. |
| 2.5.2 | Implement the admission rule and the memory log line. | 2.4.2, 2.5.1 | Tests: below the lines, soft line, hard line, `max` without a limit. |
| 2.5.3 | Implement the 503 for a flat run that cannot start its CLI. | 2.5.2 | Test: `CLAUDE_BIN` with a path that does not exist gives 503 with `retry-after`. |

### Phase 2.6 — Integration tests

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 2.6.1 | Extend the stub CLI: parallel and sequential dispatch, compaction, empty reply, big results, a denied call. | 2.4.6 | Scenarios 8 to 18 of [04-07-rust-shape.md](04-07-rust-shape.md). |
| 2.6.2 | Write `tests/live_sessions.rs` with the scenarios 7 to 21. | 2.5.2, 2.6.1 | Each scenario has a name and asserts a log line or a response. |

**Acceptance of phase 2:**

- The five gates pass with the feature `test-stubs`.
- Each scenario of the list in [04-07-rust-shape.md](04-07-rust-shape.md) passes.

## Phase 3 — Container, gateway, documentation, tools

> **Goal:** The image, the gateway configuration, the README and the tools of the checks are complete. Both repositories are ready for the push.

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 3.1.1 | Read the newest stable version of the CLI and pin it in the Dockerfile. | 1.7.2 | Done on 2026-12-17: `2.1.345-1`. |
| 3.1.2 | Finalize the Dockerfile and the compose file. | 3.1.1 | Done on 2026-12-18. The Dockerfile rules are the list in [04-08-container-and-deployment.md](04-08-container-and-deployment.md). The Dockerfile is in the code repository; the compose file is in `ops` (D35). |
| 3.1.3 | Verify the memory limit. | 3.1.2 | `docker compose config` locally. The `docker inspect` check stays a check on the deployed container: it gives `4294967296`. |
| 3.2.1 | Add `model_group_settings` and the two `api_base: http://claude-subscription-proxy:80` lines to `piglet/ai/litellm/config.yaml`. | — | The YAML parses. The `api_base` change is D35. |
| 3.2.2 | Verify the gateway configuration with a throwaway gateway on the dev machine. | 3.2.1 | Optional: `docker run --rm` of the gateway image with a small configuration. |
| 3.3.1 | Write the README of v2. | 2.6.2, 3.1.2 | The README of the code repository. The twelve parts of [04-10-documentation.md](04-10-documentation.md). |
| 3.3.2 | Add one sentence about the forwarding to `piglet/ai/litellm/README.md`. | 3.2.1 | |
| 3.4.1 | Write `probes/acceptance_report.py`. | — | Tests: a synthetic log that passes and one that fails. |
| 3.4.2 | Write `probes/upstream_checks.py`. | — | The commands of [04-11-probes.md](04-11-probes.md). |
| 3.4.3 | Run the five gates. Update `agent-notes.md`. | 3.1.3, 3.2.1, 3.3.1, 3.3.2, 3.4.1, 3.4.2 | The gates run in the pipeline job `test` too (D35). |

## Phase 4 — Rollout

> **Goal:** The author pushes two repositories: the code repository, then
> `ops` (D35). The first merged pull request makes the first image (D36).
> The push of `ops` deploys the proxy and the gateway.

The author does the tasks of this phase. The agent prepares the state.

| # | Task | Dependencies | Notes |
|---|---|---|---|
| 4.0.1 | Run the control run of the acceptance test: the task against the Python proxy in production, with a new run id. Export the log. | 3.4.3 | The behavior of today (D34). The same day as the live run; a new run id. |
| 4.1.1 | Work through the pre-push checklist, including the Dokploy environment values. | 3.4.3 | [04-08-container-and-deployment.md](04-08-container-and-deployment.md). |
| 4.1.2 | Check the Watch Paths pattern in the Dokploy UI. | 4.1.1 | Observation O4. |
| 4.1.3 | Confirm that the old directories are in `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published). | 4.1.1 | Done differently than planned (D35): the move of 2026-12-18 put `claude-subscription-proxy-python/` and `claude-subscription-proxy-rust/` there. No deletion. |
| 4.1.4 | Commit by path and push. First the code repository: the commit, the push. The push creates `main`; the pipeline runs on pull requests only. Then one pull request with a `feat` or a `fix` commit; its merge makes the first release and the image (D36). Then `ops`: the compose file, `_dokploy.env`, the two `api_base` lines of the gateway, the commit, the push. | 4.1.2, 4.1.3 | Conventional commit messages, without markers of a model. Optional before the merge: the tag `v2.0.0` on the first commit of `main`, pushed by hand. Without it, the first changelog starts at the root commit, and `feat: initial commit` counts. The image with the tag `latest` must exist before the push of `ops` deploys the compose file that pulls it. |
| 4.1.5 | Confirm the deploy. | 4.1.4 | `/health` through port 80 shows `"mode":"live"`. |

## Phase 5 — Checks against the upstream

> **Goal:** The deployed service passes the acceptance test. The open facts have a measured value.

The probes and the record live in the code repository (D35): `probes/` for
the tools, `research/` for the record.

| # | Task | Who | Dependencies | Notes |
|---|---|---|---|---|
| 5.1.1 | Run one conversation with two user turns and a tool call through OpenCode. Export the log. | Author | 4.1.5 | P1, P3, O1, O2, O3. |
| 5.1.2 | Read the log: the session lines, the `response end` lines, the `mcp_servers` field. | Agent | 5.1.1 | The record of [04-11-probes.md](04-11-probes.md). |
| 5.1.3 | When P3 fails: add `--allowedTools mcp__relay__*` to the argv. Rebuild. Push. | Agent, author | 5.1.2 | Done before the push on 2026-12-17: the local check P3 failed with CLI 2.1.345; the flag is in the argv. P3 runs again on piglet through the gateway (5.1.1). |
| 5.2.1 | Create the ten files with a new run id. Start the OpenCode session of the task. Export the log. | Author | 5.1.2 | The task of [01-goal.md](01-goal.md). |
| 5.2.2 | Run `probes/acceptance_report.py --log <live log>`. | Agent | 5.2.1 | The live run. P2. |
| 5.3.1 | Run the report with `--control <python log>`. | Agent | 5.2.2, 4.0.1 | Criterion 2. The report reads the turn lines of the Python proxy (D34). |
| 5.4.1 | Run P7 and P8 with `probes/upstream_checks.py`. Export the log. | Author or agent with a key | 5.2.2 | 60,000 characters; 600,000 characters; 40,000 characters; two calls. |
| 5.5.1 | Measure P5 with `docker exec <container> ps -eo pid,rss,comm`. | Author | 5.2.2 | At idle and during a turn. |
| 5.6.1 | Write `research/upstream-checks-<date>.md`. | Agent | 5.2.2, 5.3.1, 5.4.1, 5.5.1 | One row per check and per observation. |
| 5.6.2 | Set the values: the tolerance of criterion 1, `PROXY_SESSION_MEMORY_RESERVE_MIB`. Redeploy. | Author | 5.6.1 | Update [07-open-questions.md](07-open-questions.md) and the README. |
| 5.7.1 | Optional: run P6 in the container. | Author | 5.1.1 | The result goes in the record. |

**Done when:** the acceptance test passes on piglet after the push, and the record names the values.

## Appendix: open questions and the tasks that they block

| # | Question | Blocks |
|---|---|---|
| Q1 | The tolerance of criterion 1 | The pass rule of the report (5.2.2). Not the build. |
| Q2 | The value of the memory reserve | Nothing in the build. Task 5.6.2 sets it. |
| Q3 | The status names in `mcp_servers` | Nothing. Observation O1 corrects the check of 2.1.6 when necessary. |
| Q5 | The watch path pattern in Dokploy | 4.1.4. |
| Q6 | The history of the client matches the transcript | Nothing in the build. Observation O6. |
| Q7 | The scope of the response cache of the gateway | Nothing. Observation O5. |
