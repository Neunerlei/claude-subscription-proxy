# 4.4. Session lifecycle

## Contract

A session belongs to one credential and one conversation. It pins the model,
the system prompt and the tool definitions at start. A change of one of them
invalidates the cache and changes the state of the CLI. The registry lives in
the memory of the proxy. A lost session costs one cache rebuild and never a
wrong answer: each request carries the complete conversation.

- A flat run is a session that closes after one turn.
- Flat mode and live mode share one `Session` type. This gives one code path
  for the process start, the environment, the event reading and the failure
  classification.

Source: Part 4 of `IDEA.md`. Examples of the types: [04-04-session-lifecycle.example.md](04-04-session-lifecycle.example.md).

## Data of a session

| Field | Content |
|---|---|
| `id` | The session id: 32 hex characters. The log shows the first 8. |
| `key` | The credential key. The token is not stored. |
| `pins` | The model, the system prompt text and the canonical tools, each as a hash. |
| `tools` | The sanitized names, the name map and the entries for `tools/list`. |
| `state` | One of the five states below. |
| `transcript` | One hash per message that the session relayed. |
| `expected` | The relay calls of the last response, with their `tool_use` ids. |
| `result_buffer` | The results of the current continuation by `tool_use` id. |
| `continuations` | The hashes of all accepted continuations. The response of the last one. |
| `turns` | The number of requests that the session served. |
| `last_used` | The time of the last accepted continuation. |
| `born` | The start time. |
| `hint` | The value of the session header of the latest accepted request, when that request had one. The proxy logs the value never. |
| `cli` | The child process, its stdin, and the buffers of stderr and stdout. |

## States

| State | Meaning | Next states |
|---|---|---|
| `Starting` | The CLI starts. `system/init` did not arrive. | `Turning`, `Closing` |
| `Turning` | The CLI works on a model response. No relay call waits. | `AwaitingResults`, `Idle`, `Closing` |
| `AwaitingResults` | The CLI waits at its relay calls. One result is expected per relay call. | `Turning`, `Closing` |
| `Idle` | The CLI turn ended with a `result` event. The process reads stdin. | `Turning`, `Closing` |
| `Closing` | The proxy stops the CLI. The session leaves the registry. | none |

- `AwaitingResults` becomes `Turning` when the request with the tool results arrives.
- `Idle` becomes `Turning` when the request with a new user message arrives.
- A flat run goes `Starting` → `Turning` → `Closing`.

## Pins

| Pin | Comparison |
|---|---|
| Model | Equal string. |
| System prompt | Equal text, after the composition of the tool instruction block. |
| Tools | Equal canonical JSON of the `tools` array. |

A request with another pin value is not a continuation of the session. Reason
`mismatch`.

Reason for the pins: three changes invalidate the cache of the CLI. These
are a model switch, a change of the tool definitions, and a change of the
system prompt.

## Transcript and content match

### The transcript

The transcript is the view of the caller on the conversation. The proxy adds:

1. every message of the first request of the session, one hash per message;
2. each response that the proxy returns, as an assistant message with the
   content blocks that the caller receives;
3. each accepted continuation: the user message or the user messages of the
   request.

The corrective exchange of an empty reply is not in the transcript.

### The match view of a message

The proxy hashes each message in a normalized form. Two requests of one
conversation give the same hash for the same message.

| Rule | Detail | Reason |
|---|---|---|
| Fields | The hash covers `role` and `content` only. | Clients add or leave out `id`, `model`, `usage` and `stop_reason`. |
| String content | A string equals one `text` block with the same text. | The API accepts both forms. |
| `cache_control` | The proxy drops these keys at every depth. | The gateway and the clients move these keys between requests. |
| `is_error` | Absent and `false` are equal. | A client can add the field. |
| Reasoning blocks | In assistant content, the proxy drops `thinking` and `redacted_thinking` blocks. | A client can leave reasoning out of the history. The conversation is the same. |
| Key order | The proxy sorts object keys at every depth. | The gateway parses and writes the body again. |
| Text | Exact comparison. | |
| Numbers | A float with an integer value is an integer (`1.0` is `1`). Two JSON writers spell the same number in two ways. | The caller and the proxy write the JSON of one value in two ways. |
| `tool_use` block | `id`, `name` and canonical `input`. | The caller sends the block back in the history. |
| `tool_result` block | `tool_use_id`, `is_error` and canonical `content`. | |

Known limit: a client that changes a text or the format of a number makes the
match fail. The request then follows the rule for a stale candidate. The debug
line `match fail` names the position.

