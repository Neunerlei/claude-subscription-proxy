# Agent notes — claude-subscription-proxy v2

> **RULE DURING THE BUILD (until the push of the author): no commit of this
> directory. Other work is added by path only, never with `git add -A`.**
> Phase 0 moved the directory on 2026-12-16: the Python service is now
> `claude-subscription-proxy-python/` (deleted at the end), and v2 is built
> in `claude-subscription-proxy/`. A backup of `ideas/` is below
> `/tmp/opencode/claude-proxy-ideas-backup/`.

Process state, not content. Every decision lives in `IDEA.md`.

## Status (2026-12-16)

- Phase: the PLAN EXISTS and is REVIEWED. `create-plan-from-idea` wrote
  `plan/README.md` and 18 more files on 2026-12-16. The idea is Decided
  (the author promoted `IDEA.md` on 2026-12-16, choice "a" of the
  finalization question: all agent proposals stand).
- Status of the plan: Decided / Ready for implementation. The external
  review of the plan and the self-check of the skill ended on 2026-12-16.
  See "External review of the plan" below.
- Location, set by the author: everything lives inside
  `piglet/ai/claude-subscription-proxy/`.
- Memory: initiative page `kp-0e8fe19be73a41f78b597103afcb3a9e`.
- Self-check of the skill `create-idea` run on 2026-12-16 after the last
  edit: all items pass. Section prose trimmed to four or five sentences in
  Parts 1, 3, 4, 5, 6 and 7.

## Plan session (2026-12-16)

Decisions of the author in the question round of the plan:

1. Outline: approved as listed (19 files; section numbers mirror the parts
   of `IDEA.md`).
2. Probes: the author's own answer. "After the thing is built, I deploy it
   and we test against the upstream." No probe runs before the build. The
   plan builds live sessions with rules that work for every probe outcome.
   The checks run after the deploy (`plan/04-11-probes.md`).
3. Caller gone: grace period. The proxy waits `PROXY_SESSION_ABORT_GRACE`
   (30 s) before SIGINT and close.

The plan made its own implementation decisions, D1 to D20 in
`plan/07-open-questions.md`. The author can veto each one. The largest:

- D1: a request that cannot continue its session is a fresh start (a new
  live session), not a flat run. The idea said "the request runs in flat
  mode" for `shape`, `dead`, `timeout` and `oversize`.
- Deferred at the request of the author (2026-12-16): the path to more than
  one replica. It is the session affinity of the gateway, not a shared
  volume. The client must send a session header then. See "Deferred: more
  than one replica" in `plan/07-open-questions.md`.

Facts verified during the plan session (doc-lib, Claude Code docs):

- The `assistant` events of one model response share `message.id` and the
  usage. A usage sum must count each id once (`agent-sdk/cost-tracking`).
- In streaming input mode `total_cost_usd` of a `result` event is a running
  total. The cost of a CLI turn is a difference.
- MCP servers of `--mcp-config` connect under `--bare`. Bare mode never reads
  a stored OAuth credential (P6 stays open).
- The docs say that `-p` runs deny a call that needs approval since v2.1.302.
  Production shows relayed calls reaching the shim. P3 stays a check.
- `model_group_settings.forward_client_headers_to_llm_api` exists in LiteLLM
  v1.111.1 (source at the tag).
- The selection function of that setting has no exclusion for
  `x-litellm-api-key` at v1.111.1. Another function in the same file removes
  the header. Which one runs first on the route to the proxy is not verified.
  The idea says that the header is never forwarded.
- The Rust snippets of the example files compile; four were run in a scratch
  build below `/tmp/opencode/`.

## External review of the plan (2026-12-16)

The designated reviewer, the `claude-review` agent, could not run. Its request
came back from production as 429: the subscription window was exhausted, and
the OpenRouter fallback refused with 402 (the key affords 99,071 tokens; the
model group asks for up to 128,000). A general agent without conversation
context ran the review with the rules of the `claude-review` agent.

Verdict: "needs changes". Fourteen findings: one major, thirteen minor. The
reviewer verified the parity claims against `proxy.py`, the count of 22 tests,
the documentation claims, the LiteLLM source at the tag, the numbers, the
task tables, and the Rust snippets.

All fourteen findings were verified and applied:

- Major: the fallback signal for the end of a model response was defined per
  process. It is now defined per response window (D20). A process can have
  responses with `stream_event` lines and responses without them. A rule per
  process can hang a turn.
- `x-litellm-api-key`: the plan said "never forwarded". The claim is now
  "not verified" with the source lines.
- `PROXY_HOST=0.0.0.0` comes from the image, not from the compose file.
- The watch path pattern: the plan no longer says that the recipe uses `**`.
- State of a credential: today the proxy creates it after the authentication.
  v2 keeps this order. A table "Deliberate differences from today" lists the
  other differences.
- Logging rule: `session fall back` belongs to a request; `session lost`
  belongs to a session that ends without a request.
- The session loop classifies the tail against its state (D19).
- The memory line at the hard line: the action is `reject`, also after
  evictions.
- The translation of relay names lives in `relay.rs`.
- Shutdown: a live request in progress receives 503 with `retry-after: 5`.
- Socket path: at most 107 bytes; the buffer of 108 bytes includes the NUL.
- The first stdin line is the line of today, without `parent_tool_use_id`.
- `system/init` is checked with tools only.

The plan has 20 own decisions after the review, D1 to D20.

Self-check of the skill after the last edit: all items pass. A script found
no broken link, no unbalanced code fence, no TODO marker, no modal verb, no
sentence over 25 words in prose, no duplicate task id, and no dependency on
an unknown task id.

## Question queue

