# 4.3. Live sessions

## Contract

A live session is one CLI process that serves a conversation. The proxy starts
the process with the flags of flat mode and keeps stdin open. The CLI reads
one user turn per line, reports each CLI turn with a `result` event, and holds
the native multi-turn history. On a normal turn the prefix of each API request
is the complete previous request. Anthropic reads that prefix from the cache.

- A live session serves every request with tools. v2 has no mode switch (D34): a request
  without tools, and a request that cannot start or continue a session, runs in flat mode.
- Each request carries the complete conversation. The flat path is therefore always possible.
- Nothing executes a tool in the container. The shim is a pipe.
- The text that the model sees stays functional. It names no proxy mechanics.

Source: Part 3 of `IDEA.md`. Examples of every message of the relay channel:
[04-03-relay.example.md](04-03-relay.example.md).

Terms. A **CLI turn** starts with a user line on stdin and ends with the next
`result` event. A **model response** is the content of one API response of the
CLI: the `assistant` events with one `message.id`. A **relay call** is a
`tool_use` block with a name that starts with `mcp__relay__`.

## Flow of a live request

1. The proxy runs the checks and the normalization of flat mode. See
   [04-02-behavior-parity.md](04-02-behavior-parity.md).
2. The proxy hashes the request messages and the pins. It selects a candidate
   session. See [04-04-session-lifecycle.md](04-04-session-lifecycle.md).
3. Without a candidate, the proxy starts a new session or serves the request
   in flat mode.
4. With a candidate, the proxy classifies the continuation. A stale
   continuation makes the request a fresh start, or a flat run.
5. The proxy sends the continuation to the session loop of the session. The
   request handler waits for the outcome.
6. The outcome is a response, a fallback to flat mode, or a failure.

| Request | Path |
|---|---|
| The request has no `tools` | Flat, without a session line. Reason: the title, summary and compaction requests of a client are one-shot. A live session for each one holds memory and a slot for the idle time. |
| The request has `tools` and no session matches | A new live session, or flat when admission refuses. |
| The request has `tools` and a session matches | The session continues. |

## The first request of a conversation

1. The proxy renders the history into one user message, as in flat mode.
2. The proxy binds the socket of the session. Then it starts the CLI with the
   relay server in `--mcp-config`.
3. The proxy writes the user message as the first line on stdin. The proxy
   does not close stdin.
4. The proxy checks `system/init`. See below.
5. The proxy waits for the end of the first model response.
6. The model response has relay calls: the proxy returns the response. The
   session waits for the results. The model response has no relay call: the
   proxy waits for the `result` event and returns the response. The session is
   then idle.

The transcript of the session starts with the messages of this request, one
hash per message.

## Continuation with tool results

1. The request holds the `tool_result` blocks for the expected relay calls.
   See [04-04-session-lifecycle.md](04-04-session-lifecycle.md) for the rule.
2. The proxy converts each block to MCP content and checks the size.
3. The proxy stores each result in the result buffer, under the `tool_use` id.
4. The CLI asks the shim for each relay call with `tools/call`. Each held call
   gets its result from the buffer.
5. The CLI continues its CLI turn: it sends the tool results to the API and
   writes the next model response.
6. The proxy returns the next model response as the response of the request.

The tool results do not go over stdin. They travel as MCP results.

## Continuation with a new user message

1. The session is idle. The last CLI turn ended.
2. The request holds one or more new user messages after the transcript of the
   session.
3. The proxy joins the content blocks of the new user messages into one user
   turn and writes it as one line on stdin.
4. The proxy returns the next model response as the response of the request.

Reason for one line: the Messages API combines consecutive user turns into
one turn. A separate CLI turn per message would produce a response that the
caller never sees.

## The relay channel

### Socket and shim