### Candidate selection

1. The set holds the live sessions with the credential key of the request.
2. The request has a session header: the set holds only the sessions that hold
   the same header value. See [04-06-conversation-id.md](04-06-conversation-id.md).
3. A session is a candidate when its transcript is a prefix of the request.
   Each hash of the transcript is equal to the hash at the same position of
   the request.
4. The pins of a candidate must be equal to the pins of the request.
5. The longest transcript wins. Two candidates with the same length: the most
   recently used one wins.
6. A repeated request is a candidate by its own rule (D33): the request has
   the same message hashes as the whole request of the turn that runs on the
   session, or as the whole request whose response the session stores. The
   proxy sends the repeat to that session. Rule 3 does not cover a repeat:
   after an acceptance the transcript holds the continuation, and after the
   turn it holds the response, so the transcript is no longer a prefix of
   the repeated request.

### The tail of a request

The tail is the list of request messages after the transcript of the candidate.
The continuation is the tail in canonical form. A repeated request has no
tail: the loop recognizes it by the hashes of its whole message list.

## Continuations

| Kind | Condition on the tail | State of the session |
|---|---|---|
| Tool results | One or more user messages. Every block is a `tool_result`. The `tool_use_id` values are exactly the expected ids, each one time. Each block holds a string, or `text` and `image` blocks. | `AwaitingResults` |
| New user message | One or more user messages. Every block is `text` or `image`. | `Idle` |
| Repeat | The canonical form of the tail is equal to the canonical form of the last accepted continuation, or of the continuation that runs. | Any |
| Stale | Every other tail, a wrong state for the kind, or other pins. | Any |

| Kind | Action |
|---|---|
| Tool results | The session continues. Log `session continue sess=<id8> kind=tool_results`. |
| New user message | The session continues. Log `session continue sess=<id8> kind=user`. |
| Repeat | See "Repeated request". |
| Stale, no request is attached to the stale session | The proxy closes the stale session and makes a fresh start. Reason `shape` for a tail of another form; `mismatch` for a wrong state or other pins. The close has no own log line: the `session fall back` line of the request is the record. |
| Stale, a request is attached to the stale session | The request runs in flat mode. The other request continues its turn. Same reasons. |
| No candidate | A fresh start. |

The request handler selects the candidate. The session loop classifies the
tail against its current state when it handles the command. Two requests of
one conversation can pass the selection at the same time. Only the loop sees
the state, so only the loop decides the kind. A command of the wrong kind for
the current state gets `mismatch`.

The rule of the second stale row protects a turn that runs: a request that is
attached to the stale session is a concurrent request of one conversation. The
proxy does not stop that turn.

## Fresh start

A fresh start is the first request of a new session. The proxy renders the
history into one user message and starts a session with it. The caller receives
the same answer as from flat mode.

| Order | Step |
|---|---|
| 1 | Admission accepts: the proxy starts a new live session. |
| 2 | Admission refuses: the request runs in flat mode. Log `session fall back sess=- reason=<cap\|memory>`. |

A fresh start happens for:

- the first request of a conversation;
- each request after a container restart;
- a request after a compaction on the caller side;
- a request whose candidate is stale.

## Limits

| Limit | Variable | Default | Action when the limit is reached |
|---|---|---|---|
| Idle time | `PROXY_SESSION_IDLE_TTL` | 600 s | An `Idle` session closes when no request arrived in that time. Log `session evict sess=<id8> reason=ttl`. |
| Held time | `PROXY_SESSION_HELD_TTL` | 1800 s | A session that expects results closes when no continuation arrived in that time. Reason `held_ttl`. |
| Maximum age | `PROXY_SESSION_MAX_AGE` | 21600 s | A session closes at this age. A `Turning` session closes when its turn ends. Reason `max_age`. |
| Global cap | `PROXY_SESSION_MAX_GLOBAL` | 8 | A new session first evicts an `Idle` session. Without an `Idle` session: no new session, and the request runs in flat mode. Reason `cap`. |
| Cap per credential | `PROXY_SESSION_MAX_PER_CREDENTIAL` | 4 | The same, among the sessions of the credential. |
| Abort grace | `PROXY_SESSION_ABORT_GRACE` | 30 s | See "Caller gone". |

- The numbers are initial values. One user uses the proxy today.
- Each session loop ticks once a second and applies the limits to its own
  session. The registry removes the entries of sessions that are not alive at
  `start` and at the candidate selection.
