# Idea: claude-subscription-proxy v2 (Rust, live sessions)

**Status:** Decided (promoted by the author on 2026-12-16; ready for
`create-plan-from-idea`).
**Date:** 2026-12-16. **Version:** v1.
**Sibling:** none. This is the first idea document in the ops repository.
Predecessor by topic (code, not a document): the Rust learning PoC at
`piglet/ai/claude-subscription-proxy-rust/`.

This idea is not a plan. It decides what v2 is and why. The plan decides the
steps, their order and their effort. `create-plan-from-idea` writes the plan
into `plan/README.md` in this directory.

## Intro

This idea defines v2 of the claude-subscription-proxy: a new Rust service
that replaces the Python proxy in `piglet/ai/claude-subscription-proxy/`.
The job of the proxy does not change. It serves the Anthropic Messages API
through the official `claude` CLI, so that callers ride a Claude subscription.
Today each request starts a new CLI run, and the proxy puts the complete
conversation into one user message. In that mode Anthropic reads only the
system layer from the prompt cache. It writes the complete conversation to
the cache again on each request. About 54% of all prompt tokens are cache
writes, and a multi-step session costs about 10 to 15 times more prompt
tokens than an incremental cache needs. v2 adds live sessions: one CLI
process per conversation that keeps its native multi-turn history, so the
cache grows with the conversation. The time is right for three reasons: the
cause is measured, the CLI documentation confirms the mechanism, and only one
user is affected by the change.

## Non-goals

- No staged rollout and no side-by-side validation. The author pushes v2
  live in one step (Decisions, question 3a). One user is affected (question
  3b).
- No tool execution in the container. The tools run where the caller lives,
  under the permissions of the caller (decision of 2026-12-10).
- No direct API passthrough with `cache_control`. The subscription token
  works only as a claude-code client; a passthrough is fragile.
- No OpenAI-compatible endpoint. The LiteLLM gateway converts between the
  API formats.
- No second front door. LiteLLM stays the only entry: authentication,
  routing, fallbacks and logging.
- No horizontal scaling. Sessions live in the memory of one process. One
  replica is sufficient for the load.
- No port of the Python code shape. v2 is a new product (Decisions, question
  3c). The Python proxy and the Rust PoC are references for behavior only.
- No migration of stored sessions. Nothing is stored. The state volume holds
  quota files and CLI home directories only.
- No proxy mechanics in the context of the model. The text that the model
  sees stays functional (Part 3).
- No tag protocol (Decisions, question 7). v2 has the native relay as its
  only tool path. Flat mode is the fallback of live mode.
- No API key credential (Decisions, question 8). v2 accepts subscription
  tokens only. A metered key does not need the CLI: LiteLLM can send it
  directly to Anthropic.
- No OpenCode plugin in the plan (Decisions, question 11). It serves one
  client only. The README shows it as an example.
- No confabulation guard (Decisions, question 9). It was built for the tag
  protocol. The empty-reply retry stays, and the tool instructions keep the
  rule "never narrate a result you did not receive".

## Part 1 — Goals and acceptance test

v2 has one primary goal and two secondary goals. The primary goal is the end
of the token waste of flat mode. The first secondary goal is behavior parity:
v2 must do for its callers everything that the Python proxy does today. The
second secondary goal is a code base that teaches Rust to its author. Only
the primary goal has a measured acceptance test.

- Primary goal: in a multi-step session, the prompt cache covers the
  conversation from the second step on.
- Acceptance criterion per step: the content that step n-1 wrote to the
  cache is read by step n.
- Aggregate criterion: the read share over steps 2 to 10 is at least 0.75.
- Control run: the same scripted task in flat mode, on the same day, on the
  same model.
- Parity: the behavior of Part 2, with the remaining tests of
  `test_proxy.py` as the checklist.
- Learning goal: the README and the plan explain the Rust concepts where the
  code uses them.
- Rollout: one push. Flat mode is the automatic fallback for each request.

```agent-notes
- Acceptance test (primary goal): one scripted task with 10 tool steps,
  through the real chain OpenCode -> LiteLLM -> proxy -> CLI. Run it in live
  mode and in flat mode (PROXY_SESSION_MODE=flat), same day, same model.
  Read the turn line of Part 9 for each step.
- Usage source: the `assistant` events of each request. The usage of a
  `result` event covers all API calls of a user turn and is not per request.
- Per-step criterion for n >= 2 (the previous prefix is read):
  cache_r(n) >= cache_r(n-1) + cache_w(n-1) - 1000.
  The tolerance of 1000 tokens is an initial value; probe P2 calibrates it.
- Per-step criterion 2: cache_w(n) is about the size of the new content of
  step n (the tool result and the new messages), not the size of the
  history.
- Why not a read share on each step: a correct step can have a low share.
  Example: a step adds a tool result of 30,000 tokens on top of 25,000
  cached tokens. Read share = 25,000 / 55,000 = 0.45, and the step is
  correct.
- Aggregate criterion: sum of cache_r over steps 2 to 10 divided by the sum
  of (cache_r + cache_w) over steps 2 to 10 is at least 0.75. Flat mode
  today: about 0.46.
- Baseline in flat mode (measured 2026-12-15): cache_r is fixed at the
  [system+tools] layer: 21,491 tokens with 25 tools, 1,389 tokens without
  tools. About 54% of prompt tokens are cache writes.
- Parity checklist: Part 2 and the 22 tests of test_proxy.py that remain
  (38 tests in 13 classes today; Decisions, questions 7 and 9).
- Done-when for the idea: the acceptance test passes on piglet after the
  push.
```

## Part 2 — Behavior that v2 keeps

v2 is a new product, but its callers do not change. LiteLLM, OpenCode and
the CLI must see the same behavior as today. The Python proxy defines this
behavior with its README, its code and its 38 tests. The plan ports this
behavior as a checklist, not as code. Sixteen tests of the tag protocol and
of the confabulation guard are not part of the checklist (Decisions,
questions 7 and 9).

- Same endpoints. Authentication for subscription tokens, and the same error
  contracts.
- Same CLI isolation: credential, home directory, working directory, flags.
- Same native tool relay: the tools run at the caller, and the results come
  back with the next request.
- Same guard: the empty-reply retry (one internal retry).
- Same facts in the log for each request: tokens in, tokens out, cache read,
  cache write.
- Same configuration variables and same defaults, plus the new session
  variables of Part 4.