| Rule | Detail |
|---|---|
| Socket path | `<STATE_DIR>/creds/<key>/run/<session-id>.sock`. One socket per session. |
| Session id | 32 hex characters, from a UUID v4 without hyphens. |
| Path length | The path may use at most 107 bytes. The buffer of the kernel has 108 bytes and includes the final NUL. The proxy checks the longest possible path at start. When the path below the state directory is too long, the sockets go to a short directory: the temp directory of the system, then `claude-subscription-proxy-<key>/run/`. The proxy logs one warning line. Live sessions stay on. Reason (decision of 2026-12-17, amends D11): a flat run with tools needs a socket too. Flat mode must stay possible. |
| The short directory | The proxy creates it with the mode `0700`, sets that mode on a directory of the same owner that exists (the parent and the `run` directory), and checks that it owns it before it binds a socket. The temp directory is shared with the other users of the host. When the directory has another owner, or the bind fails, the proxy answers 502 and writes one `ERROR` line. |
| Stale sockets | At start, the proxy removes every stale `*.sock` file below `creds/*/run/` and below the short directory of every credential that uses it. |
| Bind | The proxy binds the socket before it starts the CLI. It removes the file when the session closes. |
| End of the run | A guard value owns the accept task, the listener and the path of the socket of a run. The `Drop` of the guard aborts the task and removes the file. Reason (phase review of 2026-12-17): a request that the caller cancels dropped its future, and the task, the listener and the file stayed. |
| Shim | The subcommand `relay <socket-path>` of the proxy binary. It pipes JSON-RPC lines between the stdio of the CLI and the socket. |
| Shim exit code | 0 when stdin ends or when the socket closes. 1 with a line on stderr when the socket cannot be connected (`relay: cannot connect <path>: <error>`), or when `poll` fails with another error than `EINTR` (`relay: poll failed: <error>`). 2 for a wrong use of the subcommand. |
| Shim exit conditions | The shim ends at whichever end comes first: the end of stdin (the CLI died) or the end of the socket (the proxy ended the run or the session). The shim must not wait for the other end. At the end of stdin, the shim stops its writing to the socket (`shutdown`), so that the proxy sees the end. Reason (phase review of 2026-12-17): a second handle of the socket (a `dup`) keeps the connection open after a plain drop. The shim then stayed alive, and each request with tools leaked a process and waited 5 seconds. |
| Implementation of the shim | One loop over both descriptors with `poll` (the standard library has no wait on two blocking readers). No thread. `EINTR` from `poll` starts the loop again; it is not the end of a side. A read error ends the side. A last line without a newline goes out as one line when stdin ends. |
| Blocking writes of the shim | The shim writes with blocking calls in its one loop. A `tools/call` whose arguments are several times the Unix socket buffer (about 208 KB) can block a CLI that writes the call without reading, while the answer of the proxy is big too. The proxy's side of the socket never blocks its reading (a writer task owns the write half). Known limit of the shim (phase review of 2026-12-17): a tool call is model output, so a call of that size is out of reach; whether the real CLI writes asynchronously is not verified. |
| Process group | The proxy starts each CLI in its own process group (`setpgid` in `pre_exec`). `stop` and `interrupt_and_stop` signal the group. The shim is a child of the CLI and ends with the group. Reason: the shim inherits the stderr of the CLI. A shim that stays alive holds the stderr open, and the reader of the stderr waits. |
| MCP logic | All MCP logic is in the proxy process. The shim does not read the JSON-RPC messages. |
| Framing | Newline-delimited JSON-RPC 2.0. This framing is in production since 2026-12-10. |

Reason for one socket per session: up to four sessions share one credential.
With one socket per credential, the proxy cannot tell which session a shim
serves.

### `--mcp-config`

```json
{"mcpServers":{"relay":{"command":"<PROXY_RELAY_BIN>","args":["relay","<socket-path>"]}}}
```

`PROXY_RELAY_BIN` is the path of the running executable by default.

### `initialize`, `ping`, `tools/list`

| Method | Answer |
|---|---|
| `initialize` | `protocolVersion`: the requested version, or `2024-11-05`. `capabilities`: `{"tools":{}}`. `serverInfo`: `{"name":"relay","version":"2.0"}`. |
| `notifications/initialized` | No answer. |
| `ping` | `{}`. |
| `tools/list` | One entry per request tool: `name`, `description`, `inputSchema` (default `{"type":"object"}`), and `_meta` with `anthropic/maxResultSizeChars: 500000`. |
| A line that is not JSON, or a blank line | The proxy ignores the line. |
| Any other method with an id | Error `-32601`, `method not found: <method>`. |

### `tools/call`