- The idle time counts from the end of the CLI turn. The held time counts from
  the moment the session expects results.

## Eviction order

| Order | Sessions | When the proxy evicts them |
|---|---|---|
| 1 | `Idle` sessions, least recently used first | At a cap and at the soft memory line. |
| 2 | `AwaitingResults` sessions, least recently used first | Only at the maximum age and at the hard memory line. |
| 3 | `Turning` sessions | Never. At the maximum age, the proxy closes the session when its turn ends. |

Least recently used: the oldest `last_used` time.

## Repeated request

The gateway sends up to two retries of a request. Each retry has the same
continuation. The proxy handles a repeated continuation without a second CLI
turn.

| Situation | Action |
|---|---|
| A turn runs for that continuation. | The request attaches to the turn. It receives the outcome of the turn. |
| The turn ended, and the outcome was a response. | The request receives the stored response. |
| A different continuation was accepted after that turn. | The stored response is gone. The request follows the rules for continuations. |
| The tail is equal to an older accepted continuation of the session: a replay. | The request runs in flat mode. The session stays. Log `session fall back sess=<id8> reason=shape`. |

- The session stores the hash of each accepted continuation. It stores the
  response of the last one.
- How the proxy recognizes a repeat (D33): the loop keeps the message hashes
  of the whole request of the running turn and of the last turn that ended
  with a response. A request with the same hashes is a repeat. The request
  handler selects the session by these hashes before it selects by the
  transcript (see "Candidate selection"). A repeat that matches neither (a
  newer continuation was accepted in between) is a replay of an old request:
  the request runs in flat mode and the session stays. That is the case the
  loop sees. A late copy of an old request whose messages continue the
  transcript of no live session finds no candidate in the request handler:
  it is a fresh start (the row "No candidate"), because the handler cannot
  tell it from the first request of a new conversation.
- A repeat starts no turn: the turn count does not grow, the transcript does
  not change, and no `session continue` line is written. The proxy writes the
  debug line `session repeat sess=<id8> running=<true|false>`. The request
  handler writes its `turn ok` line with the numbers of the turn. The report
  of the acceptance test counts one line per turn number.
- The proxy stores successful responses only. A failed turn ends the session.
- Reason for the rule of a replay: a late copy of an old request must not
  close a healthy session.

## Caller gone

The handler future of a request ends when the caller closes the connection.
The session is not part of the request, so the session must learn this.

| Term | Meaning |
|---|---|
| Attached request | A request handler that waits for the outcome of the turn. |
| Claimed turn | A turn whose outcome went to at least one request handler. |

| Situation | Action |
|---|---|
| Flat run, the caller is gone | The proxy stops the CLI at once. |
| Live turn, the last attached request ends, and the turn is not claimed | The grace timer starts: `PROXY_SESSION_ABORT_GRACE` seconds. |
| A request attaches to the turn in the grace time | The timer stops. |
| The grace time ends without an attached request | The proxy ends the turn with SIGINT and closes the session. Reason `aborted`. |

Reason for the grace time (decision of the author on 2026-12-16): the
gateway stops at its timeout of 600 seconds. It closes the connection and
sends the retry at once. Without the grace time, the session would be closed
before the retry arrives. Each retry of a long turn would start from the
beginning.

Reason for the close: the turn has output that the caller never received. The
history of the CLI then differs from the history of the caller.

## Fallback reasons

A fallback reason says why a request did not continue the session that it
related to, or why a session ended before its next request. One rule holds
for each request in the table: the request is a fresh start when admission
accepts, and a flat run otherwise. The turn line of the request shows the
result: `mode=live` with a new session, or `mode=flat`.

| Reason | Event | Session |
|---|---|---|
| `mismatch` | The tail has the right kind for a wrong state, or the pins differ. | The stale session closes. Fresh start. |
| `shape` | The tail has another form. | The stale session closes. Fresh start. |
| `dead` | The CLI process died during the turn, without a 429 classification. | The session closes. Fresh start. |
| `timeout` | The turn was longer than `PROXY_SUBPROCESS_TIMEOUT`. | The session closes. Fresh start. |
| `cap` | A new session found no free slot. | none. The request runs in flat mode. Log `session fall back sess=- reason=cap`. |
| `memory` | The anonymous memory is above a memory line. | none, or `Idle` sessions were evicted. The request runs in flat mode. |
| `oversize` | A tool result is above the size limit. | The session closes. Fresh start. |
| `compacted` | The CLI wrote `system/compact_boundary`. | The session closes after the response. The next request is a fresh start. |
| `aborted` | The grace time ended without an attached request. | The session closes. |
| `held_ttl` | No continuation arrived in `PROXY_SESSION_HELD_TTL`. | The session closes. The next request is a fresh start. |
| `unrelayed` | The CLI produced a result for a relay call, or a call came late. | The session closes. The next request is a fresh start. |