| # | Question | Status |
|---|---|---|
| 1 | Primary problem | DECIDED 2026-12-16: token waste; the rewrite is the means. Learning Rust is the secondary requirement |
| 2 | Artifacts not yet seen | DECIDED 2026-12-16: nothing else in writing |
| 3 | Cutover point | DECIDED 2026-12-16 (author's own answer): one push, no ceremony. 3b: one user today. 3c: new product, greenfield |
| 4 | Audience and maintainers | DECIDED 2026-12-16: author + agent ("a") |
| 5 | Participation | DECIDED 2026-12-16 by reading, not vetoed: agent writes, author reviews and pushes |
| 6 | Multi-user scope | DECIDED 2026-12-16 by reading, not vetoed: blast-radius fact, not a scope cut |
| 7 | Tag protocol | DECIDED 2026-12-16: dropped |
| 8 | API key credential `sk-ant-api*` | DECIDED 2026-12-16: subscription tokens only |
| 9 | Confabulation guard | DECIDED 2026-12-16: dropped; 22 of 38 tests remain in the spec |
| 10 | Memory limit of the container | DECIDED 2026-12-16: 4 GiB; piglet has 32 GB |
| 11 | Conversation id plumbing scope | DECIDED 2026-12-16 ("a"): client-agnostic; OpenCode plugin only as a README example |
| 12 | Work location and fate of `-rust` | DECIDED 2026-12-16 (author's own option): move the service directory away, build in a new directory with the same name, delete both old directories when done, NO COMMITS during the build |

## External review (2026-12-16)

The `claude-review` agent reviewed the full draft: verdict "needs changes",
thirteen findings. Each finding that rests on documentation was verified in
the doc-lib sources before it entered the idea. Evidence:
`research/cli-live-session-notes.md`, section 10.

Applied without change:

- Finding 1: MCP output limits. Large tool results become a file path that
  the model cannot open. The relay declares
  `anthropic/maxResultSizeChars`; oversize results run flat; probe P7.
- Finding 2: the order in which the CLI dispatches tool calls is not known.
  Result buffer by tool_use id; probe P8.
- Finding 3: the CLI idle timer gives no clean failure. Idle timer off; the
  proxy owns expiry (PROXY_SESSION_HELD_TTL).
- Finding 4: the CLI compacts its history without a content mismatch.
  Watch `system/compact_boundary`; end the session after the turn.
- Finding 5: usage per request comes from the assistant events; the
  acceptance criterion changed from a share per step to "the previous prefix
  is read".
- Finding 6: one socket per session, not per credential.
- Finding 7: SIGINT and close when the caller goes away; stored last
  response for a repeated continuation.
- Finding 9: read the anonymous memory, not `memory.current`; OOM score 500
  for each CLI.
- Finding 10: stderr and stdout tails cut per turn; `session_turns` counts
  requests.
- Finding 11: Bearer token wins over `x-api-key`; no forwarded header in a
  log; Codex step added to the session order.
- Finding 12: 13 test classes; the two "capture and stop" tests carry over
  as intent; decision references cite question numbers (3a, 3b, 3c);
  rollback is a revert commit and a push.
- Finding 13: new rows in the risk table, among them the gateway response
  cache.

Adjusted:

- Finding 1, error results: the reviewer proposed flat mode for error
  results above 11,000 characters. The idea proposes to deliver an error as
  marked text in a successful result, because the size annotation covers
  successful text up to 500,000 characters. Flat mode stays as the
  alternative.
- Finding 4: `DISABLE_AUTO_COMPACT=1` was not adopted as the primary path.
  With compaction off, a long conversation fails with "prompt is too long"
  instead of continuing. v2 lets the CLI compact, returns the turn, and
  ends the session after it. The idle compaction note is dropped: idle
  compaction does not apply to `-p` runs (verified).
- Finding 8: "requests without tools run flat" is in the table of agent
  proposals, not in the decisions. The author can veto it.
- Finding 10, empty reply: one corrective turn in the session first, then
  one retry in flat mode. The reviewer proposed the flat retry at once.

Not adopted: none.

Side finding for the author (not verified): today's Python proxy stops the
CLI at the first assistant event with a relay call (`proxy.py` L1123-1137).
If the CLI emits one event per content block, a second tool call of the same
response does not reach the caller. Probe P8 checks this on the flat path.

## Open points that are not decisions

- Probes P1 to P8 need a run against the real CLI. The plan schedules them
  first.
- Not verified: the Dokploy watch path pattern; how to set `memory.high`;
  the Debian version of the base image tag; the permission gate for relayed
  calls in a `-p` run (P3); the scope of the gateway response cache.

## Open heads-up for the author

- The `ideas/` directory sits inside the Dokploy watch path of the
  production service. A push of these documents redeploys the proxy.
- Nothing is committed during the build (question 12). From the move until
  the push, a commit of other work must leave the service path out.
- The table "Agent proposals" in `IDEA.md` lists every proposal of the agent
  (18 rows). The author let all of them stand on 2026-12-16.

## Facts seen this session (2026-12-16)

- Rust PoC: 12 files in `src/` (3,391 lines) + `tests/relay_protocol.rs`
  (132) = 3,523 lines. 36 tests pass with `cargo test --locked` (34 unit,
  2 integration). Directory is untracked in git.
- Python proxy: committed at `0588904`. `proxy.py` 1,599 lines,
  `mcp_relay.py` 133, `test_proxy.py` 556 lines with 38 tests in 13 classes.
- Parity gaps in the PoC (written 2026-12-11): the event-based 429 classifier
  and per-request usage logging are not in it. Under greenfield this only
  matters for the behavior spec.
- No `ideas/` directory existed in the ops repository before this one.

## Next step

- The author reads `plan/07-open-questions.md`, section "Decisions made in
  this plan", and vetoes what must change.
- Then the build starts with phase 0 of `plan/06-implementation-phases.md`.
  The build needs no run against the upstream (decision of the author).
- Before any move of directories (question 12): follow phase 0 of the plan.
  Move `ideas/` into the new directory first. Check the Dokploy watch path
  pattern in the UI before the first push.
- If a later session changes the direction of this Decided idea in a
  fundamental way: ask the author about an `IDEA-v2.md` first. Never create
  one unasked.
- If a check against the upstream moves a decision of the plan aside, record
  that on the initiative page in Hindsight and in `plan/07-open-questions.md`.

## Thoughts not ready for the document

- The assistant events of the raw CLI stream may arrive one per content
  block (the SDK docs describe it that way). This affects the flat path of
  today and the "expected calls" rule of v2. P8 settles it.
- The gateway response cache can answer a repeated request without the
  proxy. The session logic is safe by design (next request runs flat); the
  cost is one cache rebuild. Worth a look at the cache TTL in the gateway
  config when the plan touches that file.

## Build log

### Phase 0 (2026-12-16)

- 0.1.1 State before the move: HEAD `0588904157d935f89c3e20a6c27d60dbdd48cd60`.
  `git status --short`:

  ```text
  AD piglet/ai/ai/_tmp/.gitignore
  ?? piglet/ai/claude-subscription-proxy-rust/
  ?? piglet/ai/claude-subscription-proxy/ideas/
  ```
- 0.1.2 Backup of `ideas/` below `/tmp/opencode/claude-proxy-ideas-backup/`.
  `diff -r` shows no difference (22 files).
- 0.1.3 Renamed to `claude-subscription-proxy-python`.
- 0.1.4 Created `piglet/ai/claude-subscription-proxy/`.
- 0.1.5 Moved `ideas/` into the new directory. Verified: `plan/README.md`
  exists there; `diff -r` against the backup shows no difference.
- 0.1.6 The rule is at the top of this file.
- Git shows the tracked Python files as deleted (unstaged). This is expected
  until the final commit of the author.

### Phase 1 (2026-12-16)

- 1.7.1 Done by the orchestrator: the base image is Debian 13 (trixie) with
  `curl`, `gosu` and `supervisorctl`. The tag `rust:1.97-slim-trixie` exists.
  crates.io is reachable from the dev machine.
- Batch 1 (tasks 1.1.1 to 1.3.2) started with a general agent.
- Instruction of the author (2026-12-16): the claude reviewer is out of
  tokens. Every review during the build runs with `litellm/glm-5.4` as the
  model override of the reviewer agent.
- 2026-12-17: batch 1 (1.1.1 to 1.3.2) is complete. The run stopped once on
  a connectivity drop (provider 404) and resumed in the same session. Gates,
  confirmed by the orchestrator: fmt clean, clippy clean, 45 tests, release
  build. Review: implementer-review with the model override
  `litellm/glm-5.4`.
- 2026-12-17: review of batch 1 (implementer-review, `litellm/glm-5.4`):
  "approved with findings". Two major: a reachable panic in the Bearer
  prefix check (a byte slice at a character boundary), and two shapes of a
  message (the request type against the transcript function). Minor: the
  load of `quota.json` erased the record on one odd field; ANSI codes in the
  log line; `compose_system` did not strip; three weak tests; the 503 had no
  cause. All verified against the code. The fix list went back to the same
  agent session.
- Decisions of the build, added to `plan/07-open-questions.md`: D21 (the log
  level names of the Python proxy are aliases), D22 (the JSON formatter with
  the separators of Python stays; limits in the doc), D23 (the 503 message
  carries the cause), D24 (the quota record loads field by field), D25 (no
  `rust-toolchain.toml` in the image). New open questions: Q11 (the values
  in the Dokploy Environment tab), Q12 (the types in a production
  `quota.json`).
- Batch 2b (tasks 1.5.1 to 1.5.3: relay names, shim, socket) started in
  parallel on disjoint files: `src/relay.rs`, `src/shim.rs`, `tests/shim.rs`.
- Leftover of the review: `claude-subscription-proxy-python/__pycache__/`
  holds a `.pyc` that a Python comparison created. `rm` is denied for the
  orchestrator in the repository. The directory is deleted in task 4.1.3.
- 2026-12-17: batch 2b (1.5.1 to 1.5.3) is complete. Verified orchestrator-direct:
  the code was read against the plan (tools/list entry with `_meta`, the
  `--mcp-config` JSON, the handshake answers, the shim pipe as in the
  example); relay 10, shim 11 and integration 1 tests pass. Still open from
  row 1.5.2: the `relay` branch of `main.rs` and a test through the real
  binary (batch 3). Small follow-up for the next batch that touches
  `relay.rs`: explain the let-chain in `translate_relay_message`.
- 2026-12-17: fix round of batch 1 complete (13 findings). Gates confirmed by
  the orchestrator: fmt clean, clippy clean, 76 lib tests + 1 integration
  test, release build. The Bearer check compares bytes now; `Message` is the
  one shape of a message (`first_user_line(&[Message], bool)`); the quota
  record loads field by field.
- Batch 2a (tasks 1.4.1 to 1.4.6: the CLI process engine, `src/cli.rs`)
  started. In parallel: the re-review of the fix round by the same reviewer
  session (read-only).
- 2026-12-17: re-review of the fix round (same reviewer): "approved with
  findings". The Bearer check equals Python on 30,238 fuzzed inputs; the
  transcript rendering equals Python on 3000 random conversations except the
  known U+001C-U+001F case; the quota load equals Python on files that the
  Python tracker writes. Remaining: a strict check for the current message,
  the unused `Deserialize` of `QuotaState`, a saturating cast, three
  comments, one test, two parity points. Sent back to the batch-1 session.
- Batch 3b (Dockerfile, compose, pinned CLI version: tasks 1.7.2, 1.7.3,
  3.1.1, 3.1.2) started in parallel; its files are `Dockerfile` and
  `docker-compose.yml` only.
- 2026-12-17: batch 3b is complete, verified orchestrator-direct (both files
  read against the rules of `plan/04-08`; `docker compose config` shows the
  memory limit 4294967296). The image builds on the first attempt. The CLI
  is pinned to `2.1.345-1` (apt name); `claude --version` gives
  `2.1.345 (Claude Code)`. The smoke test `relay` passes today without the
  `relay` branch of `main.rs`; it asserts exit code 2 when batch 3a adds the
  branch. Still open in phase 1: 1.5.4, 1.6.1 to 1.6.3, the container check
  1.7.4, and the memory limit on a running container 3.1.3.
- 2026-12-17: batch 1 (tasks 1.1.1 to 1.3.2) is CLOSED. The second fix list
  is applied; the reviewer approved the fix round; 61 tests of the
  foundation files pass (confirmed by the orchestrator). The stale
  `__pycache__` in the Python directory is gone.
- 2026-12-17: batch 2a (tasks 1.4.1 to 1.4.6, `src/cli.rs`) is complete.
  Gates confirmed by the orchestrator: fmt clean, clippy clean, 117 lib tests
  + 1 integration test, release build. Review: implementer-review on
  `litellm/glm-5.4`, on a frozen copy of the sources
  (`/tmp/opencode/review-b2a-1/`), because batch 3a edits the crate at the
  same time.
- The engine's gate test caught an error in the plan example: `libc::open`
  needs a C string. The example in `plan/04-07-rust-shape.example.md` now
  uses `c"/proc/self/oom_score_adj"`; the corrected example compiles and
  the OOM score lands in the child (verified in a scratch crate).
- Two additions that batch 2a left for batch 3a (stated deviations): the
  timeout of a flat run (`timeout_secs` in `CliSpawnConfig`) and the
  channel from the relay socket to the runner for the fallback signal
  `tools/call`.
- Batch 3a started (tasks 1.5.2 rest, 1.5.4, 1.6.1 to 1.6.3, 1.7.4, 3.1.3):
  routes, server start, the `relay` branch, the flat relay socket, the
  integration tests with the stub, the first container check.
- 2026-12-17: batch 3a is complete, with the five runner fixes of the engine
  review. Gates confirmed by the orchestrator: fmt clean, clippy clean,
  126 lib tests and 27 integration tests (endpoints 12, flat relay 11,
  relay binary 3, shim 1), release build. The image builds; a local
  container answers `/health` with `"mode":"live"`; a container with
  `--memory 4g` shows the limit 4294967296 in `docker inspect` and in
  `/sys/fs/cgroup/memory.max`; `relay` without a path exits with code 2 in
  the image. All 22 ported tests of `test_proxy.py` exist.
- Open in phase 1 (engine session running): the tracker without a dependence
  on the order of the events; the denied call in the documented order;
  `CliProcess::begin_turn()`; SIGINT then SIGKILL; the environment from
  `vars_os()`; three doc details; the smoke test of the Dockerfile checks
  the usage line.
- Seen on the dev machine, not part of the build: a container of the Rust
  PoC (`claude-subscription-proxy-rust-claude-subscription-proxy-rust-1`)
  runs locally. It is not touched.
- 2026-12-17: review of batch 2a (implementer-review, `litellm/glm-5.4`):
  "approved with findings". Major: the collect runner returned at the
  `result` event without reading the exit code, so a failed run was answered
  as a success (Python waits for the exit: 502 or 429). Verified against the
  plan's failure mapping and the Python reference. The runner fixes went to
  batch 3a, the only agent that edits `src/cli.rs` at the moment (the exit
  code, the `rate_limit_event` after the first stream event, lossy decoding
  of a line, a bounded join of the stderr task, the turn line of a
  passthrough request).
- Still open after batch 3a, for the engine session: the tracker must not
  depend on the order of the events (a `message_stop` that arrives with an
  empty window; the fallback signal after stream events); the denied call
  after the completed response; `CliProcess::begin_turn()` for the two
  buffers; SIGINT then SIGKILL in `stop()`; the environment of the route
  from `vars_os()` (a variable that is not UTF-8 must not panic); three doc
  details.
- 2026-12-17: the last engine items are applied (tracker without a dependence
  on the order of the events: a pending `message_stop`; the denied call in
  the documented order; `CliProcess::begin_turn()`; `interrupt_and_stop`
  with SIGINT then SIGKILL; the environment from `vars_os()`; the Dockerfile
  smoke test checks the usage line). Gates confirmed by the orchestrator:
  fmt clean, clippy clean, 159 tests (132 lib + 27 integration), release
  build; the image builds with the stricter smoke test.
- Plan updates from the build: the pending-stop rule and the denied-call
  rule in `plan/04-03-live-sessions.md`; `unsafe` in the signals in the
  conventions of `plan/04-07-rust-shape.md`; `vars_os` and the 502 for a
  failed credential state in `plan/04-02-behavior-parity.md`; the smoke test
  in `plan/04-08-container-and-deployment.md`.
- Phase review of phase 1 running: the full reviewer role (claude-review)
  with the model override `litellm/glm-5.4`, on a frozen copy
  (`/tmp/opencode/review-phase1-1/`). Phase 2 starts when it closes.
- 2026-12-17: PHASE REVIEW of phase 1 (claude-review role, model override
  `litellm/glm-5.4`): "not closed". The three acceptance lines hold (gates,
  159 tests, the container answers `/health`), but the reviewer found a
  blocker that the suite could not see: the shim (from the plan example) kept
  a second handle of the socket, so it never ended at the end of stdin. With
  a CLI that starts the shim, each request with tools leaked a shim process
  and took 5 seconds (the stderr reader waited for the shim). The stub CLI
  had no MCP part, so no test saw it. Also found: a cancelled request leaked
  the accept task, the listener and the socket file; an `assistant` event
  with a null content was dropped instead of treated as an empty reply; the
  watchdog exit left CLIs alive on the host; the pending-stop rule cut a
  response to its first block when the CLI writes one event per block; the
  socket path was not checked (finding 11).
- Plan changes from the review: the shim ends at the first of its two ends
  (one `poll` loop, no thread); each CLI runs in its own process group
  (D27); the completion after a pending stop at the earliest of five events
  (D28); the flat run after a second empty reply has no own retry (D29); a
  remembered `tools/call` before the blocks (D30); a too-long socket path
  moves the sockets to a short directory (D26, amends D11); a drop guard for
  the socket of a run; the stale-socket cleanup and the path check belong to
  task 2.1.1.
- Fix round running in two parallel sessions on disjoint files: the engine
  session (`cli.rs`, `main.rs`, `error.rs`) and the routes session (`shim.rs`,
  `relay.rs`, `routes.rs`, the stub, the integration tests, `Dockerfile`).
  Then the reviewer re-checks; phase 2 starts on the fixed shim.
- Phase-2 readiness notes of the reviewer are kept for the phase-2
  briefings: the socket task needs `RelayCall` and a reply channel per
  connection; the route needs `prepare_request` and `serve_flat`; `AppState`
  needs the registry, the effective mode and the shutdown signal;
  `TurnOutcome::Failed` carries `ApiError`; the quota side effects in one
  function; the session loop needs a late-block signal from the tracker.
- 2026-12-17: the fix round of phase 1 is complete. Gates confirmed by the
  orchestrator: fmt clean, clippy clean, 183 tests (148 lib + 35
  integration), release build. The orchestrator ran the stand-in check of
  the review by hand: the release server with the stub that starts the real
  shim; five requests with tools in about 10 ms each; no shim process and no
  socket file left; exit code 0 on SIGTERM. The shim is one `poll` loop
  that ends at the first of its two ends; each CLI leads its own process
  group; the route is `prepare_request` + `serve_flat`; the socket has a
  drop guard; a too-long socket path moves the sockets to a short directory.
- Re-check of phase 1 running (the full reviewer role, frozen copy
  `/tmp/opencode/review-phase1-2/`). The briefings of the first two batches
  of phase 2 (session core; content match) are ready below
  `/tmp/opencode/briefs/`.
- 2026-12-17: RE-CHECK of phase 1: "not closed". The blocker, the major and
  most minor findings of the first review are verified as fixed (the shim
  ends at the first of its two ends; the guard; the process group; the
  watchdog ends the CLI groups; D26; the null content; the stub starts the
  shim). But D28, the completion rule written after the first review,
  introduced a race on the main path: a window was completed at the moment a
  `tools/call` was processed, and the call arrives on a second channel, so
  its position between the stdout lines is random. The reviewer's stand-in:
  33 wrong of 300 requests in one event order, 17 of 200 in the other. D28
  also counted `assistant` events, not blocks.
- Plan corrected: D28 (count blocks; `message_stop` ends a streamed window
  only when the count is met; a `tools/call` never ends a streamed window; a
  pending stop also ends the window at `result`, `user`, next
  `message_start`), D30 with its limit, D32 (last resort: 100 ms of quiet on
  stdout end the window with the blocks it holds; the reviewer's
  recommendation; the author can veto it). Also: the short directory of D26
  gets mode 0700 and an owner check; the stale-socket cleanup covers the
  short directory; the start line for a moved socket is a warning; the shim
  row of `04-07` and task 1.5.2 say `poll` loop.
- Fix round running in two sessions (engine: the tracker and the quiet
  period in the flat runner; routes: the stub dispatches a `tools/call` at
  a controlled position, the race test with 60 requests per order in the
  suite, D26 mode and owner, 413 only for the limit, `dur=` over the whole
  request, shim details). Then the reviewer re-checks again.
- Started in parallel, on its own file and without a dependence on the
  tracker: batch 2.2 (the content match, `src/matching.rs`, tasks 2.2.1 to
  2.2.3). A deliberate overlap with the end of phase 1: the module is pure
  and new. The session core (2.1) waits for the closed phase 1, because its
  loop builds on the fixed tracker.
- 2026-12-17: batch 2.2 (tasks 2.2.1 to 2.2.3, `src/matching.rs`) is
  complete and closed orchestrator-direct: the API is the one of the
  briefing, 30 tests pass (confirmed by the orchestrator), the rules of the
  match view, the pins, the candidate selection, the tail shape and the
  session header follow `plan/04-04-session-lifecycle.md` and
  `plan/04-06-conversation-id.md`.
- 2026-12-17: the fix round for the race is complete. Gates confirmed by
  the orchestrator: fmt clean, clippy clean, 230 tests, release build. The
  race test with `CSP_RACE_REQUESTS=300`: 1,200 requests, 0 wrong. The
  stand-in check by hand: five requests with tools in about 10 ms, nothing
  left behind. The tracker counts blocks; a `tools/call` never ends a
  streamed window; the quiet period (D32) is in the flat runner; a stale
  stop and an empty pending stop are discarded.
- Third check of phase 1 running on a frozen copy
  (`/tmp/opencode/review-phase1-3/`). The session core (2.1) waits for the
  verdict: it builds on the tracker.
- 2026-12-17: THIRD CHECK of phase 1: "not closed". The race blocker is
  fixed and holds at volume (1,530 stand-in requests of the reviewer, 0
  wrong; the race test with 1,200 requests passes). New major: the quiet
  period D32 armed the timer on a pending `message_stop` alone (a clause
  that the orchestrator had added to the reviewer's recommendation). A
  healthy answer that pauses 100 ms or more after its `message_stop` line
  was cut: 50 of 50 stand-in requests empty or without the tool calls.
  Plan corrected: the timer only when a `tools/call` was seen and the window
  holds a block; the stdout arm first (`biased;`). Fix round running in the
  two sessions (engine: `cli.rs`; routes: `relay.rs`, `shim.rs`). Then the
  fourth check. The briefing of the session core carries the corrected
  timer rule.
- 2026-12-17: the closing commit of the third check is applied (the quiet
  period only after a call and with a block; the stdout arm first; the
  pause tests; the mode 0700 on an existing directory; the ERROR lines for
  the refusal and the failed bind; the texts). Gates confirmed by the
  orchestrator: fmt clean, clippy clean, 237 tests, release build; the race
  test at 300 per order passes again (1,200 requests). Fourth check of
  phase 1 running on `/tmp/opencode/review-phase1-4/`.

### Phase 1 (2026-12-17): CLOSED

- Fourth check of phase 1: "closed with findings". The major of the third
  check is fixed and verified: 160 stand-in requests with a pause of 150 ms
  and of 300 ms after `message_stop` came back whole; D32 fires where it
  should (30 of 30 after about 120 ms); the race at 1,590 stand-in requests
  and 1,200 suite requests: 0 wrong; a cold image build passes. The four
  remaining items need no review round; they ride with the batches that own
  the files.
- State at the close: about 15,000 lines (with `src/matching.rs`);
  237 tests; gates clean. The CLI is pinned to 2.1.345-1.
- Ride-along items, running: the descriptor assertion of a cancelled-request
  test under CPU load; the shim's own stderr line for a `poll` error; the
  mode 0700 on the parent of the short directory; the control test without
  stop and call.

### Phase 2 (2026-12-17): in progress

- Batch 2.2 (the content match) is closed.
- Batch 2.1 (the session core: `src/session.rs`) is running with the
  corrected rules of the tracker (D28, D30, D32) in its briefing.
- Next batches: the relay logic and the lifecycle (result buffer,
  conversion, the session socket, limits and eviction, the HTTP flow); the
  memory admission with the stub's live protocol and the integration
  scenarios 7 to 21; then the phase review.
- Still open for the later briefings (readiness notes of the reviewer):
  `AppState` needs the registry, the effective mode and the shutdown signal;
  `serve_flat` bakes in the empty-reply retry (D29 needs a switch); the
  socket task carries `()` only; nothing ends sessions or answers live
  requests with 503 at SIGTERM; `run_flat_collect` takes `&Credential`.
- 2026-12-17: the ride-along items of phase 1 are closed (240 tests, also
  under CPU load). Plan: the `session lost` reasons `timeout`,
  `empty_twice` and `shutdown` in `04-09`.
- Batch 2.1 (the session core, `src/session.rs`, 3,110 lines, 24 module
  tests) is complete after one provider timeout and a resume. Gates
  confirmed by the orchestrator: fmt clean, clippy clean, 263 tests, release
  build. Review running: implementer-review on a frozen copy
  (`/tmp/opencode/review-b4-1/`).
- Batch 2.3 (the relay exchange in `src/relay.rs`: the conversion of tool
  results, the size limits, `RelayExchange` with the matching rule, the
  session socket task) started in parallel on its own file.
- Notes for the next batch (the wiring): the turn totals for the `turn ok`
  line need a seam out of the loop; `cleanup_stale_sockets` must be wired
  at boot; the process-holding tests of `session.rs` have their own test
  lock (the lock of `cli.rs` is private).
- 2026-12-17: batch 2.3 (the relay exchange, `src/relay.rs`: `RelayExchange`,
  the conversion with the error marker, the size limits, the session socket
  task) is complete: 24 new tests. One integration test showed a transient
  failure under load; a hunt for it is running.
- Review of batch 2.1 (the session core): "approved with findings". Major:
  a stdin write could block the actor loop without a limit (a CLI that does
  not read stdin wedged the loop: no timer and no command ran). Minor, among
  others: a stale session was never closed; the state stayed `Starting`
  through the first turn; the hint of a continued request was lost; the
  `session lost` line was written while a request waited; a completion
  outside a turn was applied as a turn response; two test modules held
  different test locks while a watchdog test kills every CLI group.
- Readiness for the wiring: `DeniedCall` must carry the `tool_use` ids (the
  CLI echoes every delivered result as a `user` event; without the ids every
  delivery would end the session as a denial); the listener moves into the
  socket task; the handle needs the time of the end of the turn and of the
  start of the wait; an eviction during a turn waits for the end of the
  turn; `start` takes the first messages (the transcript must not be empty
  while the handle is in the registry).
- Plan: a stale session closes without its own log line (the
  `session fall back` line of the request is the record); the echo row in
  "Denied and late calls".
- Fix rounds running in parallel: the engine session (`cli.rs`: the ids on
  `DeniedCall`, the order of the late-block test, the shared test lock,
  `exit_code`) and the session-core session (`session.rs`: the interruptible
  stdin writes and the other findings).
- Briefings ready below `/tmp/opencode/briefs/`: the wiring of the exchange
  into the loop with the limits (b6b-wiring.md), the HTTP flow of live
  requests (b6b-routes.md), the memory admission with the live protocol of
  the stub and the scenarios 7 to 21 (b7.md).
- 2026-12-17: the flake is found. Under CPU load (16 busy loops) the race
  test failed in the order "assistant events before the stream events, one
  event per block": the stub sends the `tools/call` between two stdout
  lines, and under load the call overtakes the second line. In a window
  without `stream_event` lines the fallback rule (D30) and, for a gap of
  100 ms or more, D32 end the window with the block that it holds: the
  caller gets the text block with `end_turn` and loses the tool calls.
  This is the documented fallback for a shape that the real CLI does not
  write (the documented order puts the stream events first; the CLI writes
  every line before it sends a call). The test now asserts the outcome per
  the rules: complete, or a clean truncation to a one-block prefix, for the
  three adversarial shapes; `after` + one event per response stays strict.
  Suite green three times and once under load (297 tests). For the phase-2
  review: the residual risk of D32 under extreme load (a stall of 100 ms
  or more between the lines after a call) is the decided trade-off.
- The engine items for the loop are in: `DeniedCall { tool_use_ids }`, the
  late block does not complete a remembered call, one shared test lock,
  `exit_code` for the crate.
- 2026-12-17: the fix round of the session core is complete: the stdin
  writes run in a spawned task that owns the CLI process (the loop keeps its
  timers and commands while a write waits); a stale session closes when no
  turn is in flight; `Turning` for the first turn; `set_hint`; publish
  before the wake; a completion outside a turn is a late block; the shared
  test lock; the timing tests use signal files. Gates confirmed by the
  agent: fmt, clippy, 298 tests, three runs in a row.
- Phase 2 running in two parallel batches on disjoint files: the wiring of
  the exchange into the loop with the limits and the API for the route
  (`src/session.rs`, `src/error.rs`), and the HTTP flow of live requests
  (`src/routes.rs`, `src/main.rs`, `tests/live_flow.rs`). Next: the memory
  admission with the live protocol of the stub and the scenarios 7 to 21
  (briefing ready), then the phase-2 review.
- 2026-12-17: the wiring batch (2.4.5 rest, 2.4.2, 2.3.4 loop side, the
  API for the route) is implemented: the socket task of the relay channel
  starts with the session; the calls go through the exchange; the tool
  results of the caller reach the held calls; held time, idle time, maximum
  age and the caps; `Close(Shutdown)` answers the waiters with 503. In
  review (with the fix round of the session core) on a frozen copy.
- The HTTP flow of live requests (2.4.1, the route part of 2.2.3, the boot
  part of 2.1.1, D18, the counts of `/health`) is implemented and verified
  by the orchestrator: 327 tests, the four gates.
  - Found on the way, a defect of phase 1: `transcript::first_user_line`
    returns the line WITH its newline (the bytes that the Python proxy
    writes) and `cli::write_line` appends a second one. Flat mode sent the
    CLI a blank line after every request. The route strips the newline at
    the call site now (both modes). Pending for the next fix round: the
    strip at the choke point (`write_line`) and the doc of the flat runners.
  - The shutdown waits up to 10 s for the session loops to end (inside the
    60-second budget), so that each loop writes its `session lost ... reason
    =shutdown` line before the process exits.
  - The tests of flat mode (`tests/flat_relay.rs`, `tests/endpoints.rs`) set
    `PROXY_SESSION_MODE=flat` explicitly: live is the default of the route
    now, and the stub of flat mode reads stdin to the end, which never ends
    in a live session.
- Split of the last phase-2 batch: (a) the memory module as pure functions,
  the live protocol of the stub and the scenarios 7 to 19 and 21 run now,
  in parallel with the review; (b) the eviction run in `start`, the boot
  line and the two memory scenarios follow the fix round of the review.
- 2026-12-17: review of the wiring batch with the fix round of the session
  core: "approved with findings" for both, no major. The probes confirmed the
  nine items of the fix round (a first line of 1 MB that the CLI does not
  read ends at the turn limit; `Close(Shutdown)` during a write gives 503
  in 1 ms; 56 session tests in five runs, also under load).
  Findings of the wiring, all minor: a replay of an old continuation closed
  the session (the plan: it stays); the end of the socket task left the
  loop alive without a relay channel; the cap check and the insert were not
  atomic (two starts passed a cap of 1); rule 3 answered `shape` for every
  tail; a continuation queued behind `Close(Shutdown)` got `dead` instead
  of 503; `set_hint` let a refused request overwrite the hint; `len()`
  counted dead handles; the short directory of D26 breaks with a long
  `TMPDIR`; the warning line of D26 was not the text of 04-09.
  Fix round running (session, route, engine and relay files), in parallel
  with the stub and the scenarios.
- 2026-12-17: phase 3, the tasks without a dependency in the plan, started
  before the end of phase 2 (a decision of the orchestrator: they touch no
  Rust code and read only the contract of the log lines): 3.2.1 the key
  `model_group_settings.forward_client_headers_to_llm_api` with the two claude
  groups in `piglet/ai/litellm/config.yaml`; 3.3.2 two sentences in the README
  of the gateway; 3.4.1 `probes/acceptance_report.py`; 3.4.2
  `probes/upstream_checks.py`. 24 tests of the standard library, verified by
  the orchestrator. Corrections after the first handoff: `two-turns` sends
  the tool definition (a request without tools runs flat, so a toolless
  command could never show the live lines of P1) and runs the deterministic
  form of P1 (one forced tool call, then a second user turn); a `PASS`
  without a control file is marked partial. The log lines of the code match
  04-09 (checked for every line the report reads). The optional task 3.2.2
  (a throwaway gateway) is not done.
- Plan: the row `mode` of `/health` in 04-09 said that a too-long socket path
  gives `flat`; aligned with D26 (the mode is the configured mode; the
  sockets move).
- 2026-12-17: the fix round after the review is complete (the nine findings,
  the strip of the stdin newline in `write_line`, the fallback of D26 to
  `/tmp` with a long `TMPDIR`, the warning line of D26 in the text of 04-09,
  `len()` counts the live handles, the hint rides on the `Continue` command,
  the start lock makes the cap check and the insert atomic). Gates of the
  agent: fmt, clippy, release build; 61 session tests; the whole suite 374
  tests (three runs: one run had one failure in a scenario of the repeated
  request — see D33).
  Known limit: an evicted session leaves the registry at its eviction (the
  cap count is exact at the insert); a repeated request during the last turn
  of an evicted session starts a fresh session.
- D33 (vetoable, found in the build): a retry of the gateway was no
  continuation of its session from the second turn on. The transcript grows
  at the acceptance of a continuation and holds the response after the turn;
  the candidate selection needs the transcript to be a prefix of the request.
  The retry arrived with an empty tail (a fresh start) or found no candidate.
  Now the loop keeps the hashes of the whole request of the running turn and
  of the last turn with a response; a request with the same hashes joins the
  turn or receives the stored response. Debug line `session repeat sess=<id8>
  running=<true|false>`; the report counts one line per turn number.
  Running in the wiring session; the scenario agent writes the tests of
  scenario 15 against the rule.
- 2026-12-17: D33 is implemented: the loop keeps the hashes of the whole
  request of the running turn and of the last turn with a response
  (`SessionSummary.running_request`, `stored_request`); `select_repeat`
  runs before the candidate selection by transcript; `repeat_with` joins
  the turn or returns the stored response; rule 2 of the loop answers an
  empty tail with the stored response. Gates of the agent: fmt, clippy,
  release build; 65 session tests; the whole suite 385 tests, three runs.
- The stub speaks the live protocol (script keys `live`, `init`, `steps`,
  `tools_calls`, `parallel`, `identical`, `denied`, `compact_boundary`,
  `sleep_ms`, `hang`, `exit_code`, `user_result_echo`, `record_answers`);
  `tests/live_sessions.rs` holds the scenarios 7 to 19 and 21 (27 tests,
  none ignored). The memory module exists as pure functions (reader,
  `Admission`, `admit`, `boot_check`, `log_memory_line`; 14 tests).
  The plan's scenario 11 said "runs flat" for the document block; D1 makes
  each of the three a fresh start: the text is aligned.
- Open for the admission batch: orphaned `/bin/sh` stand-ins of the unit
  tests of `session.rs` were seen twice after a run of the whole suite.
- 2026-12-17: the memory admission is implemented: the eviction run in
  `SessionRegistry::start` (after the caps, before the socket): one reading;
  at the soft line one `Idle` session after the other, the oldest
  `last_used` first, each with a re-read after its end; the hard line also
  evicts the sessions that expect results and runs the request flat; the
  actions `evict`, `flat` and `reject` with the line of 04-05; a read error
  admits without a line. `SessionRegistry::with_cgroup_root` for the tests
  (no variable for the root). The boot line `memory line off: <reason>`.
  The registry sweeps the entries of dead sessions at `start` and at
  `summaries`. The stand-ins of the unit tests end at the end of stdin
  (`read -t`), and a janitor guard closes the sessions of each test.
  Scenarios 20 and the reason `memory` exist. 395 tests, three runs.
  Sent back: the wait for the end of a victim blocked a worker thread of
  the runtime (up to 2 s per victim); the run becomes asynchronous.
- The README of v2 exists (twelve parts of 04-10; the status says that the
  checks against the upstream did not run). The audit of the Dockerfile and
  of the compose file against 04-08: every rule is met, no change.
- Found by the README batch: the debug line `match fail sess=<id8> at=
  <index> why=<role|content|tool_use_id>` of 04-09 was emitted nowhere. It
  is the diagnostic of P2 and of O6; its implementation is the next batch.
  The plan now names the lines the code writes that 04-09 did not list (the
  two shutdown lines, the stale-socket warning and the boot count) and the
  files of the crate layout that were missing.
- 2026-12-17: the admission run is asynchronous (`start` is `async`; the
  waits are `tokio::time::sleep`; an async lock serializes the starts): the
  soft line with one victim measures 122 ms instead of the bound of 2 s, and
  `/health` answers in under 200 ms while an admission waits.
- The debug line `match fail sess=<id8> at=<index> why=<role|content|
  tool_use_id>` exists (a role hash and a content hash without the ids ride
  next to each transcript hash). Every row of "Debug lines" of 04-09 is in
  the code.
- Phase 2 is implemented. Gates run by the orchestrator on the stable tree:
  fmt clean, clippy clean, 408 tests (324 library, 1 main, 13 endpoints,
  19 flat relay, 12 live flow, 31 live sessions, 4 relay binary, 4 shim),
  release build. No stand-in, stub or shim process stays alive after the
  suite. The phase-2 review runs on the frozen copy
  `/tmp/opencode/review-p2`; the image build runs at the same time.
- Phase 3, the image (3.1.2, 3.1.3), verified by the orchestrator with the
  final Dockerfile and compose file: the image builds on the first attempt
  (`claude-subscription-proxy:v2-phase2`); `docker compose config` shows
  the memory limit; a throwaway container with `--memory 4g` and its own
  volume shows 4294967296 in `docker inspect` and in
  `/sys/fs/cgroup/memory.max`; `/health` answers `mode=live` with the two
  counts; the cgroup files are readable in the container (no
  `memory line off` line); the CLI is 2.1.345; the shim without a path
  exits with code 2; SIGTERM gives the shutdown line and exit code 0. The
  container and its volume are removed. The optional task 3.2.2 (a
  throwaway gateway on the dev machine) is not done: the gateway config is
  verified by the YAML parse and by the deploy (observation O3).
- 2026-12-17: the phase-2 review is "approved with findings". The
  acceptance holds: the four gates, 408 tests in three runs (one under a
  load average of 32), every scenario 7 to 21 mapped to a passing test, the
  probes of the reviewer (the deaths of the CLI at each point, the caller
  gone, the relay channel, the caps with 12 starts in parallel, the
  admission with a victim that cannot end, the shutdown with sessions in
  each state) as the plan says.
  Findings: (1) a missing `system/init` was never noticed in live mode (the
  model answers without its tool, the caller gets 200 instead of 502);
  (2) the session header was a hard filter, where the security rule of
  04-06 promises the content match as the fallback; (3) the relay channel
  could wedge until the turn limit when a big answer and a big call are in
  flight together (both above the socket buffer: a deadlock between the
  reading and the writing of one loop); (4) two identical first requests at
  the same instant opened two sessions; (5) the wait for the exit of the
  CLI had no bound after the end of stdout; (6) three rows of 04-04 say
  "the request runs in flat mode" where the session stays (rule 3, the
  replay, the replay of D33), and the route started a fresh session — a
  generalization of D1 that came from the briefing of the route batch;
  (7) the code had a rule for the value of the header, where 04-06 says
  the proxy has none; (8, 9) test hygiene (a test that depends on the
  length of `TMPDIR`; two tests and one scratch root that leave directories
  in the temp directory); (10) nits.
  Decisions of the orchestrator for (2), (6) and (7): the plan is explicit,
  so the code follows the plan (the fallback to the content match; flat
  mode where the session stays; no rule for the value). The author can
  overrule them.
  Open for the author: the `system/init` check in flat mode. The plan says
  "the run fails with 502" for a run with tools without `relay` connected;
  the code checks in live mode only. Recommendation (the reviewer's and the
  orchestrator's): no check in flat mode for v2.0 and an amendment of the
  plan, so that the switch back (`PROXY_SESSION_MODE=flat`) works whatever
  status text the CLI reports (Q3, O1). It blocks nothing else.
  For the deploy: `PROXY_LOG_LEVEL=debug` in the environment of the
  container during the checks (`system init`, `response end`, `match fail`
  and `session repeat` are debug lines).
  Two fix rounds run in parallel: the relay channel (a writer task that
  owns the write half; a stub key that holds its calls; the test with a
  result of 300,000 characters and a call of 250,000 bytes) and the loop,
  the route and the matching (the items 1, 2, 4, 5, 6, 7 and the nits).
- 2026-12-17: the author provided a subscription credential for a local
  validation against the real CLI (valid for 48 hours; the models `sonnet`
  and `haiku` only). The credential lives in two files outside the
  repository, mode 600 (`/tmp/opencode/.upstream-env`,
  `/tmp/opencode/.upstream-header`); it travels only in request headers and
  is in no file of the repository, no plan file and no brief. The checks of
  04-11 run locally against the production image
  `claude-subscription-proxy:v2-phase2` (the CLI 2.1.345) in a throwaway
  container: the smoke test, O1, P3, P4, P8, P1, P7, O3, O6, O7, a cache
  check of three turns, the acceptance task live and flat with a driver
  that acts as the caller, P5. The record is
  `research/upstream-checks-local-2026-12-17.md`. The checks on piglet
  after the deploy (the chain through the gateway, O4, O5) stay.
- 2026-12-17: the fix round of the phase-2 review is complete, in two
  parallel batches.
  - The relay channel: a writer task owns the write half of the socket; the
    reading loop never waits for a write. Reproduced with the probe of the
    review (a result of 300,000 characters and a call of 250,000 bytes
    wedged until the turn limit; the control size answered in 0.04 s); the
    new integration test failed before the fix and passes three times after
    it. The stub has the step key `hold_calls_until`.
  - The loop, the route and the matching: flat mode where the session stays
    (`TurnOutcome::StaysBehind`: a different tail during a running turn, a
    replay, a repeat that matches neither); the header falls back to the
    content match (the security rule of 04-06) and no longer filters the
    `match fail` lines; no rule for the value of the header; a missing
    `system/init` in live mode gives 502 `relay MCP server not connected:
    missing`; two identical first requests at the same instant open one
    session (`StartError::Repeat`); the wait for the exit of the CLI is
    bounded (5 s, then SIGKILL, reason `signal`); the command channel is
    unbounded (a close cannot be lost); the tests that depend on the length
    of `TMPDIR` or leave directories behind are fixed; five tests close the
    gaps of the review (the repeat during the first turn, the corrective
    turn then a second turn, a 429 in a live turn, a death while results
    are expected and while idle).
  - Gates run by the orchestrator on the stable tree: fmt clean, clippy
    clean, 421 tests (328 library, 1 main, 13 endpoints, 19 flat relay,
    20 live flow, 32 live sessions, 4 relay binary, 4 shim), release build;
    no process and no temporary directory left. The probes of the review
    (`r5`, `r7`, `race0:30` with 0 of 30 pairs, `wedge`, `noinit`, and the
    relay wedge) pass against the real crate (runs of the two agents).
  - The author considers dropping `PROXY_SESSION_MODE` from the production
    build (live mode only; flat stays the fallback of a request). Open,
    with the decision on the `system/init` check in flat mode, until the
    local checks against the real CLI report O1 and P1.
- 2026-12-17: D34 (decision of the author): v2 has no mode switch. The
  image serves live mode only; `PROXY_SESSION_MODE` exists only in builds
  with the feature `test-stubs`; a set variable in the image is ignored with
  one warning line at start. Flat mode stays the path of a request. The way
  back is a revert commit and a redeploy. The control run of the acceptance
  test is a run against the Python proxy in production before the push (the
  task 4.0.1); the report reads the `relay:` lines of the Python proxy
  (only those: a client sends requests without tools during a session).
  The plan is aligned (04-03, 04-08, 04-09, 04-10, 04-11, 01-goal, 01-01,
  the README of the plan, the phases); the README of v2 too (725 lines).
  Reason of the author: the switch was never liked; when live mode does not
  work, the author reverts, and v2 in flat mode is the Python proxy again.
- The README of v2 describes the three corrections of the review (flat mode
  where the session stays, with a table per reason; the header as a
  narrowing with the content match as the fallback; no rule for the value)
  and the additions (the missing `system/init`, one session for identical
  first requests, the `match fail` line).
- 2026-12-17: D34 is in the code: `PROXY_SESSION_MODE` exists only with the
  feature `test-stubs` (`MODE_SWITCH_EXISTS`); the release build ignores a
  set variable with one warning line after the logger starts (the exact
  text of 04-09). Proof of the agent on the release build: the warning,
  `mode=live` in the listening line and in `/health`, exit 0 on SIGTERM.
  Gates run by the orchestrator: fmt clean, clippy clean, 423 tests
  (330 library), release build. The image `claude-subscription-proxy:
  v2-phase2b` is built from this state. The re-review of the fix round and
  of D34 runs on the frozen copy `/tmp/opencode/review-p2b`.
- 2026-12-17: the local checks against the real CLI (the record is
  `research/upstream-checks-local-2026-12-17.md`; 25 requests, no 429, the
  credential in no log).
  - **P3 failed**: CLI 2.1.345 denies every relayed call in a `-p` run
    without a flag (`system subtype=permission_denied`, the decision
    `reject`, the source `config`); no `tools/call` reaches the shim; the
    live session ends as `unrelayed detail=denied`. With
    `--allowedTools mcp__relay__*` both calls of one response reach the
    shim in block order and the turn completes. The task 5.1.3 is done
    before the push: the flag goes into the argv (running); the plan is
    aligned (04-02, 04-03, 07).
  - O1: the status is exactly `connected` (`{"name":"relay","status":
    "connected","source":"dynamic"}`). The `system/init` check therefore
    follows the plan in flat mode too (running).
  - P1 at the level of the CLI: three user turns in one process, three
    `result` events, one session id. P2 at the level of the CLI: the cache
    reads the previous prefix (turn 2: cache_read 3207, cache_creation 59;
    turn 3: 3266 and 12). P4: `stream_event` lines are present;
    `message_stop` is the signal. P5: one live CLI has about 129 MiB.
  - The flat path of v2 serves the acceptance task end to end through the
    real CLI (11 requests, the ten markers correct); the flat cache table
    is as the plan predicts (`cache_r` fixed at 2009, `cache_w` grows).
  - Surprises: `system/init` is written again at every CLI turn (the
    tracker signals only the first); new event types (`permission_denied`,
    `status`, `rate_limit_event`); the denial lands inside the response
    window; the two-calls prompt of the probe was too weak (one call).
  - Open: a debug line for the `result` event (the observation O7 as
    written needs it); a session that is killed before its `result` event
    does not add its cost to the quota record (as today).
- 2026-12-17: the re-review of the fix round and of D34 is "approved with
  findings": every earlier item is fixed under the probes of the reviewer
  (the relay wedge answers in 0.05 s; 0 of 30 pairs of identical first
  requests; the stuck CLI ends 5.0 s after its output; the header sequences
  rejoin their session; D34 on both builds). The gates: 423 tests in three
  runs, one under a load average of 38.7.
  New findings, all small: one unit test of the configuration is red in the
  build without the feature (the gates always pass the feature; the gate
  `cargo test --locked --lib` is added to the plan); a `Repeat` queued
  behind `Close(Shutdown)` must get the 503; two tests of `tests/
  flat_relay.rs` depend on a short `TMPDIR`; the wording of "a repeat that
  matches neither" (flat only in the case the loop sees; a late copy that
  continues no transcript finds no candidate and is a fresh start); the
  housekeeping sentence; the empty value of the header in 04-06. The plan
  is aligned for the wording and the gates; the shim row names its known
  limit (blocking writes; a call of several times the socket buffer).
  Outside the proxy: with a stand-in that writes a call of 900,000 bytes
  without reading, the block sits in the two pipes between the CLI and the
  shim; the real CLI is expected to write asynchronously (not verified).
- 2026-12-17: the last rounds before the image.
  - The allow rule `--allowedTools mcp__relay__*` is the last pair of the
    argv (flat runs and live sessions).
  - The `system/init` check runs in every run with tools (one rule
    `cli::relay_init_problem` for the flat runners and the session loop):
    a failed check and a missing init give 502 `relay MCP server not
    connected: <status or error | missing>`.
  - The re-review's items: the unit test of the configuration passes in the
    build without the feature (the fifth gate `cargo test --locked --lib`
    is in the plan and in the README); a queued repeat gets the 503 at the
    shutdown; the two tests that depended on the length of `TMPDIR`; the
    wording of the plan and of the README for a late copy of an old request;
    the debug line `result event sess=<id8 or -> cost_usd=... in=... out=...
    cache_r=... cache_w=...` (for O7).
  - Test hygiene: the stand-ins of the unit tests run on dash (`/bin/sh`);
    the wait helper polls its signal file (15 call sites); two death tests
    wait for a signal.
  - Gates run by the orchestrator: fmt clean, clippy clean, 433 tests with
    the feature and 339 without it, release build; no process and no
    temporary directory left. The pre-push checklist of 04-08 names the
    five gates, the absence of `PROXY_SESSION_MODE` in the environment, the
    control run before the push and `PROXY_LOG_LEVEL=debug` during the
    checks. The reviewer's addendum runs on `/tmp/opencode/review-p2c`; the
    image `claude-subscription-proxy:v2-final` is built from this state.
- 2026-12-17: the local checks against the real CLI, round 2, on the final
  image (the record has the section). The remedy of P3 works: two calls of
  one response reach the caller; three turns run in one session; the sizes
  behave (60,000 continues; 600,000 is `oversize` and the answer arrives;
  the error result continues); the live cache table is as the plan
  predicts (`cache_r` 1054, 3194, 3384, 3488, 3653; `cache_w` 2140, 190,
  104, 165, 147) next to the flat table (`cache_r` fixed at 2009); the
  `result event` line mirrors the turn lines; one live CLI has about
  131 MiB. About 32 requests, no 429, the credential in no log.
  - **New blocker**: the acceptance task (a chained tool task) lost its
    live session at 9 of 10 continuations with `unrelayed detail=
    late_call`, about 1.1 s after the accept of the results, with no
    `turn ok` in between. The answers were correct (a fresh session each
    time); the cache benefit was lost at every step.
  - Cause, read in the code by the orchestrator: after the accept of the
    results the exchange of the ANSWERED response is still in place and
    complete; the call of the NEXT response arrives and that exchange
    judges it `Late`. The plan has rule 7 of "Result buffer and matching
    rule": a call that arrives after the accept belongs to the next
    response and is parked.
  - Second risk for the same order: the real CLI sends its call about
    4 ms before `message_stop` and the `assistant` events after it, so
    the quiet period (D32) is armed for the trailing lines of a healthy
    response. D32 is amended: only before the `message_stop` of the window
    and while no content block is open. The measured order of the real CLI
    is in the table of facts of 07.
  - The fix batch runs (the loop, the tracker, the stub, the tests).
- The addendum of the reviewer to the last changes: "approved with findings";
  "ready for the push from the side of the code". The allow rule reaches
  the CLI intact in flat runs and in live sessions; the init check in flat
  runs passes 25 cases through the stub; the queued repeat gets the 503;
  the build without the feature is green. New findings, all off the path of
  a request: the `result event` line prints the usage of the tracker (the
  usage since the last continuation) instead of the usage of the event; two
  tests of `tests/flat_relay.rs` still fail with a `TMPDIR` longer than 28
  characters; in the passthrough runner the missing-init 502 comes before
  the classification of the exit; two lines of the plan (the argv block,
  the sentence on the status names). The plan is aligned; the code items
  follow the batch of the chained calls.
- 2026-12-17: the chained calls are fixed. Rule 7: after the accept of the
  results, a call that the answered exchange would judge `Late` is parked
  for the next response (a blanket park deadlocked the dispatch of one
  call at a time; the parked call is re-fed when the next exchange opens).
  D32 is amended: the quiet period applies only before the `message_stop`
  of the window and while no content block is open. The stub writes one
  message id per live response and has the step keys
  `calls_before_assistant_events` and `pause_after_line_ms`. Two
  integration tests (a chained tool task over six turns in one session;
  the order of the real CLI with a slow last block) failed before the
  fixes and pass after. 438 tests with the feature, 342 without it, three
  runs, one under load. Still running: the usage of the `result event`
  line (the event's own numbers), the two tests under a long `TMPDIR`, the
  order of the exit classification in the passthrough, and the edge of
  rule 7 (a parked call whose response has no relay calls is a late call).
- 2026-12-17: the last items before the freeze. The `result event` line
  prints the usage of the event itself; the two tests of `tests/
  flat_relay.rs` are independent of the length of `TMPDIR` (a token of
  their own; a regular file where the socket directory must go; a guard
  that sweeps the fallback directories); the passthrough runner classifies
  the exit before the missing-init 502; a call parked under rule 7 whose
  response ends without relay calls is a late call. The stub drains the
  answers of the shim from a reader thread with an unbounded queue (the
  big-answer test wedged in the pipes between the stub and the shim in
  about one of ten runs under load; now 20 of 20 and the suite twice under
  load). Gates run by the orchestrator: fmt clean, clippy clean, 440 tests
  with the feature and 344 without it, release build; nothing left behind.
  Frozen copy `/tmp/opencode/review-p2d` for the second addendum of the
  reviewer; the image `claude-subscription-proxy:v2-final` is rebuilt from
  this state for the third round of the local checks.
- 2026-12-17, about 17:00 UTC: the subscription is blocked by the monthly
  spend limit of the org (`overageDisabledReason: org_level_disabled_until`
  in the `rate_limit_event`); the 5-hour window alone does not restore it.
  The third round of the local checks stopped at its first request; the
  fix of the chained calls is in the image but not validated against the
  real CLI. The checks of round 3 (the acceptance run first) run again
  when the limit is raised.
- **A gap in live mode, found by the blocked request** (the raw capture is
  `/tmp/opencode/upstream/raw4-stdout.log`): the CLI turns a rejected
  request into a synthetic `assistant` text ("You've hit your org's monthly
  spend limit …"), then a `result` event, and exits with code 1. The
  events carry the fact: `rate_limit_event` with `status: "rejected"`;
  the assistant event with `is_api_error_message: true`,
  `api_error_status: 429`, `api_error: usage_limit_reached`; the `result`
  with `is_error: true`, `terminal_reason: "api_error"` (its `subtype` is
  `success` — not a signal). In flat mode the classifier reads the buffers
  at the exit and answers 429. In live mode the loop delivered the
  synthetic text as the response at the `result` event, before the exit:
  `turn ok mode=live`, HTTP 200 — the gateway would not fall back. The
  plan says: an exhausted subscription is a hard 429. The fix: a turn
  that saw a rejected `rate_limit_event` (or an assistant event with
  `is_api_error_message`) delivers no response; the loop classifies at
  the exit as the flat runner does (429 with `retry-after`; the session
  closes). Queued until the research on CLIProxyAPI is in.
- The author asked for a pause: no new work is spawned until the research
  on CLIProxyAPI (doc-lib) answers whether it is what v2 builds.
- 2026-12-17, evening: the author lifted the pause ("continue with your
  implementation"). The hard 429 in live mode is implemented: a tracker
  signal `ApiErrorMessage` (an `assistant` event with
  `is_api_error_message`), the loop flag `limit_rejected` (through the
  shared `cli::rate_limit_rejected`, the statuses of the flat classifier);
  such a turn publishes no response and is classified at the exit (429 with
  the official body, `x-should-retry: true`, `retry-after`; `session lost
  … reason=exit 1`); the conservative path delivers the held response when
  the CLI exits 0 without a limit classification. The stub has the step key
  `limit_notice`. Two integration tests answered 200 with the notice before
  the fix and 429 after (the first turn and a later turn).
  Gates run by the orchestrator: fmt clean, clippy clean, 445 tests with the
  feature and 347 without it, release build; nothing left behind. Frozen
  copy `/tmp/opencode/review-p2e` for the review of the chained-calls fix,
  the 429 fix and the open items of the earlier addenda (a fresh reviewer
  session; the predecessor was cancelled). The image
  `claude-subscription-proxy:v2-final` is rebuilt from this state.
- 2026-12-17, evening: **the acceptance test passes against the real CLI,
  in the production image** (round 3, second attempt; the record has the
  section). Eleven requests in ONE session (`turn=1` to `turn=11`), no
  session lost, no fallback, no `match fail`, the ten markers correct.
  Criterion 1: ok (the margin is exactly 1000 at every step). Criterion 2:
  ok (the cache writes of steps 2 to 10: 1100 live against 15204 in the
  flat run; the limit is half of the flat run — live writes 7% of flat).
  Criterion 3: ok (read share 0.968; the goal is 0.75; flat is about
  0.46). The chained calls (the blocker of round 2) are validated as fixed
  on the real CLI. P3/P8, P1, a longer chain and O7 pass. The flat control
  of the report is the flat run of round 1 made with the image that still
  had the mode switch (a local stand-in); the control of the plan is the
  Python proxy before the push. 21 requests, no 429, the credential in no
  log. The hard 429 on an exhausted subscription was not seen again (the
  limit had been raised): its evidence is the raw capture and the tests.
- 2026-12-17, late: the review of the chained-calls fix and of the hard 429
  (a fresh session; the record of the measures is in the research file):
  "not mergeable — two more commits, then merge". The gates are green
  (445 tests, three runs, one under load; also under a `TMPDIR` of 55
  characters); rule 7 (14 cases), the D32 amendment (a table of 30 states),
  the stub's reader thread and the earlier items hold under the probes.
  The reviewer read the raw captures line by line and found that the plan,
  the stub and the tests modeled the order of the real CLI wrongly: each
  echo (`assistant` event) comes BEFORE the stop of its block and before
  the call; the call at the stop of its block; one call at a time (the
  next after the answer of the one before); `message_stop` after the last
  stop. In that order:
  - HIGH: the response after two relay calls was cut to one block. The
    second call goes out after the first answer, arrives after the accept,
    and was fed to the tracker as a signal for the next window, which then
    completed at its first echo. (The acceptance run passed because every
    step had one call.) Fix: the tracker hears a call only when no exchange
    recognizes it (rules 8 to 10 of the plan).
  - HIGH: the hard 429 waited for an exit that the CLI does not make in
    live mode (stdin open): the 429 would have come at the turn limit.
    Fix: at the `result` event of an error turn the proxy ends the CLI
    process and classifies at once (429 for a limit; 502 for another API
    error; a recovered turn is delivered). `session lost … reason=signal`.
  - MEDIUM: a crash after a healthy response was classified 429 (the
    wording regex matched the type name of the `rate_limit_event` with the
    status `allowed` that the CLI writes after every response). Fix: the
    regex skips those lines. **This amends the classifier rule of 04-02,
    which was parity with the Python proxy** — decided by the orchestrator
    within the plan's own statement ("a healthy `rate_limit_event` never
    gives a 429"); the author can veto.
  - LOW: plan gaps (rule 8 to 10; the `finish_window` doc; the stub doc) and
  the wrong order in the docs; NIT: the guard for a long `TMPDIR` in the
  other test binaries; the init check before the 429 classification.
  The plan is aligned (04-02, 04-03, 04-04, 07; the research record). The
  fix round runs; then a new freeze and the reviewer's re-check.
- 2026-12-18, after midnight: the fix round of that review is complete.
  - Finding 1: the tracker hears a `tools/call` only when no exchange
    recognizes it (rule 9); beyond the trial of the reviewer, a remembered
    call (D30) is discarded when a stream line of the window arrives (D30
    amended; in the order of the real CLI such a call belongs to the
    response before). The stub has the step keys `captured_cli_order` and
    `api_error_notice`. Five integration tests for the follow-up after two
    relay calls failed before (one block, then `late_call`) and pass after.
  - Finding 2: at the `result` event of an error turn the proxy ends the
    CLI process and classifies at once (429 for a limit; 502 for another
    API error; a recovered turn is delivered); `session lost … reason=
    signal`. The stub's `limit_notice` stays alive by default.
  - Finding 3: the wording regex of the classifier skips the
    `rate_limit_event` lines (a crash after a healthy response is `dead`
    or 502, never a 429 with a 30-minute `retry-after`).
  - The docs in the code, the guard for a long `TMPDIR` in every test
    binary, the classification before the init check on a flagged turn.
  - Gates run by the orchestrator: fmt clean, clippy clean, 461 tests with
    the feature and 348 without it, release build; nothing left. The
    reviewer's probes pass against the real crate (nine `rawcli` shapes,
    `rawtk`, `r7`, `lim`); two of its probe cases are wrong as written
    (the old wait-for-the-exit expectation; a body cut in the probe).
  - Frozen copy `/tmp/opencode/review-p2g`; the reviewer's re-check runs;
    the image `claude-subscription-proxy:v2-final` is rebuilt from this
    state.
- 2026-12-18, 00:30 CET: round 4 against the real CLI (the record has the
  section) stopped at its first request: the subscription is exhausted
  again, and not by the 5-hour window alone (that window had reset at
  22:50 UTC; the request at about 23:25 UTC was still rejected — the
  monthly spend limit of the org stands). **The hard 429 is validated
  against the real CLI**: the caller got HTTP 429 `rate_limit_error`, the
  log `turn fail mode=live sess=<id8> turn=1 status=429`, no `turn ok`;
  the notice never reached the caller as an answer; `session lost … reason=
  exit 0` (the CLI exits 0 on the SIGINT of the proxy — the exit code on a
  rate limit varies: 0 here, 1 in the capture; the classifier reads the
  `result` event, not the exit code). Still open against the real CLI: the
  confirmation of the two-calls follow-up with two blocks (the fix of
  finding 1 of the review) — three requests in the next working window;
  otherwise the first check on piglet after the deploy.
- 2026-12-18: the reviewer's re-check of the fix round: "approved with
  findings — ready for the push, for the code under review". The three
  findings of the verdict before are fixed and hold under the probes (the
  tracker change beyond its trial "closes a gap the trial had"; a call
  before the first stream line of its own window is now whole). Open:
  - three shapes of a flagged turn off the captured path: a recovered
    relay response was held (a hang to the turn limit); no answer with a
    non-error `result` waited for the exit (a hang); the notice with a
    `result` without the error markers could be delivered (a 200);
  - a race at the cap boundary: `fail_waiters` woke the route before the
    loop set `Closing`, so a fresh start could count the dying session and
    run flat (15 of 120 under load at a cap of 1);
  - the wording filter kept a `rate_limit_event` line cut by the tail;
  - plan lines: the row on the order of the real CLI was broken over six
    lines (a mistake of the orchestrator), as were the amendments of the
    rows D30 and D32 (a fourth cell) and the row D33 (an unescaped pipe);
    the D32 reason cell; the sentence of rule 9; the bullet of 04-04 for
    the three shapes.
  The plan is fixed and a check of every table of the plan shows no row of
  a wrong shape. The last code round runs (the trial of the reviewer has
  the changes); then the freeze, the final re-check and the image.
- 2026-12-18: the last code round is complete. The flagged turn: only a
  completion without relay calls is held; at the `result` event the process
  ends when the result is an error turn, no answer is held, or the last
  `assistant` event was the notice. `fail_waiters` sets `Closing` and
  removes the handle before the waiters wake (the cap race: 120 of 120
  fresh starts open a session under load, before 10 of 120 were refused).
  The wording filter drops cut `rate_limit_event` lines too. Three
  integration tests and one unit test failed before and pass after.
  Gates run by the orchestrator: fmt clean, clippy clean, 465 tests with
  the feature and 349 without it, release build; nothing left. Frozen copy
  `/tmp/opencode/review-p2h`; the reviewer's final pass runs; the image
  `claude-subscription-proxy:v2-final` is rebuilt from this state.
- 2026-12-18, 01:20 CET: round 5 against the real CLI (the record has the
  section) stopped at its first request: the subscription is still
  exhausted (the same window; the monthly spend limit of the org behind
  it). The hard 429 reproduced identically to round 4. Open against the
  real CLI: the two-calls follow-up with two blocks (the fix of finding 1
  of the review) — three requests, specified in the record; to run in a
  working window, or as the first check on piglet after the deploy.
- 2026-12-18, 01:45 CET: **the final pass of the reviewer: approved.**
  "Ready for the push, from the side of the code." The findings of the
  verdict before are fixed and hold under the probes (the cap race: 160
  of 160 under load; the three shapes of a flagged turn end in 0.01 s;
  `src/session.rs` equals the trial of the reviewer line for line). The
  gates on the frozen copy: 465 tests, three runs, one under load and one
  under a `TMPDIR` of 55 characters; the sweeps zero. The reviewer's own
  count over every table of the plan: no row of a wrong shape.
  What remains: three nits of documentation (the comment of the wording
  filter and a benign edge: a tail with only the notice line — a one-line
  fix; two clauses of the plan), the README (the final alignment), and —
  not code — the two-calls follow-up with two blocks against the real CLI
  (blocked twice by the exhausted subscription; the first check on piglet).
  The classifier rule of 04-02 changed in this round; the author can veto.
- 2026-12-18, 02:10 CET: **the build is complete; the tree is ready for
  the pre-push checklist of the author.**
  - The last nits are closed: the wording filter keeps the line of the
    CLI's notice (a tail with only the notice is a 429 by wording again);
    the two clauses of the plan; the README (823 lines) aligned with the
    final plan.
  - Final gates run by the orchestrator: fmt clean, clippy clean, 466 tests
    with the feature and 350 in the build without it, the release build,
    the 30 tests of the probes; no process and no temporary directory left.
    The image `claude-subscription-proxy:v2-final` is built from this
    tree. About 27,700 lines of Rust in `src/`, 8,600 in `tests/`.
  - The review chain: phase 1 (four passes), the session core, the wiring,
    phase 2, then three rounds on what the real CLI exposed — the last
    verdict is "approved; ready for the push, from the side of the code".
  - Facts for the commit of the author: the provided token is in no file
    of the repository (the `sk-ant-oat01...` of the two old READMEs are
    placeholders with an ellipsis); `target/` and `probes/__pycache__` are
    ignored; the gateway change (the forwarding key and the sentence in
    the README of the gateway) is already in a local commit of the author
    (`37e1733`), not pushed at the last fetch — `main` is 7 commits ahead
    of `origin/main`; the stray `AD piglet/ai/ai/_tmp/.gitignore` is gone.
  - Still open against the real CLI: the two-calls follow-up with two
    blocks (blocked twice by the exhausted subscription; the first check
    on piglet). For the author's eye: the classifier rule of 04-02
    changed (the wording regex ignores `rate_limit_event` lines).
- 2026-12-18, evening: **the package split (D35).** The author decided that
  the proxy is "now much more than 3 python files": the code moved into its
  own public repository, `Neunerlei/claude-subscription-proxy` (on this
  machine `/media/neunerlei/Work/Neunerlei/claude-subscription-proxy/`);
  `ops` houses only the compose file that pulls the built image.
  - The move: the crate, `probes/` and `ideas/` went from
    `ops/piglet/ai/claude-subscription-proxy/` into the new repository; the
    two old directories of `ops` (`claude-subscription-proxy-python/`,
    `claude-subscription-proxy-rust/`) went to `history/` there. The author
    ignores `history/` in Git (`history/.gitignore` holds `*`): the old
    code stays on the machine of the author; the public repository does not
    publish it.
  - The image: the runtime is `neunerlei/nginx:1.31` in proxy mode — nginx
    serves port 80 and proxies to the binary on `127.0.0.1:3456`, which
    Supervisor starts through `PROXY_APP_COMMAND`; the entrypoint of the
    base image owns `/claude-config` (`USER_OWNED_DIRECTORIES`); the
    entrypoint hook is gone. Proved in a throwaway container: `/health`
    through port 80, the memory limit, the nginx lines (upstream, 1900 s,
    buffering off, 32M), a stop in 1.2 s with exit 0. The image is 657 MB
    (before: 1.01 GB).
  - The pipeline `.github/workflows/deploy.yml`: test (the five gates),
    build-and-push (`ghcr.io/neunerlei/claude-subscription-proxy`: `latest`
    on `main`, `sha-<short>`, `v<version>`; a git tag `v*` builds too),
    deploy (the Dokploy webhook through the secret
    `DOKPLOY_DEPLOYMENT_WEBHOOK`; skips until it exists),
    remove-old-images (keeps five). Not run yet: the first run is on GitHub.
  - `ops`: the compose pulls `:latest` (`pull_policy: always`);
    `_dokploy.env` holds one entry (`PROXY_LOG_LEVEL`); the gateway's two
    `api_base` lines use port 80; the service README is short. Validated
    with the command of `ENV-SECRETS.md`.
  - A trap of the move: cargo's cached test binaries carried the old
    absolute path (`CARGO_BIN_EXE_…`), so the integration tests failed
    with "claude could not start: No such file or directory" until the
    sources were touched. The five gates pass in the new location: 466
    tests with the feature, 350 without it; the 30 tests of the probes.
  - New files: `AGENTS.md` and a handoff note for the next agent. (The note
    was removed on 2026-12-21; its content is in the project memory now.)
    The plan has D35; the deployment sections, the
    phases and the READMEs are aligned; the lint of the plan and the table
    check are clean.
  - Nothing is committed in either repository: the author commits.