The request has `params.name` and `params.arguments`. It has no `tool_use` id.
The proxy answers with a JSON-RPC response with the id of the request.

- In live mode: the proxy answers from the result buffer.
- In flat mode: the proxy does not answer. It stops the CLI when the response
  is complete, and returns the calls.
- An unknown tool name gets the error `-32602`, `unknown tool: <name>`.

### Result buffer and matching rule

The order in which the CLI dispatches the calls of one model response is not
documented. The rule works for parallel dispatch and for dispatch one call at
a time.

1. The proxy keeps the relay `tool_use` blocks of the model response in block
   order. Each block is unmatched or matched.
2. A `tools/call` has a name N and arguments A. The call matches the first
   unmatched block with the sanitized name N. The canonical `input` of that
   block must be equal to the canonical JSON of A.
3. No block matches at that moment: the call waits. Its block event can still
   arrive.
4. The model response is complete and no block matches: the call is late. The
   session ends with the reason `unrelayed`. One exception is rule 7.
5. A matched call gets its result when the buffer holds the result of its
   `tool_use` id.
6. Known limit: two identical calls with the same name and the same arguments
   can get the other result when the CLI dispatches them in parallel.
7. A `tools/call` that arrives AFTER the proxy accepted the tool results of a
   response belongs to the next model response of the session: the CLI
   continues its turn with that response. The proxy parks the call until that
   response completes, and the exchange of the answered response does not
   judge it. Reason (local check of 2026-12-17 against the real CLI): a
   chained tool task lost its session at every step with `late_call`, because
   the call of the next response was judged by the exchange of the response
   before it, which was complete.
8. A call that still matches an UNMATCHED block of the answered exchange is
   served from its buffer (the dispatch of one call at a time: the second
   call of a response goes out after the answer of the first).
9. The tracker hears a `tools/call` only when no exchange recognizes the
   call — a call that arrives before the completion of the response it
   belongs to (the fallback signal, the remembered call of D30, the mark of
   D28). A call that the answered exchange SERVES (rule 8) is no signal
   for the window in flight. A call the exchange parks (rule 7) is fed to
   the tracker as before: it is the call of the response in flight; the
   tracker discards a remembered call at the first `stream_event` line of
   the window (the amendment of D30), or keeps D30's rule for a window
   without stream lines. Reason (the review of 2026-12-17): in the order of
   the real CLI each echo comes before its stop; a served second call that
   was fed to the tracker armed the next window, and a follow-up with two
   blocks came back with one.
10. A parked call whose response ends without relay calls matches nothing:
   the session ends with the reason `unrelayed` and the detail `late_call`.

### Conversion of a tool result

| `tool_result` in the request | Content of the MCP result |
|---|---|
| `content` is a string | One `text` block with the string. |
| `content` is an array of `text` and `image` blocks | Each `text` block becomes a `text` block. Each `image` block becomes `{"type":"image","data":<base64>,"mimeType":<media_type>}`. |
| The array holds a block of another type, for example `document` | Not a continuation. The session is stale. Reason `shape`. |
| `content` is absent or empty | One `text` block with an empty text. Decision of this plan. |
| `is_error` is `true` | The first `text` block starts with the line `[tool error]` and a newline. A result without a `text` block gets a `text` block `[tool error]` first. |

- Every result has `isError: false`.
- Text next to the `tool_result` blocks in the same user message is not a
  continuation. The session is stale. Reason `shape`.

Reason for `isError: false`: the CLI cuts an error result above about 11,000
characters. The model gets only the first and the last 5,000 characters. A
successful text result is complete up to the size annotation.

### Size limits

| Condition | Action |
|---|---|
| The text of all `text` blocks of one result is above 500,000 characters. | The proxy closes the session. The request is a fresh start. Reason `oversize`. |
| One result holds more than 32 images. | Same action. Decision of this plan: the proxy cannot count tokens. An image counts at most about 1,600 tokens. 32 images stay below 100,000 tokens. |

Reason: above these sizes the CLI saves a successful result to a file and
gives the model the path. The CLI runs with `--tools ""`, so the model cannot
open the file. Flat mode carries the result in the user message without a limit.

Facts about the output limits of the CLI (documentation, page `mcp`):