- Line of the log: `session fall back` belongs to a request that did not
  continue its session. `session lost` belongs to a session that ends without
  a request.
- The reasons `compacted`, `aborted`, `held_ttl` and `unrelayed` have no
  request. They write `session lost` only.
- The reasons `dead`, `timeout` and `oversize` write `session fall back` when
  a request waits for the turn. They write `session lost` when no request
  waits. For `dead` without a request, the reason is `exit <code>` or
  `signal`.
- For a 429 classification, the caller gets the 429 and the session closes.
  This is not a fallback.
- That holds also when the CLI writes its limit notice as a synthetic
  `assistant` event and a `result` event (the monthly spend limit of an org
  does this; found by the local check of 2026-12-17). In live mode the CLI
  then STAYS ALIVE (stdin is open); it exits only when stdin ends. The
  signals: a `rate_limit_event` whose `rate_limit_info.status` is
  `rejected`, `denied` or `throttled`, or an
  `assistant` event with `is_api_error_message`. Such a turn publishes no
  completion WITHOUT relay calls (a completion with relay calls goes out
  at once; see the last bullet of this list). At the `result` event of an
  error turn (`is_error` is true, or
  `terminal_reason` is `api_error`) the proxy ends the CLI process of the
  session at once and classifies the turn with the buffers, as the flat
  runner does (04-02-behavior-parity.md): a limit gives the 429 with its
  `retry-after`; another API error gives 502 `upstream_error` with the
  notice as the message. The session closes (`session lost … reason=signal`).
  When the `result` event of the turn is not an error although a rejected
  event came earlier, the CLI recovered inside the turn: the answer goes
  out. A CLI that dies before the `result` event follows "Death of the
  process". The `subtype` of the `result` event is `success` in that case
  and is no signal. Reason (the review of 2026-12-17): the first form
  waited for the exit; in live mode none comes, and the caller would wait
  for the turn limit.
- Only a completion WITHOUT relay calls is held. Three more shapes follow
  the rule (the review of 2026-12-17): a rejected event followed by a
  healthy response WITH relay calls goes out at once (the CLI waits at its
  calls; no `result` event comes); a rejected event followed by a `result`
  event that is not an error and no answer ends the process and classifies
  at once (a limit gives the 429); the notice followed by a `result` event
  without the error markers is the error turn it is (the last `assistant`
  event of the turn carried `is_api_error_message`).
- The idea says "the request runs in flat mode" for `shape`, `dead`,
  `timeout` and `oversize`. The plan makes these requests a fresh start: a
  new session when admission accepts, flat mode otherwise. The caller receives
  the same answer. The new session saves one cache write when the conversation
  continues. This is a decision of this plan.

## Death of the process

| Situation | Action |
|---|---|
| The process dies during a turn. | The classifier of flat mode reads the buffers of the current request. A 429 classification goes to the caller. Every other death follows the row `dead` above. |
| The process dies while the session waits or is idle. | Log `session lost`. The session leaves the registry. |
| With tools, the process writes no `system/init`, or the entry `relay` is missing. | The run fails with 502. |

## Container restart

The registry is empty after each deploy. The proxy removes every stale socket
file at start. Each request is then a fresh start.

## Gateway behavior

| Gateway setting | Effect on sessions |
|---|---|
| `num_retries: 2`, `timeout: 600` | See "Repeated request" and "Caller gone". |
| Response cache (`litellm_settings.cache: true`) | The gateway can answer an identical request without a call to the proxy. The conversation then holds a response that the proxy did not relay. The next request has no candidate and is a fresh start. The cost is one cache rebuild. |
| Fallback chain | A 429 or a 5xx moves the next turn to another deployment. The session idles, and the idle time closes it. The caller then holds a response of the other deployment. Its next request is a fresh start. |

Not verified: whether the response cache covers `anthropic_messages` requests.
See [07-open-questions.md](07-open-questions.md).

## CLI turn and request

| Mode | Relation |
|---|---|
| Flat | One request is one CLI turn and one session. |
| Live | One CLI turn spans the requests from one user message to the `result` event. With relay calls, one model response is one request. |