```agent-notes
- Endpoints: POST /v1/messages (stream and non-stream, with tools),
  GET /v1/models, GET /v1/models/{model_id}, GET /health, GET /quota.
- Authentication (proxy.py L1020-1051, reduced by Decisions, question 8):
  `Authorization: Bearer <token>` (the prefix match ignores case) or
  `x-api-key`. v2 accepts `sk-ant-oat*` only. The token becomes the env
  variable CLAUDE_CODE_OAUTH_TOKEN of the CLI. Any other value, or no value,
  -> 401 `authentication_error`. The message never echoes the token. /health
  and /quota need no credential. The Python proxy also accepted
  `sk-ant-api*` as ANTHROPIC_API_KEY; v2 does not.
- Header rule (Part 6): the gateway forwards every `x-` header of a client,
  including the `x-api-key` of the client. v2 uses the Bearer token when it
  is present and reads `x-api-key` only without a Bearer token. v2 never
  logs a forwarded header.
- Order of the checks (proxy.py L1400-1427): authentication; JSON body (400
  `invalid_request_error`, "invalid JSON body"); `messages` not empty (400,
  "messages array required"). Default model: PROXY_DEFAULT_MODEL = sonnet.
- Body limit: PROXY_MAX_REQUEST_BODY, default 33554432 bytes.
- CLI argv (proxy.py L483-520; identical in src/claude.rs L117-157):
  --print --input-format stream-json --output-format stream-json
  --include-partial-messages --verbose --no-session-persistence --model <m>
  --tools "" --strict-mcp-config --mcp-config <json>
  --disable-slash-commands --exclude-dynamic-system-prompt-sections
  --setting-sources "" and one of --append-system-prompt <text>,
  --append-system-prompt-file <path> (above 8192 bytes), or none.
- CLI environment (proxy.py L1054-1067): drop ANTHROPIC_API_KEY,
  ANTHROPIC_AUTH_TOKEN and CLAUDE_CODE_OAUTH_TOKEN from the inherited
  environment. Set the request token, CLAUDE_CONFIG_DIR and HOME to
  <STATE_DIR>/creds/<sha256(token)[:16]>/home. Working directory: /tmp.
- Relay (native mode): one MCP server `relay` from --mcp-config. The shim
  answers initialize, notifications/initialized, ping and tools/list. On
  tools/call it captures the call. Tool names: characters [^a-zA-Z0-9_-]
  become `_`; the proxy maps the names back on return and removes the
  prefix `mcp__relay__`. Response: `tool_use` blocks and
  `stop_reason: tool_use`.
- Response paths: `stream` without tools = the CLI `stream_event` deltas go
  to the client as SSE. With tools, or without stream = collect the turn,
  then one Anthropic message, or synthetic SSE (message_start, content
  blocks, message_delta, message_stop). A `stop_reason` of null becomes
  `end_turn`.
- Empty reply (no text, no tool_use): one internal retry.
- Failure mapping (proxy.py L919-1005): exhausted usage -> HTTP 429
  `rate_limit_error`, headers `x-should-retry: true` and `retry-after`
  (seconds until resetsAt), body with `request_id`. Detection: the regex
  `usage limit|rate.?limit|limit will reset|too many requests|\b429\b` on
  stderr or on the last 2048 bytes of stdout; or a `rate_limit_event` with
  `rate_limit_info.status` rejected, denied or throttled; or
  `errorCode: credits_required`. All other CLI failures -> 502
  `upstream_error`. Detail text: `claude exit <code> in <s>s: <evidence>`,
  or `<no output>`, cut to 300 characters.
- Quota tracker (proxy.py L180-330): one per credential, file `quota.json`.
  Fields: status, resets_at, rate_limit_type, overage_status,
  is_using_overage, session_cost_usd, session_turns, session_started_at,
  last_event_at. Window: 5 hours. Write through a `.tmp` file and rename. A
  `rate_limit_event` updates the rate-limit fields. A `result` event counts
  one turn. No soft warning near the limit (decision of 2026-11-26).
  In live mode a `result` event comes once per user turn, not per request.
  v2 counts `session_turns` per HTTP request and takes the cost from the
  `result` event.
- Log line of a request: `-> <model> cred=<key> stream=<s> msgs=<n>
  sys=<bytes> tools=<n> relay=<bool>`. Turn line: `in/out/cache_r/cache_w`.
- Text for the model with tools (NATIVE_TOOL_INSTRUCTIONS, proxy.py
  L655-668): the tools are provided and executed by the client; the session
  pauses until the result arrives; the model must never simulate or narrate
  a result that it did not receive.
- Variables and defaults: PROXY_PORT 3456, PROXY_HOST 127.0.0.1 (compose:
  0.0.0.0), PROXY_DEFAULT_MODEL sonnet, PROXY_SUBPROCESS_TIMEOUT 1800,
  PROXY_MAX_REQUEST_BODY 33554432, PROXY_LOG_LEVEL INFO, PROXY_STATE_DIR,
  CLAUDE_BIN claude. PROXY_TOOL_MODE, PROXY_MCP_RELAY_SCRIPT and
  PROXY_MCP_RELAY_PYTHON do not exist in v2: there is one tool path, and the
  shim is a subcommand of the binary.
- Spec: test_proxy.py, 38 tests in 13 classes. 16 tests leave the spec
  (Decisions, questions 7 and 9): the 5 tag-protocol tests
  (SplitTextAndToolCalls 3, test_tag_mode_unchanged,
  test_tag_trailer_unchanged) and the 11 guard tests (NarratedResults 7,
  AppendUserNote 2, Normalize 1, test_compliance_notes_per_mode 1).
  22 tests remain: IsEmptyReply 2, ToolNameSanitization 1, RelayTranslation
  3, NativeTranscriptRendering 2 (tool call and result rendering, native
  trailer), RelayMcpConfig 2, McpRelayProtocol 1, RelayRunnerIntegration 2,
  RateLimitClassification 6, ExhaustedCliIntegration 3.
- Two of the remaining tests verify the opposite of the live design:
  test_handshake_list_call_capture_withhold (McpRelayProtocol) and
  test_relay_capture_kills_stub (RelayRunnerIntegration). The shim captures
  and never answers; the proxy stops the CLI. They carry over as the intent
  of flat mode ("flat mode returns the calls of the turn and stops the
  CLI"), not as literal ports.
- Functions that leave with the guard: _narrated_results, _norm_for_compare,
  _history_text, _append_user_note, _compliance_note, COMPLIANCE_NOTE,
  COMPLIANCE_NOTE_NATIVE. Of the guards of the Python proxy, only the
  empty-reply check (_is_empty_reply) stays.
- Transcript: only the native rendering of messages_to_stream_json stays
  (TOOL CALL and TOOL RESULT entries for earlier turns). The tag rendering,
  serialize_tools_to_system, split_text_and_tool_calls and
  restructure_message_with_tools leave.
```

## Part 3 — Live sessions