- The default limit is 25,000 tokens (`MAX_MCP_OUTPUT_TOKENS`). v2 sets 100,000.
- Without the size annotation, the CLI saves a successful text result above
  50,000 characters to a file, whatever its token count.
- The annotation `_meta["anthropic/maxResultSizeChars"]` raises the limit of
  one tool for text, up to the ceiling of 500,000 characters. It replaces the
  token limit for text. Images stay under `MAX_MCP_OUTPUT_TOKENS`.

## Cache facts

A live session works because the cache of Anthropic covers the conversation
layer. Facts (documentation, page `prompt-caching`):

- On a normal turn the prefix of each request is the complete previous request.
- The cache lives one hour on a subscription within the plan usage. It lives
  five minutes when the account uses usage credits.
- A model switch, a change of the tool definitions and a compaction invalidate
  the conversation layer.
- The cache is scoped to one machine and one directory. Every CLI of one
  credential runs in the same directory.

## End of a model response

The proxy must know when a model response is complete before it returns the
response. The rule works with and without `stream_event` lines. It does not
depend on the order of the events.

| Signal | Meaning |
|---|---|
| A `stream_event` with `event.type` `message_stop` | The model response is complete. This is the primary signal. |
| A `tools/call` of a relay tool, when the current model response wrote no `stream_event` | The model response is complete. This is the fallback signal. |
| A `user` event with a `tool_result` for a relay `tool_use` id | The model response is complete. The CLI produced a result itself. The session ends with the reason `unrelayed`. |
| A `result` event | The CLI turn ends. The last model response is complete. |

- A **response window** starts after the last end signal or after the line
  that starts a CLI turn. It holds the events of one model response.
- A response window with a `stream_event` line gets `message_stop`. Every
  stream of the API ends with `message_stop` or with an error.
- A response window without a `stream_event` line gets no `message_stop`. The
  `tools/call` is then the only signal before the `result` event.
- The proxy decides per response window, not per process. One process can have
  responses with `stream_event` lines and responses without them.
- A new attempt after `system/api_retry` starts a new response window at the
  next `message_start` event or the next `assistant` event. A `message_start`
  after `system/api_retry` is a `stream_event` of the new window.
- A window that has `stream_event` lines has a block count: the number of
  its `content_block_start` events. The blocks of the window are the blocks
  of the `assistant` events with the `message.id` of the window. The CLI can
  write one `assistant` event per content block or one event with all
  blocks: the rule counts blocks, not events.
- `message_stop` ends such a window when the window holds as many blocks as
  the count says. When the window holds fewer blocks at the `message_stop`,
  the stop is pending: the window completes when the count is met.
- A relay `tools/call` never ends a window that has `stream_event` lines.
  The call only marks that the stream of the window is over. Reason (phase
  review of 2026-12-17): the call arrives on a second channel. Its position
  between the lines of the stdout is not controlled, and a completion at the
  call returned too few blocks or no block in one run of ten.
- Last resort (D32): when a relay `tools/call` was seen, and the window
  holds at least one block, and the count is not met, a quiet period ends
  the window with the blocks that it holds: 100 ms without a new line on
  stdout. The quiet period applies only BEFORE the `message_stop` of the
  window and while no content block of the window is open (amended on
  2026-12-17 after the local check and its review: in the order of the real
  CLI each echo comes before the stop of its block and before the call, so
  a pause after the `message_stop`, or inside an open block, is a slow
  writer, not a CLI that is frozen at its call; the order is a row of the
  facts table of 07-open-questions.md). The runner or the session loop
  measures the time; the tracker itself stays without timers. The timer is not armed without a call: without a call the CLI is
  not frozen, and the turn reaches a `result` or a `user` event. Reason
  (phase review of 2026-12-17): a healthy answer can pause 100 ms or more
  between its `message_stop` line and its next line. A timer that is armed
  by a pending stop alone cut 50 of 50 such answers.
- In the loop that reads the CLI, the arm for a line of stdout comes first
  (`biased;` in `tokio::select!`), so that a readable line always wins
  against the timer of the quiet period.
- A pending stop also ends the window at a `result` event, at a `user`
  event, and at the next `message_start`, with the blocks that the window
  holds at that moment.