A live session is one CLI process that serves a whole conversation. The
proxy starts it with the flags of flat mode and keeps stdin open: the CLI
reads one user message per turn, reports each turn with a result event, and
holds the complete multi-turn history. On a normal turn the prefix of each
API request is the complete previous request, so Anthropic reads that
prefix from the cache. The tool results of the caller travel back as MCP
results, and three properties of the CLI shape that path.

- Three properties of the CLI that shape the result path: the order in which
  it dispatches tool calls is not documented, MCP results have size limits,
  and a call that waits has timers of the CLI.

- First request of a conversation: the proxy flattens the history into one
  user message, as today, and starts the session with it. A request without
  tools runs flat.
- Tool call: the proxy returns the `tool_use` blocks to the caller and does
  not stop the CLI. The CLI asks the shim for each tool with `tools/call`.
- Next request with the tool results: the proxy stores the results in a
  result buffer of the session. Each `tools/call` gets its result from the
  buffer. The new output of the CLI is the response to that request.
- New user message after a finished turn: the proxy writes the message to
  stdin as a new user turn.
- Each other request shape takes the flat path (Part 4).
- Result size: the relay declares a high size limit on each tool. A result
  above the limit makes the request run flat.
- Timers: the proxy alone decides when a waiting call is too old. The CLI
  waits without its own limit.
- Compaction: when the CLI compacts its own history, the proxy ends the
  session after the turn.
- Response per request: the text and the `tool_use` blocks since the
  continuation. `stop_reason` is `tool_use` or `end_turn`.
- Streaming: synthetic SSE, as today with tools. Token deltas only if probe
  P4 passes.
- Failure handling per turn: 429 classification and usage logging use the
  rules of flat mode, cut to the current turn. An empty reply gets one
  corrective turn.
- The text for the model stays functional: the tools run at the client, and
  the session pauses until the result returns. The model sees no proxy
  mechanics.
- Switch: `PROXY_SESSION_MODE` is `live` (default) or `flat`.

```agent-notes
- Launch: the argv of Part 2. stdin stays open after the first user event.
- stdin, one JSON line per user turn:
  {"type":"user","message":{"role":"user","content":...},"parent_tool_use_id":null}
- stdout events in use: system/init (first event; model, tools, mcp_servers),
  system/compact_boundary (the CLI compacted its history), assistant (a
  content block of a model response with usage), user (tool results that the
  CLI records), stream_event (deltas; needs --include-partial-messages),
  result (ends a user turn; subtype success or error_*; usage,
  total_cost_usd), rate_limit_event (rate_limit_info), system/api_retry.
- Assistant events: the SDK docs describe one event per content block, and
  the events of one model response share a message id (agent-sdk/agent-loop
  L91-93). The granularity of the raw stream-json lines of the CLI is probe
  P8. The proxy groups the events by message id.
- Result buffer (design for any dispatch order): the proxy stores the tool
  results of a request by tool_use id. Each `tools/call` is matched to the
  first unmatched tool_use block, in block order, with the same name and
  arguments. A `tools/call` that arrives before its block event waits until
  that event arrives. A matched call gets its result from the buffer at
  once. This works for parallel dispatch and for dispatch one call at a
  time.
- Known limit: two identical calls (same name, same arguments) with
  different results can receive the other result if the CLI dispatches them
  in parallel. Probe P8 records the dispatch order.
- MCP tools/call carries name and arguments, not the tool_use id.
- Result content: tool_result.content (string or blocks) ->
  CallToolResult.content (text, image). Other block types (document) and
  text next to the tool results in the same user message are not a clean
  continuation -> flat path.
- MCP output limits of the CLI (mcp doc L1492-1520, verified 2026-12-16):
  - Default: 25,000 tokens (MAX_MCP_OUTPUT_TOKENS). A successful result
    above the limit is saved to a file, and the model gets the file path.
    The CLI runs with --tools "", so the model cannot open that file.
  - A successful text result longer than 50,000 characters is saved to a
    file, whatever its token count. MAX_MCP_OUTPUT_TOKENS does not change
    this threshold.
  - Error results (isError true): text longer than about 11,000 characters
    keeps only the first 5,000 and the last 5,000 characters.
  - Raise per tool: `_meta["anthropic/maxResultSizeChars"]` in the entry of
    the tool in tools/list, up to a hard ceiling of 500,000 characters.
    The value replaces MAX_MCP_OUTPUT_TOKENS for text content. Images stay
    under MAX_MCP_OUTPUT_TOKENS.
- Relay settings in v2 (agent proposal): every relay tool declares
  `_meta["anthropic/maxResultSizeChars"] = 500000` in tools/list. The live
  CLI runs with MAX_MCP_OUTPUT_TOKENS=100000 (images). The proxy delivers
  every tool result as a successful MCP result (isError false). An
  `is_error` tool_result becomes text with a first line that marks it as an
  error. Reason: the CLI truncates error results above about 11,000
  characters. Alternative: run the request flat when an error result is
  longer than 11,000 characters.
- Oversize (agent proposal): a text result above 500,000 characters, or an
  image result above the token limit, makes the proxy close the session and
  run the request flat (reason `oversize`). Flat mode carries the result in
  the user message, as today.
- Timers (mcp doc L503-509; env-vars L363): the idle limit of a stdio call
  is 30 minutes by default. When it fires, the CLI aborts the call with an
  error result in its own history and continues the turn without the
  result. The live CLI therefore runs with
  CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0 (no idle check) and
  CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS=0 (no background task). MCP_TOOL_TIMEOUT
  stays unset (about 28 hours).
- The proxy owns expiry: PROXY_SESSION_HELD_TTL, initial value 1800 seconds.
  When a call waits longer, the proxy closes the session. The next request
  runs flat. A caller can wait longer than that: a permission prompt in the
  client waits for a person.
- Compaction (agent-sdk/agent-loop L246): the CLI compacts its history when
  the conversation approaches the auto-compact window, and emits
  system/compact_boundary. The history of the caller does not change, so
  the content match still succeeds. v2 therefore ends the session after
  the current turn (reason `compacted`). The next request runs flat with
  the complete history of the caller.
- Idle compaction does not apply: it is on for interactive terminal, VS
  Code and desktop sessions only (settings-reference L2452-2464). No setting
  is needed.
- Empty reply in live mode (agent proposal): the empty turn is already in
  the history of the CLI. The proxy sends one corrective user turn ("Your
  last reply was empty. Answer again."). If the reply is empty again, the
  proxy closes the session and retries the request once in flat mode.
- Stop signals: SIGTERM -> exit code 143, the turn stays unfinished. SIGINT
  ends the turn (headless doc, "Stop a run with SIGTERM").
- Cache facts: main conversation TTL is one hour on a subscription within
  plan usage, and five minutes on usage credits. A model switch, a change of
  the tool definitions and compaction invalidate the conversation layer.
- Probes P1 to P8: `research/cli-live-session-notes.md`, section 9.
```

## Part 4 — Session identity, lifecycle and fallback

A session belongs to one credential and one conversation, and it pins the
model, the system prompt and the tool definitions at start. A change of one
of them invalidates the cache and changes the state of the CLI. The registry
lives in the memory of the proxy. A lost session costs one cache rebuild and
never a wrong answer: each request carries the complete conversation, so the
flat path always works.

- Key: credential and conversation id (Part 6).
- Clean continuation: the tool results of the expected calls, or a new user
  message after a finished turn.
- Pins at start: credential, model, system prompt, tool definitions.
- Two wait states: results expected; idle after a finished turn.
- Limits: TTL for expected results, idle TTL, maximum age, global cap, cap
  per credential.
- Eviction: idle sessions first, least recently used. Sessions that expect
  results only at maximum age or at the memory hard line.
- Repeated request from a gateway retry: the request gets the response of
  the running turn, or the stored last response.
- Caller gone: when the last attached request ends during a turn, the proxy
  ends the turn and closes the session.
- Fallback to flat on: a mismatch, a dead process, a timeout, a cap, the
  memory line, an unknown request shape, an oversize result, a compaction,
  an aborted turn. The log names the reason.

```agent-notes
- States of a Session: Starting, Turning (CLI works, no call waits),
  AwaitingResults (n results expected), Idle (turn ended, waits for stdin),
  Closing.
- Clean continuation (a): the last messages of the request are tool_result
  blocks for the expected tool_use ids, in any order, all of them. Each
  block holds a string, or text and image content. Clean continuation (b):
  one or more new user messages after the last message that the session
  relayed, with the session Idle. All other request shapes -> flat path for
  that request (reason `shape`).
- Initial values, all configurable: PROXY_SESSION_MODE live,
  PROXY_SESSION_IDLE_TTL 600 seconds, PROXY_SESSION_HELD_TTL 1800 seconds,
  PROXY_SESSION_MAX_AGE 21600 seconds, PROXY_SESSION_MAX_GLOBAL 8,
  PROXY_SESSION_MAX_PER_CREDENTIAL 4.
- Requests without `tools` run flat (agent proposal). Reason: title,
  summary and compaction requests of a client are one-shot. A live session
  for each one holds memory and a slot for the idle TTL.
- Gateway retries: router_settings.num_retries is 2, timeout is 600 seconds
  (piglet/ai/litellm/config.yaml L347-348). The session stores the hash of
  its last continuation and the response to it. A request with the same
  continuation gets that response: while the turn runs, the request attaches
  to the turn; after the turn, it gets the stored response.
- Caller gone (agent proposal): axum drops the request future when the
  client disconnects. When no request is attached to a running turn, the
  proxy sends SIGINT to the CLI (the turn ends) and closes the session
  (reason `aborted`). The turn has output that the caller never received,
  so the history of the CLI no longer matches the caller. The next request
  runs flat.
- Per-turn classification: stderr and the stdout tail are cut to the current
  turn before the failure classifier reads them. In a long-lived process
  they grow across turns.
- Process death, timeout, cap or memory line: the request runs in flat mode.
  The next request can start a new live session.
- Container restart (each deploy): the registry is empty. The first requests
  run flat. New live sessions start from the next request.
- Gateway fallback: a 429 or a 5xx moves the next turn to another
  deployment. The session idles, and the idle TTL reaps it.
- Gateway response cache (piglet/ai/litellm/config.yaml L391-398:
  `litellm_settings.cache: true`, Redis): an identical request can get a
  cached response without a call to the proxy. The conversation then holds
  an assistant message that the proxy did not relay. The next request does
  not match and runs flat. Not verified: whether the cache covers
  anthropic_messages requests.
- Compaction on the caller side: the history changes, the match fails, the
  request runs flat, and a new live session starts from the compacted
  history.
- Fallback reasons in the log: mismatch, dead, timeout, cap, memory, shape,
  oversize, compacted, aborted, held_ttl.
```

## Part 5 — Capacity and admission control

Each live session is one more CLI process in the container, so the proxy
must keep the sum of all sessions below the memory limit. A container limit
alone is not sufficient: at the limit the kernel stops the largest process,
and that can be the proxy itself. The proxy therefore reads the cgroup
counters of its container, declines a live session before the limit, and
makes each CLI the first victim at the limit. One user uses the proxy today,
so the numbers are initial values.

- Add a memory limit of 4 GiB to the compose file (Decisions, question 10).
- Read the anonymous memory of the container before each new live session
  and at each eviction run.
- Soft line at 75% of the limit: evict idle sessions. Serve flat if the
  usage stays above the line.
- Hard line at 85% of the limit: no new live session.
- Reserve per session: two times the measured memory of one live CLI (probe
  P5).
- Each CLI process starts with a higher OOM score than the proxy.
- 503 with `retry-after` only when a flat run cannot start.
- Keep the caps of Part 4 as the predictable layer. The memory line is the
  adaptive layer.

```agent-notes
- Files in the container (seen 2026-12-16; Docker, cgroup v2, `--memory
  256m`): /sys/fs/cgroup/memory.current, memory.max, memory.high,
  memory.min, memory.peak, memory.stat, memory.events. memory.max holds the
  byte limit, or the text `max` without a limit. memory.events counts low,
  high, max, oom, oom_kill, oom_group_kill.
- What to read (agent proposal): memory.current includes the page cache of
  the container, so the line fires early on file reads. Read `anon` in
  memory.stat, or memory.current minus `inactive_file`. `anon` is the
  memory of the processes.
- No compose file of the proxy, of the Rust PoC or of LiteLLM sets a memory
  limit today (grep on 2026-12-16). v2 adds 4 GiB (Decisions, question 10).
  Compose form: `mem_limit: 4g`, or `deploy.resources.limits.memory: 4G`.
  Verify with `docker compose config` and `docker inspect --format
  '{{.HostConfig.Memory}}'` (expected 4294967296).
- Admission rule for a new live session:
  anon + reserve > 0.75 x max -> evict Idle sessions (LRU) and read again.
  Still above -> serve the request in flat mode.
  anon > 0.85 x max -> no new live session.
- OOM score (agent proposal): the proxy starts each CLI with
  oom_score_adj 500 (write the value in the child before exec). At the
  limit the kernel then stops a CLI before the proxy. A process can raise
  its own value; it cannot lower it without a privilege.
- The gateway sends one subscription token for both claude deployments
  (piglet/ai/litellm/config.yaml L51, L73). A cap per credential alone does
  not bound the concurrency today. The global cap and the memory line do.
- piglet has 32 GB of memory (author, 2026-12-16). The limit of 4 GiB is one
  eighth of it. With 4 GiB = 4096 MiB: soft line 3072 MiB, hard line 3482 MiB.
  The author set the value to see how it goes; it is a starting point, and
  probe P5 can lead to a change.
- Optional and not verified: `memory.high` a little below `memory.max` makes
  the kernel reclaim before it stops a process. Compose has no documented
  key for `memory.high`; `mem_reservation` is a different knob. The plan
  verifies how to set it, or leaves it out.
```