- Two stops are discarded: a `message_stop` on a window without a
  `message_start` of its own and without blocks (a stale stop of a previous
  response, after a completion by the block count); and a pending stop whose
  window holds no block, at the next `message_start`.
- A completion without blocks is an empty reply. The tracker must not
  produce a completion without blocks from a race: that is the reason for
  the rule of the `tools/call` above.
- A relay `tools/call` that arrives before any `assistant` event of a window
  without `stream_event` lines is remembered (D30). The window completes at
  the first `assistant` event after that call. Known limit of D30: a second
  block that the CLI writes after that first event falls into a new window.
- A remembered call (D30) is DISCARDED when a `stream_event` line of the
  window arrives; it does not become the mark of D28 (amended on 2026-12-17
  after the review). Reason: in the order of the real CLI a call comes at
  the stop of its block, after the stream lines of that block; a call that
  arrives before any line of a window belongs to the response before it
  (for example the second call of a response, dispatched one call at a
  time). The mark of D28 comes from a call that arrives after a stream
  line of the window.
- A pending stop and a remembered call are discarded at `system/api_retry`.
- A `message_start` after a pending stop is a `stream_event` of the new
  window.
- `LateRelayBlock` needs a message id: an `assistant` event without an id
  does not signal it.
- The proxy groups the `assistant` events by `message.id`. All events of one
  model response have the same id.
- The tracker keeps the relay `tool_use` ids of the last complete response
  until the next request turn begins. A `user` event with a `tool_result`
  for one of these ids is a denial, also after the completion of the
  response.
- After the proxy returned the response of a request, a relay block of the
  same model response that arrives later makes the session end. Reason
  `unrelayed`. The response that the caller has is correct for the caller: each
  request carries the complete conversation.
- A model response without an end signal is not complete. The proxy does not
  return its content. The CLI can repeat an API request after an error; it
  writes `system/api_retry` before the repeat.
- Flat mode uses the same signals. At one of the first three signals with a
  relay call, the proxy stops the CLI and returns the response. Without a
  relay call, the proxy waits for the `result` event.

Reason for the fallback signal: today's proxy stops the CLI at the first
`assistant` event with a relay call. The CLI can write one event per content
block. Today's proxy then does not send a second call of the same response
to the caller. v2 returns every block of the response.

## Response per request

| Rule | Detail |
|---|---|
| Content | Every content block of the model responses since the continuation, in order. The names of the relay calls are mapped back. |
| `stop_reason` | `tool_use` when the content has a `tool_use` block. `end_turn` without one. |
| Usage | The usage of the model responses since the continuation. See [04-09-observability.md](04-09-observability.md). |
| After the response | With relay calls: the session expects the results. Without relay calls: the session is idle when the `result` event arrives. |
| Repeated request | See [04-04-session-lifecycle.md](04-04-session-lifecycle.md). |

## The `system/init` check

The first event of the CLI is `system` with the subtype `init`. The event has
a field `mcp_servers`: one entry per MCP server with `name` and `status`.

1. The proxy logs the field `mcp_servers` at debug level.
2. With tools, the entry `relay` must exist with the status `connected`.
   `mcp_server_errors` must not name `relay`.
3. When the check fails, the run fails with 502 `upstream_error`. The message
   is `relay MCP server not connected: <status or error>`. A live session ends.
4. Without tools, the proxy does not check `system/init`. There is no relay
   server to find.

Today's proxy has no `system/init` check. The check is a decision of this plan.

Reason: without the relay server, the model has no tool. The model would
answer without the calls of the caller. The status names are confirmed by
the local check of 2026-12-17 against the real CLI (`{"name":"relay","status":"connected","source":"dynamic"}`);
the observation O1 reads them again on piglet after the deploy. See
[04-11-probes.md](04-11-probes.md).

## Denied and late calls

The CLI can deny a relay call, or a call can come after the response. The proxy
cannot stop this. It makes the result safe:

| Event | Action |
|---|---|
| The CLI writes a `user` event with a `tool_result` for a relay `tool_use` id, and the buffer holds no stored result for that id | The CLI produced the result: a denial or an error. The proxy returns the response with the relay calls. The session ends with the reason `unrelayed` and the detail `denied`. |
| The CLI writes a `user` event with the `tool_result` for a relay `tool_use` id whose result the proxy delivered | This is the echo of the delivery: the CLI records each result that it received. The session continues. The tracker names the `tool_use` ids of the `user` event on the signal, so that the loop can check the buffer. |
| A `tools/call` matches no block after the end of the model response | The session ends with the reason `unrelayed` and the detail `late_call`. |

- The result buffer keeps a result until the next continuation replaces the
  buffer. The CLI writes its own `user` event for a delivered result. That
  event finds the result in the buffer and is not a denial.
- The next request is a fresh start. The caller executes the calls.

## Timers

| Rule | Detail |
|---|---|
| CLI environment | `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0`: no idle check. `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS=0`: no background task. `MCP_TOOL_TIMEOUT` is not set: the limit is about 28 hours. |
| Owner of the expiry | The proxy. `PROXY_SESSION_HELD_TTL`, initial value 1800 seconds, counts from the moment the session expects results. |
| Expiry | The proxy closes the session. Reason `held_ttl`. The next request is a fresh start. |
| Turn limit | `PROXY_SUBPROCESS_TIMEOUT` applies to one turn: from the continuation to the response. |
| End a turn | The proxy sends SIGINT. After 5 seconds it sends SIGKILL. |
| End a session without a turn | The proxy sends SIGKILL. |

- Reason for the idle timer off: when the idle limit of the CLI fires, "the
  tool call aborts with an error instead of waiting". The CLI puts the error
  into its history and continues without the real result.
- Reason for 1800 seconds: a caller can wait for a person. A permission prompt
  in a client waits.
- SIGTERM makes the CLI exit with code 143. The CLI turn stays without a
  result. SIGINT ends the turn.

## Compaction

1. The CLI compacts its history when the conversation approaches the auto-compact window.
2. The CLI then writes a `system` event with the subtype `compact_boundary`.
3. The history of the caller does not change. The content match still succeeds.
4. The proxy marks the session. After the proxy returns the next response, it
   closes the session. Reason `compacted`.
5. The next request is a fresh start with the complete history of the caller.

- v2 does not set `DISABLE_AUTO_COMPACT`. Reason: without compaction, a long
  conversation fails with "prompt is too long".
- Idle compaction does not apply to `-p` runs. No setting is necessary.

## Empty reply in live mode

1. A CLI turn ends with a `result` event. The last model response has no relay
   call and is empty.
2. The empty reply is in the history of the CLI. The proxy sends one corrective
   turn: `Your last reply was empty. Answer again.`
3. The model response of the corrective turn is the response of the request.
   A relay call in that response makes the session wait for results, as usual.
4. The corrective reply is empty too: the proxy closes the session and runs the
   request once in flat mode. That flat run has no empty-reply retry of its
   own: the proxy answers what the one run gives.

- After a corrective turn with a reply, the session continues.
- The transcript does not contain the corrective exchange. The view of the
  caller did not change.
- Log lines: `empty reply - corrective turn`, then `reply still empty - flat retry`.

## Streaming in live mode

A live request with `stream: true` gets synthetic SSE from the complete
response. Token deltas in live mode are deferred. See
[07-open-questions.md](07-open-questions.md).

## Rules for one request in live mode

| Rule | Detail |
|---|---|
| Usage | The proxy sums the usage over the distinct `message.id` values of the model responses since the continuation. All events of one model response hold the same usage. |
| Failure classification | The classifier of flat mode reads the stderr and the stdout tail of the current request only. The proxy empties both buffers when a request turn starts. In a long-lived process, the buffers grow across requests. |
| 429 in a live turn | The caller gets the 429. The session ends. |
| Every other death of the CLI | The request is a fresh start. See [04-04-session-lifecycle.md](04-04-session-lifecycle.md). |
| Quota record | The proxy counts one request turn. It adds the cost difference at the `result` event. |

## What does not happen

- The proxy does not execute a tool.
- The proxy does not write a tool result to stdin.
- The proxy sends no flag that turns the permission system off. It allows the
  relay tools with `--allowedTools mcp__relay__*` (the remedy of the check P3).
- The proxy does not use `--bare`.