## Part 6 — Conversation id from the client

The proxy needs a stable name for a conversation. The base mechanism works
for every client: the proxy matches the history of the request against the
transcript of a session, and each request carries the complete
conversation. A session header is an optional accelerator for clients that
send one: it makes the key exact, and LiteLLM then groups its logs by
conversation. The header reaches the proxy only through the gateway
forwarding setting, and that setting sends every `x-` header of a client,
so the proxy treats a header as a hint and never logs it.

- Base for every client: content match. The history of the request starts
  with the transcript that the session relayed.
- Optional accelerator: a session header from any client. Accepted names:
  `x-litellm-session-id`, `x-session-id`, and any `x-<vendor>-session-id`.
- Rule: the header selects a session; the transcript check confirms the
  continuation. A header alone never continues a session.
- Gateway: `model_group_settings.forward_client_headers_to_llm_api` with the
  two claude model groups. The setting is client-agnostic.
- Credential rule: the Bearer token wins over `x-api-key`. A client's
  `x-api-key` reaches the proxy through the forwarding.
- OpenCode plugin: not part of the plan (Decisions, question 11). The README
  shows it as an example for the author's own client.
- Scope: the proxy reads the header from the first day. The gateway setting
  is one step of the plan.
- Side benefit: the LiteLLM logs group the requests of one conversation.

```agent-notes
- OpenCode hook (opencode docs, build/plugins/server, L1515-1533):
  await ctx.session.hook("http.request", (event) => {
    event.request.headers.set("x-litellm-session-id", event.sessionID)
  })
  event.kind is "primary", "compaction", "title" or "generate". Stamp only
  kind === "primary".
- Plugin location (opencode docs, build/plugins, L27 and L71):
  `.opencode/plugins/<name>/index.ts` loads automatically. A directory in
  another location goes into `plugins` in opencode.json(c).
- LiteLLM (source, litellm/proxy/litellm_pre_call_utils.py L2029-2047,
  L2119-2176, L2210): forwarding sends every client header with a name that
  starts with `x-` (not `x-stainless*`), and `anthropic-beta*`, to the
  provider. `x-litellm-api-key` is never forwarded. Switch:
  `general_settings.forward_client_headers_to_llm_api: true` for all
  models, or top-level `model_group_settings:
  forward_client_headers_to_llm_api: [<model group patterns>]` with aliases
  and wildcards. The list holds MODEL GROUP NAMES, not header names.
- Gateway config for this idea:
  model_group_settings:
    forward_client_headers_to_llm_api:
      - claude-sonnet-5-5
      - claude-opus-5-5
  These two groups are the only deployments that route to the proxy
  (piglet/ai/litellm/config.yaml L37-78). The key is not in the file today.
  The change needs a LiteLLM redeploy: a change of the config file alone
  takes effect only after a redeploy.
- README example, not a plan step: the OpenCode hook above, registered as a
  plugin on the machine of a client that wants exact keys.
- Session grouping in LiteLLM (source get_chain_id_from_headers,
  L1236-1264), in order: `x-litellm-trace-id`; `x-litellm-session-id`; any
  `x-<vendor>-session-id`; the unprefixed `session-id` / `thread-id` of
  Codex, for Codex callers only; `x-session-id`.
- Content match: compare role, content and tool_use ids in normalized form.
  The longest match wins. Two sessions with the same prefix: the most
  recently used session wins.
- Header value rule from the same source: letters, digits, hyphen and
  underscore, at least 8 characters.
- Security rule: a client-supplied header narrows the lookup to one
  candidate session. The proxy then verifies the transcript match and the
  pins (credential, model, system prompt, tools). A request with a foreign
  session id never continues that session.
- The proxy ignores unknown headers and logs none of them.
```

## Part 7 — Rust implementation shape

v2 is one new Rust crate that builds one binary: the HTTP server and the
relay shim as a subcommand. Flat mode and live mode share one session type:
a flat request is a session that closes after one turn. This gives one code
path for the process start, the environment, the event parsing and the
failure classification. The Rust PoC shows that this stack works in the
container; v2 does not copy its code.

- Stack: axum, tokio, serde. Dependencies are locked with `Cargo.lock`.
- One `Session` type: flat is one turn, live is many turns.
- Modules by concern (agent notes).
- Relay: all MCP logic is in the proxy process. Each session owns one
  socket, and its shim is a thin pipe.
- Tests: the behavior spec as unit tests, a stub CLI for integration tests,
  and the probes against the real CLI.
- Learning goal: the README and the plan explain the Rust concepts where the
  code uses them.

```agent-notes
- Stack (Cargo.toml of the PoC): edition 2024, axum 0.8, tokio (full
  features), serde, serde_json (preserve_order), sha2, hex, uuid. Build with
  `cargo build --release --locked`. Commit Cargo.lock. This is the
  equivalent of the uv lockfile of the Python proxy.
- Proposed modules: main.rs (startup, router, graceful shutdown), config.rs,
  error.rs (ApiError -> Anthropic error bodies), auth.rs, credentials.rs
  (credential registry, quota tracker, state directories), anthropic.rs
  (request and response types, synthetic SSE), transcript.rs (messages ->
  first user turn), cli.rs (process start, environment, event reader, turn
  driver), session.rs (Session type, registry, admission), relay.rs (MCP
  logic and the `relay` subcommand), routes.rs (handlers).
- Shim channel: one Unix domain socket per session. Path:
  `<STATE_DIR>/creds/<key>/run/<session-id>.sock`, removed when the session
  closes. One socket per credential does not work: up to 4 sessions share a
  credential, and the proxy could not tell which session a shim serves.
  The path must stay below 108 bytes, the limit of the kernel for a Unix
  socket path. The subcommand `relay <socket-path>` pipes JSON-RPC lines
  between the stdio of the CLI and the socket. Framing: newline-delimited
  JSON-RPC 2.0, proven in production since 2026-12-10 (mcp_relay.py).
  The proxy writes each answer as a JSON-RPC response with the id of the
  `tools/call` request.
- Alternative: an HTTP MCP endpoint in the proxy, with no shim process. The
  CLI behavior with that transport is not verified, so it is not for v2.0.
- Tests: (1) unit tests that port the 22 remaining tests of test_proxy.py
  (38 today; Decisions, questions 7 and 9 removed 16). (2) A stub CLI (a
  script that speaks stream-json and MCP over stdio) for integration tests:
  flat mode, live session over three turns, parallel and sequential tool
  dispatch, identical calls, each fallback reason, oversize results, the
  corrective turn, caller gone, and the 429 contract. The stub pattern
  exists in both code bases (test_relay_capture_kills_stub,
  claude::relay_capture_kills_stub_cli). (3) The probes of Part 11 against
  the real CLI.
- kill_on_drop (as in the PoC): a dropped request future stops its flat
  CLI. A live session belongs to the registry, not to one request; Part 4
  says what happens when the caller goes away.
- Learning material: ownership and borrowing (Session owns the child
  process), async and channels (turn driver, result buffer), the actor-like
  session loop.
```

## Part 8 — Container and deployment

v2 replaces the content of the service directory. The container keeps the
service name, port 3456 and the state volume, so the gateway config does not
change. The image runs the binary in worker mode of the base image that
production uses today. Dokploy deploys the directory on each push to `main`
that touches it.

- Base image in worker mode; the binary binds `0.0.0.0:3456`.
- Same volume name and same layout below it.
- CLI from the signed apt repository, with the fingerprint check.
- Add the memory limit of 4 GiB (Decisions, question 10).
- Watch path: a push that touches the service directory redeploys the
  service. The `ideas/` directory is inside it.
- Work location: the existing directory moves away. v2 is built in a new
  directory with the same name (Decisions, question 12).
- At the end, the moved directory and the `-rust` directory are deleted.
- No commit during the build. The author commits and pushes when v2 is done.
- Rollback: a revert commit on `main`, then a redeploy.
- Agent proposal: pin the CLI version in the Dockerfile. A rebuild then
  keeps the CLI that the tests and the probes saw.

```agent-notes
- Work location (Decisions, question 12): rename the existing directory
  (agent proposal for the name: `claude-subscription-proxy-python`), then
  create a new `piglet/ai/claude-subscription-proxy/` and build v2 there.
  Move the `ideas/` directory into the new directory first, so that the idea
  and the plan live with the product. Nothing is committed until v2 is done.
  The final push carries the new service directory and the deletion of the
  Python files. The moved directory and the `-rust` directory are gone
  before the push.
- Consequence: from the move until the push, the working tree holds the
  replaced service directory. A commit of other work must leave this path
  out (add by path, not with `git add -A`). A push of this path before v2
  is complete deploys a half-built v2.
- The PoC directory stays untracked until the end (author's decision), as
  it was on 2026-12-11. It exists only on the dev machine.
- Rollback: a deploy is a fresh clone of the HEAD of `main`
  (piglet/README.md L54-56). "Redeploy the previous commit" is therefore:
  `git revert` the push on `main`, push, and the service redeploys.
- Service directory: piglet/ai/claude-subscription-proxy/. Dokploy deploys
  branch main, Compose Path
  ./piglet/ai/claude-subscription-proxy/docker-compose.yml (recipe in
  piglet/README.md L34-72).
- Image (agent proposal): base neunerlei/python-nginx:3.15, the base of the
  Python service, in worker mode. PYTHON_WORKER_COMMAND=/usr/local/bin/
  claude-subscription-proxy, PROXY_HOST=0.0.0.0, PROXY_PORT=3456. Worker
  mode: "`<RUNTIME>_WORKER_COMMAND` set -> `worker`: web server disabled,
  Supervisor runs your command" (skill neunerlei-docker-images, SKILL.md
  L38-41). The builder stage must match the glibc of the base image (PoC:
  rust:1-slim-trixie for neunerlei/nginx:1.29); verify the Debian version
  of the base tag.
- Alternative: neunerlei/nginx in proxy mode on port 80, the choice of the
  PoC. Then the gateway must change two api_base lines
  (piglet/ai/litellm/config.yaml L50, L72).
- CLI install: Anthropic's signed apt repository, stable channel, signing
  key fingerprint 31DDDE24DDFAB679F42D7BD2BAA929FF1A7ECACE. The container
  runs CLI 2.1.326 or later (memory bank). The dev machine runs 2.1.278.
- Volume: claude_proxy_config (name litellm_claude_proxy_config) at
  /claude-config. Layout stays: proxy-state/creds/<key>/home/ and
  proxy-state/creds/<key>/quota.json. New: proxy-state/creds/<key>/run/
  for the session sockets.
- Keep from docker-compose.yml: restart unless-stopped, stop_grace_period
  90s, networks ai-net and default, no host port, healthcheck on /health.
- Deploy: fresh clone, then `docker compose up -d --build --remove-orphans`
  with `--force-recreate` (Advanced -> Command override, set for this
  service). Each deploy recreates the container.
- Watch path: "pushes that touch that path redeploy the service
  automatically" (piglet/README.md L47-48). The exact pattern is in the
  Dokploy UI and is not readable from the repository. Dokploy's docs give
  the directory pattern as `src/*`. Check the pattern in the UI before the
  first push that includes this directory. Under Decisions, question 12,
  nothing is pushed before v2 is complete.
- Secrets: none in the directory. The token lives in ../litellm/.env and
  arrives with each request.
```

## Part 9 — Observability

The acceptance test and the operation of v2 need facts per turn and per
session. The proxy writes one line per turn and one line per session event.
The lines carry the token counts that the CLI reports in the assistant
events of the turn.

- Turn line: mode, session, turn number, tokens in, tokens out, cache read,
  cache write.
- Session lines: open, continue, fall back, evict, lost. Each names a
  reason.
- Memory line when a request reaches the soft line or the hard line.
- `/health` shows the mode and the counts of live sessions and of sessions
  that expect results. `/quota` keeps its shape.

```agent-notes
- Usage per turn line: the sum of the `usage` objects of the assistant
  events since the continuation of the request.
- Turn line: `turn ok mode=<flat|live> sess=<id8 or -> turn=<n> in=<i>
  out=<o> cache_r=<r> cache_w=<w> dur=<s>`. id8 = the first 8 characters of
  the session id; flat mode has none.
- Session lines: `session open sess=<id8> cred=<key>`,
  `session continue sess=<id8> kind=<tool_results|user>`,
  `session fall back sess=<id8 or -> reason=<mismatch|dead|timeout|cap|
  memory|shape|oversize|compacted|aborted|held_ttl>`,
  `session evict sess=<id8> reason=<ttl|max_age|cap|memory>`,
  `session lost sess=<id8> reason=<exit <code>|signal|compacted|aborted|
  held_ttl>`.
- Memory line: `memory anon=<MiB> current=<MiB> max=<MiB> sessions=<n>
  action=<evict|flat|reject>`.
- /quota: {"credentials":{"<key>":snapshot,...}} as today.
- Usage fields: cache_read_input_tokens and cache_creation_input_tokens are
  reliable. The acceptance test reads cache_r and cache_w.
- No log line contains a forwarded header.
```

## Part 10 — Documentation and the learning goal

The README of v2 is a new document for a new product. Its first reader is
the author, who knows the gateway and the job of the proxy and is new to
Rust (Decisions, questions 4 and 5). The plan and the code comments have the
same goal: they explain the Rust concepts at the place where the code uses
them.

- README: what v2 is, how it works (flat and live), the configuration, and
  the operation (logs, variables, rollback).
- Beginner part of the README: the Rust concepts that the code uses.
- Plan: each step names the Rust concept that it introduces.
- `piglet/README.md`: the service row stays as it is.

```agent-notes
- README parts: purpose; the two modes with one diagram each; endpoints and
  authentication; configuration table (all PROXY_* variables with defaults);
  operation: log lines, how to switch to flat, how to read the cache numbers;
  rollback; the OpenCode plugin example (Part 6); Rust concepts (ownership,
  async/await, channels, the session loop) with a pointer to the file that
  uses each.
- The PoC README (claude-subscription-proxy-rust/README.md, 178 lines) shows
  the tone: it explains the compilation model and cargo next to the code.
  v2 writes its own text; it does not copy that file.
- Document status honestly in the README: v2.0, one user, live sessions
  behind PROXY_SESSION_MODE.
```

## Part 11 — Risks and probes

The design rests on facts from the documentation of the CLI. Some facts need
a run against the real CLI before the plan relies on them. Each probe is
small. The plan schedules the probes first.

| Risk | Probe or action | If it fails |
|---|---|---|
| Streaming input does not serve several turns in one process | P1 | v2 ships flat parity only; live sessions return to design |
| The cache does not read the previous prefix in a live session | P2 | Same as P1 |
| A CLI upgrade changes the permission gate of relayed calls | P3, then after each image rebuild: tests and probes | Add `--allowedTools` for the relay server |
| Token deltas are not available in streaming input | P4 | Buffered output per assistant message, as today with tools |
| The memory of one live CLI is higher than expected | P5 on piglet | Raise the reserve; lower the caps |
| `--bare` does not authenticate with the OAuth token | P6 | Stay without `--bare` |
| A tool result is above the size that the CLI keeps | P7 | Fall back to flat for that request (reason `oversize`) |
| The CLI dispatches tool calls in an order or a shape that the buffer does not cover | P8 | The plan adjusts the buffer rule; flat mode is not affected |
| The CLI compacts its own history | Event `system/compact_boundary` (Part 3) | The session ends after the turn; the next request runs flat |
| A caller goes away during a turn | SIGINT and close (Part 4) | The next request runs flat |
| A newer CLI version changes its events | Pin the CLI version (Part 8) | Rebuild only with a new probe run |
| The gateway answers a repeated request from its response cache | None | The conversation runs flat on its next request |
| A call waits longer than PROXY_SESSION_HELD_TTL | The proxy closes the session | The next request runs flat |
| Today's proxy may lose the second call of a turn | P8 also checks the flat path | Fix in v2; note for the Python proxy |

```agent-notes
- P1: stdin stays open, two user messages, one process. Done when two
  `result` events arrive and the process is alive between them.
- P2: cache in a live multi-step session. Done when the per-step criterion
  of Part 1 holds from step 2 on. Calibrates the tolerance.
- P3: permission gate for relayed calls in a -p run. Observed: the calls
  reach the shim in production without any permission flag. Done when the
  rule is named in the notes.
- P4: `stream_event` deltas in streaming input.
- P5: RSS of one live CLI at idle and during a turn, measured on piglet.
- P6: `--bare` with CLAUDE_CODE_OAUTH_TOKEN.
- P7: a text result of 60,000 characters, one of 600,000 characters, and an
  error result of 40,000 characters, each through a live session. Done when
  the model receives the first two intact and the third takes the documented
  path (error as marked text, or flat).
- P8: one model response with two tool calls, and one with two identical
  calls (same name, same arguments). Record: one assistant event per content
  block or one per response; the order of the `tools/call` requests; and
  whether the CLI dispatches them in parallel or one at a time. Also run the
  same response through the flat path and count the tool_use blocks that
  reach the caller.
- Side finding for today's Python proxy (not verified): the proxy stops the
  CLI at the first assistant event that holds a relay call (proxy.py
  L1123-1137). If the CLI emits one event per content block, a second tool
  call of the same response does not reach the caller.
- The probes need a CLI with a working credential: on piglet in the proxy
  container, or on the dev machine with the author's login. They consume a
  small amount of the subscription allowance; the author runs them or allows
  the agent to run them.
```

## Decisions

| Question | Decision | Date |
|---|---|---|
| 1. What hurts today (primary problem) | **Token waste.** Flat mode re-writes the whole conversation to cache on every request and reads back only the fixed `[system+tools]` layer. v2 must fix this. The Rust rewrite is the means, not the goal. Learning Rust is an explicit secondary requirement: the plan explains as it goes, and it does not delay the production staging for the learning goal. | 2026-12-16 |
| 2. Artifacts of the brief | **No further written material.** The brief is the code of both proxy directories, the gateway config in the repo, the measured cache law in the memory bank, and the official Claude Code, LiteLLM and OpenCode docs. The colleague's review of 2026-12-15 is not an input. A requirement from it enters the idea only when the author names it. | 2026-12-16 |
| 3a. Cutover point | **One push, no ceremony.** v2 is built complete, with flat mode and live sessions. The author then pushes it live in one step. There is no staged rollout, no side-by-side validation and no flag-flip procedure. Rollback is a revert commit and a redeploy. | 2026-12-16 |
| 3b. Rollout risk | **One user today.** Only the author uses the proxy at present, so only the author is affected by the switch. | 2026-12-16 |
| 3c. Build style | **New product, greenfield.** The implementation is designed as if nothing existed. The Python proxy and the Rust PoC are references for behavior, not a base to modify. | 2026-12-16 |
| 4. Audience and maintainers | **The author and the agent.** The README is written for a developer who knows the gateway and the proxy's job and is new to Rust. The idea and plan documents are written so that an agent in a fresh session can implement without this conversation. The colleague can read everything and has no duty to maintain the code. | 2026-12-16 |
| 5. Participation | **The agent writes the code. The author reviews and pushes.** The learning goal is served by explanations in the plan, the code comments and the README, not by parts the author writes. (Agent reading, offered for veto with question 4, not vetoed.) | 2026-12-16 |
| 6. Multi-user scope | **"One user today" is a fact about the blast radius, not a scope cut.** Isolation by credential stays in the design, because the credential is already part of the session key. Capacity tuning for many users is not a rollout gate. (Agent reading, offered for veto with question 4, not vetoed.) | 2026-12-16 |
| 7. Tag protocol | **Dropped.** v2 has the native relay as its only tool path. `PROXY_TOOL_MODE` does not exist in v2. Flat mode is the fallback of live mode. | 2026-12-16 |
| 8. API key credential | **Subscription tokens only.** v2 accepts `sk-ant-oat*` and rejects every other credential with a 401. Reason (author): a metered key does not need the CLI; LiteLLM can send such keys directly to Anthropic. | 2026-12-16 |
| 9. Confabulation guard | **Dropped.** It was built for the tag protocol. The empty-reply retry stays. The rule "never narrate a result you did not receive" stays in the tool instructions and in the reviewer agent prompt. | 2026-12-16 |
| 10. Memory limit of the container | **4 GiB.** piglet has 32 GB of memory. The author set the value to see how it goes; it is a starting point. The admission control takes its lines from it: soft line 3072 MiB, hard line 3482 MiB. | 2026-12-16 |
| 11. Conversation id plumbing | **Client-agnostic.** Content match is the base for every client. The proxy accepts a generic session header (`x-litellm-session-id`, `x-session-id`, any `x-<vendor>-session-id`). The plan includes the gateway forwarding setting. The OpenCode plugin is not part of the plan; the README shows it as an example. Reason (author): not everyone uses OpenCode. | 2026-12-16 |
| 12. Work location and the `-rust` directory | **Build in place, without commits.** The existing service directory moves away. v2 is built in a new directory with the same name, `piglet/ai/claude-subscription-proxy/`. When v2 is done, the moved directory and `claude-subscription-proxy-rust/` are deleted. Nothing is committed during the build. The author commits and pushes when v2 is done. | 2026-12-16 |

## Open questions

All twelve questions are decided (see Decisions). These points are open;
they are not decisions of the author:

- The probes P1 to P8 (Part 11). They need a run against the real CLI. The
  plan schedules them first.
- Items marked "not verified" in the agent notes: the Dokploy watch path
  pattern, the way to set `memory.high`, the Debian version of the base
  image tag, the rule that lets relayed tool calls pass the permission gate
  of the CLI (probe P3), and the scope of the gateway response cache.

## Agent proposals

These proposals are part of the idea since 2026-12-16. The author let all
of them stand in the finalization round. A proposal can still be changed
when a probe or the plan shows a better way.

| Proposal | Where |
|---|---|
| Acceptance test: 10 steps; per step, the content that the previous step wrote is read (tolerance 1,000 tokens); aggregate read share of steps 2 to 10 at least 0.75; control run in flat mode, same task, same day | Part 1 |
| Requests without `tools` run flat | Part 3 |
| Result buffer by tool_use id; each `tools/call` is matched to a tool_use block in block order by name and arguments | Part 3 |
| Relay tools declare `anthropic/maxResultSizeChars` 500000; live CLI with MAX_MCP_OUTPUT_TOKENS 100000; error results travel as marked text; oversize results run flat | Part 3 |
| Live CLI with CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0 and CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS=0; the proxy owns expiry | Part 3 |
| PROXY_SESSION_MODE default `live`; idle TTL 600 s; held TTL 1800 s; maximum age 21600 s; global cap 8; cap per credential 4 | Part 4 |
| Stored last response per session for a repeated continuation; SIGINT and close when the caller goes away | Part 4 |
| An empty reply gets one corrective turn, then one retry in flat mode | Part 3 |
| Compaction of the CLI ends the session after the turn | Part 3 |
| Admission lines: soft line 75%, hard line 85% of the limit, on the anonymous memory; reserve per session = two times the measured memory of one live CLI; OOM score 500 for each CLI | Part 5 |
| Accepted header names; the header selects, the transcript check confirms; Bearer token wins over `x-api-key`; no forwarded header in a log | Part 6 |
| Module layout of the crate | Part 7 |
| Shim channel: one Unix socket per session; the shim is a thin pipe; all MCP logic is in the proxy process | Part 7 |
| Base image `neunerlei/python-nginx:3.15` in worker mode; the binary binds `0.0.0.0:3456` | Part 8 |
| Pin the CLI version in the Dockerfile | Part 8 |
| Name of the moved directory: `claude-subscription-proxy-python`; `ideas/` moves into the new directory first | Part 8 |
| Log line formats | Part 9 |
| List and order of the probes | Part 11 |

## Sources

| Reference | Use |
|---|---|
| `ideas/v2-rust-live-sessions/research/cli-live-session-notes.md` | Evidence trail: CLI flags, cache facts, MCP time limits and output limits, deployment facts, probes |
| `ideas/v2-rust-live-sessions/agent-notes.md` | Process state and question queue |
| `piglet/ai/claude-subscription-proxy/` (`proxy.py`, `mcp_relay.py`, `test_proxy.py`, `README.md`, `docker-compose.yml`) | Behavior spec of today's proxy. In git history at commit `0588904`. After the move of Decisions, question 12, the working copy has the name `claude-subscription-proxy-python/` |
| `piglet/ai/claude-subscription-proxy-rust/` (`src/`, `Cargo.toml`, `README.md`, `Dockerfile`) | Reference for the Rust stack and the container pattern |
| `piglet/ai/litellm/config.yaml` | Gateway deployments, router settings, response cache |
| `piglet/README.md` L34-75 | Dokploy deployment recipe |
| Claude Code docs, doc-lib `claude-code`: `headless`, `prompt-caching`, `agent-sdk/streaming-vs-single-mode`, `agent-sdk/agent-loop`, `mcp` (L494-540, L1484-1520), `env-vars`, `settings-reference` (L2452-2464), `cli-reference` | CLI behavior, cache, limits on MCP calls, MCP output limits, compaction |
| LiteLLM docs and source, doc-lib `litellm`: `litellm/proxy/litellm_pre_call_utils.py` | Header forwarding, session grouping |
| OpenCode docs, doc-lib `opencode`: `build/plugins`, `build/plugins/server` | Plugin hook for the session header |
| Skill `neunerlei-docker-images` (`SKILL.md`, `references/`) | Container modes of the base images |
| Hindsight memory: measured cache law of 2026-12-15; decision "tools run at the caller" of 2026-12-10 | Problem statement and constraint |
