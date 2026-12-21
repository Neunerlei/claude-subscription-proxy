# claude-subscription-proxy v2

v2 is a Rust service that speaks the Anthropic Messages API and answers
through the official `claude` CLI. It replaces the Python proxy, the
production service until v2; its code is kept in
`history/claude-subscription-proxy-python/` on the machine of the author. The
directory `history/` is ignored by Git: a clone of this repository has no
`history/`. The feature it adds is **live
sessions**: one CLI process per conversation, so the prompt cache of Anthropic
covers the conversation from the second request on. In **flat mode** every
request starts its own CLI run —
that is the behavior of today, and it stays as the fallback of a request.

This README teaches the service to a reader who knows the gateway and the job
of the proxy and is new to Rust. The plan in
`ideas/v2-rust-live-sessions/plan/` is the source behind every rule stated
here.

## Status

- Version: v2.0. One user.
- The code lives in its own repository now: this one
  (`Neunerlei/claude-subscription-proxy`). The pipeline and the image live
  here too, and the image is public:
  `ghcr.io/neunerlei/claude-subscription-proxy` (part 9). The compose file
  that runs the service stays in the `ops` repository
  (`piglet/ai/claude-subscription-proxy/docker-compose.yml`).
- v2 serves live mode only; there is no mode switch (D34). Flat mode stays the
  path of a request: without tools, on a fallback, and after a second empty
  reply. The way back to the behavior of today is the previous image or the
  Python proxy; see [7. Rollback](#7-rollback).
- The image pins the CLI at `2.1.345-1` (stable channel of Anthropic's apt
  repository); see [9. The image](#9-the-image).
- The checks against the upstream ran locally on 2026-12-17, on the dev
  machine, against the real CLI 2.1.345 inside the production image. The
  acceptance test of the plan passed there: one session served the eleven
  requests, the live cache writes of steps 2 to 10 are about 7% of the flat
  run's, the read share is 0.968. The hard 429 of an exhausted subscription
  was seen twice against the real CLI through the proxy (rounds 4 and 5 of
  the record). The record:
  `ideas/v2-rust-live-sessions/research/upstream-checks-local-2026-12-17.md`.
  Still open: the same checks through the real chain on piglet after the
  deploy (OpenCode → gateway → proxy), the header forwarding through the
  gateway, the Dokploy watch path, the gateway's response cache, the memory of
  a live CLI on piglet — and one check against the real CLI: a follow-up
  response with two blocks after two tool calls in one response, blocked by
  the exhausted subscription; it is the first check on piglet. The way back to
  the behavior of today is the previous image or the Python proxy (part 7).
- Open points that an operator must know before the first deploy (from
  `07-open-questions.md` of the plan):
  - The tolerance of the acceptance report is an initial 1000 tokens (Q1), and
    the memory reserve for a new live session is an initial 512 MiB (Q2). The
    checks after the deploy set both values.
  - The `system/init` check expects the MCP status name `connected` — the real
    CLI reports it (measured locally); the observation O1 reads it again on
    piglet (Q3).
  - A `PROXY_*` value that v2 rejects stops the start of the container. Check
    the Dokploy Environment tab before the deploy (Q11). `PROXY_LOG_LEVEL`
    accepts `WARNING`, `CRITICAL` and `FATAL` as aliases.
  - The exact types of the fields of a production `quota.json` are confirmed
    by one look at the file before the push (Q12); the load reads each field
    on its own with a fallback, so one wrong field does not erase the record.
  - `memory.high` is not set (Q10). All numbers of the session limits and of
    the memory lines are initial values for one user.

## 1. Purpose

The chain:

```
client ──▶ LiteLLM gateway ──▶ claude-subscription-proxy ──▶ claude CLI ──▶ Anthropic API
```

| Part | Job |
|---|---|
| Client | An application that speaks the Anthropic Messages API, for example OpenCode. It executes the tools of the conversation on its own machine. |
| Gateway (LiteLLM) | The only front door. Virtual keys, budgets, spend, the response cache and the fallback chains live here. The two model groups `claude-sonnet-5-5` and `claude-opus-5-5` route to this proxy. A gateway setting forwards the `x-` headers of the client, so the session header reaches the proxy (part 6). |
| Proxy (this service) | Checks the subscription token of each request, keeps the state of each credential, serves the Anthropic format, relays tool calls to the caller, tracks the quota, and runs flat or live mode. |
| CLI | The official `claude` command, started by the proxy as a child process. It authenticates the subscription at Anthropic. The proxy drives it over stdin and stdout. |

Rules that hold everywhere:

- Tools execute at the caller. Nothing executes a tool in the container.
- The model sees no proxy mechanics.
- The gateway is the only caller. The proxy serves Anthropic format only and
  has no OpenAI-compatible endpoint.

Why live sessions: in flat mode the proxy puts the complete conversation into
one user message for every request, and the CLI's cache breakpoint moves with
each turn, so the whole conversation is written to the cache again on every
request. Measured on the Python proxy on 2026-12-15: about 54% of prompt
tokens were cache writes, and a multi-step session cost about 10–15 times more
prompt tokens than an incremental cache needs. A live session keeps the CLI's
native multi-turn history, so each request sends only the new content and
reads the rest from the cache.

## 2. How it works

The proxy starts the CLI in its streaming-input mode: one JSON event per line
on stdin, one JSON event per line on stdout. One CLI turn runs from a user
line on stdin to the next `result` event. Flat mode and live mode share one
`Session` type and one code path for the process start, the environment and
the failure classification.

### Flat mode

One CLI process per request. The proxy renders the complete conversation into
one user message — previous turns as `USER:` and `ASSISTANT:` lines, tool
calls and results as `TOOL CALL` and `TOOL RESULT` entries — and writes it as
one line on stdin. When the model calls a tool, the CLI asks for the result
over the relay channel, the proxy stops the run and returns every `tool_use`
block to the caller. The results of the caller ride as text inside the user
message of the next request. A flat run with tools gets the same
`system/init` check as a live session (the next section): a run without the
relay server fails with 502 `upstream_error` instead of answering in prose
with a 200.

```
 flat mode — one CLI process per request

 client ──▶ gateway ──▶ proxy ──▶ claude (new process) ──▶ Anthropic API
   ▲                      │         ▲
   │                      │         └─ stdin: ONE line — the conversation
   │ executes the tools   │            as one user message; TOOL RESULT
   │                      │            entries are text inside it
   │                      │
   │                      └─ the response's tool_use blocks go back to the
   │                         caller; the proxy stops the CLI
   └─ the results ride in the next request (as TOOL RESULT text)
```

### Live mode

One CLI process per conversation, for requests that have tools. The first
request starts the process with the conversation as the first user line — the
same rendering as flat mode — and then keeps stdin open.

With tools, the proxy checks the `system/init` event the CLI writes at start —
in every run with tools, a flat run included: the entry `relay` must exist
with the status `connected` — the real CLI reports exactly this status
(measured). A failed check fails the run with 502
`upstream_error` (`relay MCP server not connected: <status or error>`) and
ends a live session; a CLI that writes no `system/init` at all is caught at
the first end of a model response with the same 502 (`relay MCP server not
connected: missing`). Without tools there is no check in either mode — there
is no relay server to find, and a run without it would answer in prose with a
200.

Every later request of the conversation is one of two kinds:

- **Tool results.** The request carries the `tool_result` blocks for the calls
  the caller executed. The proxy stores them in a result buffer under their
  `tool_use` id. The CLI asks for each result with a `tools/call` over the
  relay channel and receives it as an MCP result — as if the tool had run
  locally. The results never go over stdin and never enter the user message.
- **A new user message.** The proxy joins the new messages into one user turn
  and writes it as one line on stdin.

The proxy decides per response window when a model response is complete (a
`message_stop` stream event, or a relay `tools/call` when the response had no
stream events) and returns the complete response. The session holds the CLI's
native history, so Anthropic reads the conversation prefix from the cache and
writes only the new content.

The measured order of the real CLI: each echo comes before the stop of its
block and before the call, and the calls go out one at a time. The rules of
the proxy take this order into account — a served call is no signal for the
window in flight.

An exhausted subscription does not end the process in live mode. The CLI
writes a `rate_limit_event` with the status `rejected`, its notice as a
synthetic `assistant` event, and a `result` event — and stays alive, because
stdin is open. The proxy publishes no completion of such a turn without relay
calls; a completion with relay calls goes out at once. At the error `result`
event (`is_error` is true, or `terminal_reason` is `api_error`) the proxy
ends the CLI process and classifies the turn with the buffers, as the flat
runner does: a limit gives 429 with `x-should-retry: true` and `retry-after`,
another API error gives 502 `upstream_error` with the notice as the message.
A turn that recovered inside the turn — its `result` is not an error although
a rejected event came earlier — is delivered. The wording regex of the
classifier ignores the `rate_limit_event` lines — the CLI writes one with the
status `allowed` after every response, so a crash after a healthy response is
`dead` / 502, never a 429 with a long `retry-after` — and keeps the line of
the CLI's notice.

```
 live mode — one CLI process per conversation

 client ──▶ gateway ──▶ proxy ──▶ session ──▶ claude (one process) ──▶ Anthropic API
   ▲                      │       (one task   ▲
   │                      │        per con-   └─ stdin stays open: one user
   │ executes the calls   │        versation)     line per request turn
   │                      │
   │                      │   relay channel — one Unix socket per session:
   │                      │   <state>/creds/<key>/run/<session-id>.sock
   │                      │        ▲                                │
   │                      │        │        shim (the relay subcommand,
   │                      │        │        the CLI's only MCP server)
   │                      │   result buffer ─▶ MCP result ─▶ tools/call
   │                      │   (by tool_use id)              answered
   │                      │
   └─ tool_result blocks in the next request ─▶ proxy ─▶ result buffer
```

The shim is the `relay` subcommand of the proxy binary. The CLI starts it as
its only MCP server (through `--mcp-config`); it pipes JSON-RPC lines between
the CLI and the session's socket and reads none of them — all MCP logic stays
in the proxy process.

The proxy starts the CLI with `--allowedTools mcp__relay__*`: the CLI executes
the calls of the relay server without a permission prompt. The check P3
against the real CLI 2.1.345 showed that the CLI denies every relayed call
without the flag. The Python proxy has no such flag.

A session pins the model, the system prompt and the tool set at start; a
change of one of them is not a continuation. The proxy recognizes a
conversation from the content of the request — each request carries the
complete conversation — and, when the client sends one, narrows the search
with the session header (part 6). A session ends by its limits (part 4), by a
reason that closes it (part 5 has the list), or at a deploy.

A request that cannot continue its session follows one of two rules. Where
the stale session closes — no turn runs on it, the CLI died, the turn was over
its limit, or a result was oversize — the request is a fresh start: a new
session when admission accepts, flat mode otherwise. A fresh start runs once:
when the falling-back request is itself the first request of the session that
closed — its own turn fell back — the request runs in flat mode, and no second
new session opens for it. Where the session stays,
the request runs in flat mode, and no second session opens for one
conversation. The session stays when a turn of that session runs and the
request carries a different tail (`mismatch`, `shape`), and when the session
loop sees a repeat of that session that matches neither the running turn nor
the stored response — a newer continuation of the session was accepted in
between (`shape`). The reasons and their outcomes are in part 5. The caller
receives the same answer on every path.

The gateway sends up to two retries of a request. A repeat is recognized by
the hashes of its whole message list. Two identical first requests that arrive
at the same instant open one session: the second joins the turn of the first
(`session repeat sess=... running=true`). A repeat after the turn receives the
stored response. A repeat that matches neither — a newer continuation of the
session was accepted in between — is a replay of an old request: it runs in
flat mode and the session stays. That is the case the session loop sees. A
late copy of an old request whose messages continue the transcript of no live
session finds no candidate in the request handler: it is a fresh start, and
the handler cannot tell it from the first request of a new conversation.

Requests without tools (titles, summaries, compaction) always run flat, so
they never hold a session slot.

## 3. Endpoints and authentication

| Method and path | Credential | Purpose |
|---|---|---|
| `POST /v1/messages` | Required | One request of the Anthropic Messages API. Stream or non-stream, with or without tools. |
| `GET /v1/models` | Required (shape only) | The static list of the model aliases (`opus`, `sonnet`, `haiku`). |
| `GET /v1/models/{model_id}` | Required (shape only) | One model of the list. The proxy returns the path parameter as the id. |
| `GET /health` | None | The status of the proxy (part 5). |
| `GET /quota` | None | The usage snapshot of each credential (part 5). |

Authentication:

| Rule | Detail |
|---|---|
| Source of the token | `Authorization: Bearer <token>`. The prefix match ignores case. Without a Bearer token: the `x-api-key` header. |
| Precedence | A Bearer token wins over `x-api-key`. The proxy reads `x-api-key` only without a Bearer token. Reason: the forwarding setting of the gateway sends every `x-` header of the client, including the client's own `x-api-key`; the Bearer token is the credential of the gateway deployment. |
| Accepted value | The token starts with `sk-ant-oat` — a subscription token from `claude setup-token`. Every other value gets 401. A metered `sk-ant-api` key has no place here; it goes from the gateway directly to Anthropic. |
| Use of the token | The token becomes the variable `CLAUDE_CODE_OAUTH_TOKEN` of the CLI. The proxy writes it nowhere and logs it never. |
| Message | The 401 message never contains the token. |

Every error body has the shape `{"type":"error","error":{"type":...,"message":...}}`.

| Status | `error.type` | When | Extra |
|---|---|---|---|
| 401 | `authentication_error` | No credential, or a credential with another prefix. | |
| 400 | `invalid_request_error` | The body is not JSON (`invalid JSON body`), or `messages` is empty (`messages array required`). | |
| 413 | `request_too_large` | The body is above `PROXY_MAX_REQUEST_BODY`. | |
| 429 | `rate_limit_error` | The subscription usage is exhausted. | Headers `x-should-retry: true` and `retry-after` (seconds, when known); the body has `request_id`. |
| 502 | `upstream_error` | Every other failure of the CLI. | |
| 503 | `api_error` | A flat run cannot start its CLI process. Message: `claude could not start: <error of the operating system>`. | Header `retry-after: 5`. |

The order of the checks is: authentication, body limit, JSON body,
`messages`. After the first byte of a stream, a failure is an SSE event
`error`, not an HTTP status.

## 4. Configuration

The proxy reads every variable once at start and validates each value. An
invalid value stops the start with one error line that names the variable and
the value as given; the proxy does not guess a value.

| Variable | Default | Meaning |
|---|---|---|
| `PROXY_PORT` | `3456` | Port. Do not change: nginx in the image proxies port 80 to it. |
| `PROXY_HOST` | `127.0.0.1` | Address. The image sets `127.0.0.1`: the proxy sits behind nginx in its container, and other containers cannot bypass nginx. |
| `PROXY_DEFAULT_MODEL` | `sonnet` | Model of a request without `model`. The CLI receives it with `--model`. |
| `PROXY_SUBPROCESS_TIMEOUT` | `1800` | Limit of one CLI run (flat) and of one turn (live), in seconds. |
| `PROXY_MAX_REQUEST_BODY` | `33554432` | Body limit of `/v1/messages`, in bytes (32 MiB). A larger body gets 413. The default matches `MAX_UPLOAD_SIZE=32M` of the image, so nginx passes every body that the proxy accepts. |
| `PROXY_LOG_LEVEL` | `INFO` | Filter of the logger: `ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`, case-insensitive. `WARNING` is an alias of `WARN`, `CRITICAL` and `FATAL` are aliases of `ERROR` — the names the Python proxy accepted. |
| `PROXY_STATE_DIR` | `~/.claude-subscription-proxy` | The state directory. The image sets `/claude-config/proxy-state`. |
| `CLAUDE_BIN` | `claude` | The CLI binary the proxy starts. The tests set it to the stub CLI (part 12). |
| `PROXY_SESSION_IDLE_TTL` | `600` | Idle time of a live session, in seconds. An idle session closes without a request in that time. |
| `PROXY_SESSION_HELD_TTL` | `1800` | Time that a live session waits for tool results, in seconds. The proxy alone owns this expiry; the CLI's own timers are off. |
| `PROXY_SESSION_MAX_AGE` | `21600` | Maximum age of a live session, in seconds (6 hours). |
| `PROXY_SESSION_MAX_GLOBAL` | `8` | Cap of all live sessions. A new session first evicts an idle one; without a free slot the request runs flat. |
| `PROXY_SESSION_MAX_PER_CREDENTIAL` | `4` | Cap of the live sessions of one credential. |
| `PROXY_SESSION_MEMORY_RESERVE_MIB` | `512` | Memory that a new live session needs free, in MiB — the admission check of part 5. |
| `PROXY_SESSION_ABORT_GRACE` | `30` | Grace time of "the caller went away", in seconds. The gateway stops waiting at its timeout of 600 s and retries at once; the grace time lets the retry attach to the running turn instead of restarting it. |
| `PROXY_RELAY_BIN` | The running executable | Path of the shim. The shim is the `relay` subcommand of this binary; the tests set the variable to the test binary. |

All limits are initial values for one user.

`PROXY_SESSION_MODE` does not exist in the image: the image serves live mode
only (D34). The variable exists only in builds with the feature `test-stubs`,
where the integration tests set it to `flat`. A set variable in the image is
ignored, with one warning line at start.

The state on the volume, below `PROXY_STATE_DIR`:

| Path | Content |
|---|---|
| `creds/<key>/quota.json` | The quota record of one credential: the subscription window, its reset time, the cost and turns of the session. |
| `creds/<key>/home/` | `CLAUDE_CONFIG_DIR` and `HOME` of the CLI of that credential. One account cannot read the state of another. |
| `creds/<key>/run/<session-id>.sock` | The socket of one live session. The file exists only while the session lives. |

`<key>` is the first 16 hex characters of the SHA-256 of the token. No file
holds a token. When the socket path would be longer than the 107 bytes that a
socket address may use, the sockets move to a short directory below the system
temp directory (`claude-subscription-proxy-<key>/run/`, mode `0700`), with one
warning line; live sessions stay on.

## 5. Operation

### The log lines

The logger writes a time and a level before the message. No line contains a
forwarded header, a header value, or a token.

| Line | Level | Example |
|---|---|---|
| Request | INFO | `-> sonnet cred=0123456789abcdef stream=false msgs=5 sys=2400 tools=25 relay=true` |
| Turn success | INFO | `turn ok mode=live sess=1a2b3c4d turn=3 in=12 out=40 cache_r=45000 cache_w=1800 dur=5.21 relay=true` |
| Turn failure | 429: WARN, 502 and 503: ERROR | `turn fail mode=live sess=1a2b3c4d turn=3 status=502 dur=5.21 detail=claude exit 1 in 0.52s: <evidence>` |

`relay=true` in a success line means the request has tools. `sess` is the
first 8 characters of the session id (`-` in flat mode; a flat run has
`turn=1`). The field names of the request line and of the turn line are a
contract: the report of the acceptance test reads them (part 8).

Session lines:

| Line | Meaning |
|---|---|
| `session open sess=1a2b3c4d cred=0123456789abcdef hint=yes` | A live session started. `hint` says whether the request carried a session header. |
| `session continue sess=1a2b3c4d kind=tool_results hint=no` | The request continued the session (`tool_results` or `user`). |
| `session fall back sess=1a2b3c4d reason=mismatch` | The request did not continue its session. The reason says whether the session closes or stays, and what the request does — see the fallback reasons below. `sess=-` when no session was in play (`cap`, `memory`). |
| `session evict sess=1a2b3c4d reason=ttl` | The housekeeping closed a session. Reasons: `ttl`, `max_age`, `cap`, `memory`. |
| `session lost sess=1a2b3c4d reason=shutdown` | The session ended without a request. Reasons include `exit <code>`, `signal`, `compacted`, `aborted`, `held_ttl`, `unrelayed`, `timeout`, `empty_twice`, `shutdown`. `unrelayed` carries `detail=denied` or `detail=late_call`. |

The fallback reasons — the `reason=` field of `session fall back` — and what
each one does:

| Reason | The session | The request |
|---|---|---|
| `mismatch`, `shape` — no turn runs on the session | closes | a fresh start: a new session when admission accepts, flat mode otherwise |
| `mismatch`, `shape` — a turn runs on the session | stays; the running turn continues | flat mode; no second session opens for one conversation |
| `shape` — the session loop sees a repeat that matches neither the running turn nor the stored response (a newer continuation of the session was accepted in between): a replay | stays | flat mode |
| `dead`, `timeout`, `oversize` | closes | a fresh start; without a waiting request the line is `session lost` instead |
| `cap`, `memory` | none was opened (`sess=-`) | flat mode |

A fresh start runs once: when the falling-back request is itself the first
request of the session that just closed — its own turn fell back — the request
runs in flat mode, and no second new session opens for it (D1).

A response with relay calls writes one line more:
`relay sess=1a2b3c4d calls=2 names=read_file,read_file`.

A 429 turn in live mode writes `turn fail mode=live sess=<id8> turn=<n> status=429`
and then `session lost sess=<id8> reason=exit 0` — the CLI exits 0 on the
proxy's SIGINT — or `reason=signal`; there is no `turn ok` line for such a
turn. Measured twice against the real CLI.

The memory line appears when a request reaches a memory line (below the soft
line nothing is written):

```
memory anon=3100 current=3300 max=4096 sessions=6 action=flat
```

`anon` is the memory of the processes of the container; `current` adds the
page cache; `max` is the container limit. `action`: `evict` (INFO — idle
sessions were evicted), `flat` (WARN — the soft line served the request flat),
`reject` (WARN — the hard line did). The admission rule: a new live session
needs `anon + reserve` below the soft line (75% of the limit); above the hard
line (85%) the request runs flat in any case, and sessions that expect results
are evicted too. Each CLI child carries `oom_score_adj` 500, so the kernel
stops a CLI before it stops the proxy.

Replies, start and shutdown:

- `empty reply - retrying once`, then `reply still empty after one retry`
  (flat mode, WARN): one retry, then the empty answer goes to the caller.
- `empty reply - corrective turn`, then `reply still empty - flat retry`
  (live mode, WARN): one corrective turn; if that stays empty too, the session
  closes (`session lost ... reason=empty_twice`) and the request runs once in
  flat mode, without a retry of its own.
- `claude-subscription-proxy listening on http://127.0.0.1:3456 (model=sonnet, claude=claude, mode=live)`
  (start, INFO).
- `PROXY_SESSION_MODE is ignored: this version serves live mode only - the way back is a revert`
  (start, WARN, only when the variable is set; the image serves live mode
  only).
- `shutdown: the listener stops, the requests in progress have 60 seconds`
  (INFO), then `session lost ... reason=shutdown` per live session, and
  `the shutdown budget of 60 seconds is over: ending the CLIs, exiting` (WARN)
  only when the budget ran out.
- `sockets moved to <directory>: the state path is too long for a socket`
  (WARN, once per credential).

Debug lines (`PROXY_LOG_LEVEL=DEBUG`): `session repeat sess=... running=true|false`
(a repeated request joined the running turn or received the stored response),
`response end sess=... signal=...` (the signal that ended a model response),
`system init mcp_servers=...` (the MCP server statuses the CLI reported),
`match fail sess=... at=<index> why=<role|content|tool_use_id>` (the content
match failed at message `<index>`; written for every live session of the
credential that has the pins of the request and is not a prefix of it,
whatever its stored header value),
`result event sess=<id8 or -> cost_usd=<running total> in=<i> out=<o> cache_r=<r> cache_w=<w>`
(the `result` event of the CLI at the end of a CLI turn: `total_cost_usd` is
a running total, the usage covers the whole CLI turn, and a number the event
does not hold prints `-`; the observation O7 compares these lines with the
`turn ok` lines). Measured: the `out` of a `result event` is larger than the
sum of the `turn ok` lines of the same turn — the field of the `result` event
counts differently; `in`, `cache_r` and `cache_w` match the sums.

### How to read the cache numbers

`in`, `out`, `cache_r` and `cache_w` in a `turn ok` line are token counts the
CLI reports for the model responses of the request:

- `in` — the prompt tokens that were not in the cache. Not reliable through
  the gateway bridge.
- `out` — the output tokens. A placeholder per step, as the CLI documentation
  says.
- `cache_r` — the prompt tokens read from the cache. Reliable.
- `cache_w` — the prompt tokens written to the cache. Reliable.

A healthy live session: the first turn writes the conversation (`cache_w` is
large). Every later turn reads what the previous turns wrote — `cache_r(n)` is
about `cache_r(n-1) + cache_w(n-1)` — and writes only the new content of the
turn (a user message, a tool result, the answer). A healthy flat run is the
opposite: `cache_w` is about the whole conversation on every request, and
`cache_r` stays at the system-plus-tools layer (measured on the Python proxy:
about 21,491 tokens with 25 tools, a read share of about 0.46). The acceptance
test reads these numbers (part 8).

### When a request runs in flat mode

There is no mode switch: the image serves live mode only (D34). A request
runs in flat mode in three cases:

- The request has no tools — titles, summaries, compaction. One-shot calls
  never hold a session slot.
- The request cannot continue its session (a fallback): where the session
  stays, or where no session was opened (`cap`, `memory`), the request runs
  one CLI process, as the Python proxy did. The reasons are in the fallback
  table above.
- The second empty reply of a live session: the request runs once in flat
  mode, without a retry of its own.

### `/health`

```json
{"status":"ok","claude_bin":"claude","default_model":"sonnet","mode":"live","live_sessions":2,"awaiting_results":1}
```

`mode` is always `live` in the image; a build with the feature `test-stubs`
reports the mode the test set. `live_sessions` counts the live sessions in the
registry (a flat run is not in the count); `awaiting_results` counts the live
sessions that wait for tool results. Open, no credential. The proxy listens on
`127.0.0.1:3456` behind nginx; from another container, reach it through nginx
on port 80: `http://claude-subscription-proxy:80/health`.

### `/quota`

The usage snapshot of each credential, keyed by the 16-hex credential key: the
status of the subscription window (`allowed`, `resets_at`, the rate limit
type, the overage state), the cost and the turns of the session window. Open,
no credential. The records live in `creds/<key>/quota.json` on the volume and
survive a redeploy.

## 6. The session header

The proxy needs a stable name for a conversation. The base mechanism works for
every client: each request carries the complete conversation, and the proxy
matches it against the transcript of each session. A session header is an
optional accelerator for clients that send one.

| Rule | Detail |
|---|---|
| Accepted names | `x-litellm-session-id`, `x-session-id`, and any header of the form `x-<vendor>-session-id`. When the request has more than one, the first name of that list wins. |
| Value | An opaque string. The proxy accepts any non-empty value and compares values for equality only; a header with an empty value counts as no header. |
| Effect | The header makes the set of candidates smaller: the proxy first looks at the live sessions of the credential that hold the same value. When the session it names is not a candidate, the proxy ignores the header and matches the content over every session of the credential. |
| Check | The transcript check and the pins confirm the continuation in every case. The header alone never opens or continues a session; a request with the session id of another conversation never continues that conversation. |
| Log | `session open` and `session continue` carry `hint=yes|no`. The value is never in a log line. |

The header reaches the proxy only through the forwarding setting of the
gateway. The gateway configuration `piglet/ai/litellm/config.yaml` in the
`ops` repository (`Neunerlei/ops`) holds this top-level key:

```yaml
model_group_settings:
  forward_client_headers_to_llm_api:
    - claude-sonnet-5-5
    - claude-opus-5-5
```

The list holds model group names, not header names. The setting sends every
client header with a name that starts with `x-` (except `x-stainless*`), plus
`anthropic-beta*`, and never sends `x-litellm-api-key`. This is why the Bearer
token wins over `x-api-key` (part 3). The gateway reads `config.yaml` at
start, so the setting needs a redeploy of the gateway. The check after the
deploy: the lines `session open ... hint=yes` in the log of the proxy.

As a side benefit, the gateway groups its own logs by conversation when a
client sends a session header.

## 7. Rollback

v2 has no mode switch (D34): there is no "live mode off". Two ways back:

- The previous v2 image. Pin its tag in the compose file in the `ops`
  repository (`piglet/ai/claude-subscription-proxy/docker-compose.yml`) and
  deploy. The tags are `sha-<short sha>` and `v<version>` (part 9), and the
  pipeline keeps the five most recent images.
- The Python proxy. Its code is kept in
  `history/claude-subscription-proxy-python/` on the machine of the author
  (`history/` is ignored by Git, so only where the author works); it was
  the production service until v2. Nothing in this repository builds it: build it again from that
  directory to deploy it.

The volume stays: the named volume `litellm_claude_proxy_config` is not
removed by a deploy. The `quota.json` files are compatible.
The Python proxy ignores the `run/` directory of the live session sockets. The
live sessions themselves live only in the memory of the proxy: every deploy
ends them, and each request afterwards is a fresh start. The cost is one cache
write, never a wrong answer.

## 8. The checks against the upstream

The design rests on facts from the CLI documentation that only a real run can
confirm. The checks run against the deployed service on piglet: the control
run of the acceptance test runs before the push, against the Python proxy in
production; the live run and the probes run after the deploy. The checks
against the real CLI ran locally on 2026-12-17, and the acceptance test passed
there with a local stand-in as the control ("What was measured locally"
below); still open are the control run against the Python proxy and the
checks through the gateway chain on piglet (see [Status](#status)).

### The acceptance task

The task forces ten sequential tool calls, one call per request.

1. Create a directory with ten files `step01.txt` to `step10.txt`. Each file
   `stepNN.txt` contains: `Step NN of 10. Marker: <run-id>-NN. Next: read
   step<NN+1>.txt. Make one tool call, then report the marker of that step.`
   `step10.txt` ends with: `Now answer with the list of all ten markers.`
2. Start a new OpenCode session with the prompt: `Read <dir>/step01.txt and do
   exactly what each file says. Make one tool call at a time. Do not read a
   file before its step.`
3. Each run gets a new run id, so the response cache of the gateway cannot
   answer a repeated run without the proxy.
4. Run the task twice through the real chain (client → gateway → proxy →
   CLI): the **control run** against the Python proxy in production — the
   behavior of today — **before the push**, and the **live run** against v2
   after the push. Same day, same model, same task, a new run id each.

Export the log of the Python proxy before the push and the log of v2 after
the deploy (`docker logs <container> > <name>.log`, or from the Dokploy UI)
and run the report:

```text
python3 probes/acceptance_report.py --log <live log> --control <log of the Python proxy> [--tolerance <tokens>] [--json]
```

The control file holds the turn lines of the Python proxy:
`relay: <n> tool call(s) captured in <s>s, CLI killed: <names> (in=<i> out=<o> cache_r=<r> cache_w=<w>)`
for a step, `non-stream OK in <s>s (...)` or `stream OK in <s>s (...)` for
the final answer. The report reads them the same way. The report prints one
row per step (`turn`, `in`, `out`, `cache_r`, `cache_w`, the margin of
criterion 1), the aggregate read share, the result of criterion 2, and `PASS`
or `FAIL` (exit code 0 or 1). The three criteria, over steps 2 to 10 of the
live run:

1. `cache_r(n) >= cache_r(n-1) + cache_w(n-1) - 1000` — the content that step
   n−1 wrote to the cache is read by step n.
2. The sum of `cache_w` over the live steps is below 0.5 times the same sum of
   the control run — the cache writes carry the new content of a step, not the
   history.
3. `sum(cache_r) / (sum(cache_r) + sum(cache_w)) >= 0.75` — the read share
   (flat today: about 0.46).

The tolerance of criterion 1 is an initial value. The record of the run goes
into `ideas/v2-rust-live-sessions/research/upstream-checks-<date>.md`.

### What was measured locally

A local pre-check on 2026-12-17 ran the acceptance task against the real CLI
2.1.345 inside the production image. The control was the flat log of the same
image — a stand-in; the real control run is the Python proxy before the push.
The report passed with all three criteria (the record:
`ideas/v2-rust-live-sessions/research/upstream-checks-local-2026-12-17.md`).
The `turn ok` numbers of the two runs, in compact form:

| Run | `cache_r` over the steps | `cache_w` over the steps |
|---|---|---|
| Live, one session over the eleven requests | 3219 after the first turn, then about +111 per turn, up to 4319 | 3219 on the first turn, then about 111 per turn |
| Flat control | fixed at 2009 from the second step on | grows with the conversation, up to 2589 |

The live cache writes of steps 2 to 10 are about 7% of the flat run's (1100
against 15204); the read share is 0.968. The real CLI sends its `tools/call` a
few milliseconds before `message_stop`, at the end of its block — a position
nothing controls; the rules of the proxy take it into account (the quiet
period of D32, rule 7 of the matching rule).

### The probes

`probes/upstream_checks.py` is a small client of the gateway (Python 3,
standard library only). It executes no tool; it sends fixed results. The
virtual key comes from the environment and is never printed:

```text
python3 probes/upstream_checks.py --base-url https://ai.datenknoten.eu --key-env <NAME> two-calls
python3 probes/upstream_checks.py --base-url https://ai.datenknoten.eu --key-env <NAME> two-turns
python3 probes/upstream_checks.py --base-url https://ai.datenknoten.eu --key-env <NAME> big-result 60000
python3 probes/upstream_checks.py --base-url https://ai.datenknoten.eu --key-env <NAME> big-result 600000
python3 probes/upstream_checks.py --base-url https://ai.datenknoten.eu --key-env <NAME> error-result 40000
```

| Command | Check | Done when |
|---|---|---|
| `two-calls` | P8: two tool calls in one response reach the caller, in live mode and in flat mode. | Both calls arrive; the log has no `unrelayed` line. |
| `two-turns` | P1: several user turns in one process. | One `session open`, a `session continue`, and `turn ok mode=live` with `turn=1` and `turn=2`, same `sess=`. |
| `big-result 60000` | P7 | The session continues. |
| `big-result 600000` | P7 | `session fall back ... reason=oversize`, and the answer arrives. |
| `error-result 40000` | P7 | The session continues, and the model reports the error. |

Both probe scripts are not in the image; they run on any machine with
Python 3.

## 9. The image

`Dockerfile` and `.github/workflows/release.yml` hold the details. This part
gives the shape.

### The two stages

| Stage | Base image | Content |
|---|---|---|
| Builder | `rust:1.97-slim-trixie` | `cargo build --release --locked`. The dependency layer is built first from `Cargo.toml` and `Cargo.lock` with a stub `src/`, so a change of the sources recompiles the crate only. The builder must be Debian 13 (trixie), like the runtime base image, because the binary links against the builder's C library. |
| Runtime | `neunerlei/nginx:1.31` | The CLI and the proxy binary at `/usr/local/bin/claude-subscription-proxy`. nginx serves port 80 in proxy mode and forwards to the binary, which runs in the same container under Supervisor through `PROXY_APP_COMMAND=/usr/local/bin/claude-subscription-proxy` on `127.0.0.1:3456`. |

Why this runtime: the service images of the author are one family
(`neunerlei/nginx`, `neunerlei/python-nginx`, and more), and the variables of
an image reconfigure it — the service needs no image logic of its own. The
binary needs no runtime toolchain: the builder produces it, and the runtime
stage is the plain nginx image. The proxy stays on the loopback interface;
nginx is the only way in.

`rust-toolchain.toml` stays out of the builder on purpose: in the image,
rustup would read it and download a second toolchain. The build runs two smoke
tests: the `relay` subcommand without a socket path prints its usage line on
stderr with exit code 2, and `claude --version` matches the pinned version.

The image sets its own defaults:

| Variable | Value | Meaning |
|---|---|---|
| `PROXY_HOST` | `127.0.0.1` | The proxy binds the loopback interface. |
| `PROXY_STATE_DIR` | `/claude-config/proxy-state` | The state on the volume. |
| `CLAUDE_CONFIG_DIR` | `/claude-config` | The root of the state volume. |
| `USER_OWNED_DIRECTORIES` | `/claude-config` | The entrypoint of the base image creates the directory of the state volume and hands it to `www-data`. The old entrypoint hook of this image is gone. |
| `MAX_UPLOAD_SIZE` | `32M` | The body limit of nginx; it matches the default of `PROXY_MAX_REQUEST_BODY`. |
| `NGINX_PROXY_READ_TIMEOUT`, `NGINX_PROXY_SEND_TIMEOUT` | `1900s` | nginx waits for the proxy longer than one CLI turn can take (`PROXY_SUBPROCESS_TIMEOUT` is 1800 seconds). |

The image holds no credential: the token rides with each request.

### The three pins

| Pin | Value | How to change it |
|---|---|---|
| The CLI | `2.1.345-1` (`ARG CLAUDE_CODE_VERSION` in the Dockerfile) | Edit the `ARG`. The build stops when the apt repository does not hold the version. A new CLI version needs a new run of the checks against the upstream (part 8), because it can change the events, the permission gate or the timers of the CLI. |
| The runtime base | `neunerlei/nginx:1.31` | Edit the second `FROM` line. |
| The builder base | `rust:1.97-slim-trixie` | Edit the first `FROM` line. The Debian version of the builder must match the runtime's: the binary links against the C library of the builder. |

The CLI is installed from Anthropic's signed apt repository, stable channel,
with a fingerprint check of the signing key in the build. Production runs CLI
2.1.326 or later today and the dev machine runs 2.1.278 — the pinned version
is newer than both, one more reason the checks run before live mode is
trusted.

### The pipeline

`.github/workflows/release.yml` runs on pull requests to `main`, and on
nothing else: not on a push, not on a tag, not by hand. An open pull request
runs the gates. A merged pull request makes a release (D36). Three jobs:

| Job | What it does |
|---|---|
| `test` | The five gates of part 12, on the runner. An open pull request: on its merge ref. A merged one: on `main`. |
| `release` | Runs after a merge only. The action `TriPSs/conventional-changelog-action` reads the commits since the last tag and bumps the crate version in `Cargo.toml`. The hook `.github/scripts/sync-cargo-lock.js` copies the version into `Cargo.lock`, because each build runs with `--locked`. Then the job builds the image for `linux/amd64`, pushes it, pushes the release commit `chore(release): v<version> [skip ci]` with its tag `v<version>` to `main`, and opens the GitHub release with the changelog. |
| `remove-old-images` | Removes old images; the five most recent stay. |

The version follows the Conventional Commits specification, through the
preset `conventionalcommits` of the action:

| The merge has a commit with | The version | Example from 2.1.0 |
|---|---|---|
| `!` after the type, or a `BREAKING CHANGE:` footer | A new major version | 3.0.0 |
| The type `feat` | A new minor version | 2.2.0 |
| The type `fix` or `perf` | A new patch version | 2.1.1 |
| None of these (`docs`, `chore`, `ci`, `refactor`, a merge commit) | No release: the job `release` skips its steps | — |

With a squash merge, the title of the pull request is the commit message, so
the title follows the specification too. The workflow names the preset
because the default preset `angular` of the action reads no `!`: measured
with v6.5.0, a merge with `feat!:` alone made no release.

The release commit and its tag reach `main` after the image. A failed image
build thus leaves nothing on `main`, and "Re-run failed jobs" starts from a
clean state. A second merge that waits for a running release finds the
release commit of the first one and skips: its commits are part of that
release.

The pipeline reads no secret: the `GITHUB_TOKEN` of the run makes the commit,
the tag, the image and the GitHub release.

The image is `ghcr.io/neunerlei/claude-subscription-proxy`. Its tags:
`v<version>`, `latest`, and `sha-<short sha>` of the release commit. The
package is public, so the compose file in the `ops` repository pulls it
without a registry login.

The pipeline deploys nothing. Dokploy deploys the compose file of `ops` on a
push that touches the service directory, and a new image in the registry is
not such a push. To run a new version: redeploy the service in Dokploy, or
pin `v<version>` in the compose file and push `ops`.

## 10. The plugin example

A client that sends a session header makes the session lookup narrower. The
example below is an OpenCode plugin that stamps the session id of the main
conversation onto every gateway request. It is an **example, not a part of the
product**: not everyone uses OpenCode, and the proxy works without the header —
the content match is the base (part 6).

Location: `.opencode/plugins/<name>/index.ts`, on the machine of the client.
OpenCode loads the directory automatically. The hook:

```ts
await ctx.session.hook("http.request", (event) => {
  event.request.headers.set("x-litellm-session-id", event.sessionID)
})
```

The hook fires for the requests of the main conversation and for the side
requests. `event.kind` is `primary`, `compaction`, `title` or `generate`.
Stamp only `kind === "primary"`: the side requests are one-shot calls without
a conversation to continue, and they always run flat (part 2).

## 11. Rust concepts

The code comments explain each concept at the place where the code uses it.
This table collects the concepts and names the file that uses each one.

| Concept | What it is | The file that uses it |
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

`unsafe` appears only where a system call needs it: `pre_exec` and the signals
in `cli.rs`, the `poll` loop in `shim.rs`, `geteuid` in `relay.rs`. Each block
carries a `SAFETY` comment that states the rule.

## 12. Development

### The layout of the repository

```
claude-subscription-proxy/
├── Cargo.toml  Cargo.lock  rust-toolchain.toml
├── Dockerfile  .dockerignore
├── README.md                       this file
├── AGENTS.md                       the entry point for coding agents in this repository
├── .github/workflows/release.yml   the pipeline (part 9)
├── .github/scripts/sync-cargo-lock.js   the hook of the release: the new version in Cargo.lock
├── container/custom/               the nginx snippet that the image bakes in
├── src/            the library, the server binary, the relay subcommand, the stub CLI
├── tests/          the integration tests
├── probes/         the report of the acceptance test and the client of the gateway
├── ideas/v2-rust-live-sessions/   the idea, the plan, the research records, the build log
└── history/        the Python proxy and the first Rust draft; not built; ignored by Git (history/.gitignore), so only on the machine of the author
```

The build is a library (`src/lib.rs`) with a thin binary (`src/main.rs`): the
server, and the `relay` subcommand as the shim. The integration tests use the
library.

| Module | Concern |
|---|---|
| `config.rs` | Every `PROXY_*` variable in one struct; validation at start. |
| `error.rs` | The six error bodies as one type (`ApiError`). |
| `auth.rs` | The Bearer token and `x-api-key`, the prefix check. |
| `credentials.rs` | The credential registry, the quota record, the state directories. |
| `anthropic.rs` | The request and response types, the synthetic SSE, the model list. |
| `transcript.rs` | The messages of a request as the first user line. |
| `matching.rs` | Canonical JSON, hashes, the match view, the candidate selection. |
| `cli.rs` | The process start, the environment, the event reader, the failure classifier. |
| `session.rs` | The `Session` type, the states, the registry, the session loop, the limits. |
| `relay.rs` | The tool relay: `tools/list`, the name map, the result buffer, the sockets. |
| `shim.rs` | The `relay` subcommand: the pipe between CLI and socket. |
| `memory.rs` | The cgroup reader and the admission rule. |
| `routes.rs` | The handlers and the flow of a request. |
| `bin/stub_claude.rs` | The stub CLI for tests (feature `test-stubs`). |

### The gates

A change is complete when these commands pass without a message:

```text
cargo fmt --check
cargo clippy --locked --all-targets --features test-stubs -- -D warnings
cargo test --locked --features test-stubs
cargo test --locked --lib
cargo build --release --locked
```

The feature `test-stubs` builds the stub binary; the release build does not
have the feature. The variable `PROXY_SESSION_MODE` exists only in builds with
this feature: the integration tests set it to `flat` to force the flat path.
`cargo test --locked --lib` runs the library tests in the build without the
feature `test-stubs` — the production configuration (D34), the one the image
ships. `Cargo.lock` is committed, and every build uses `--locked`.

### The stub CLI

`stub-claude` speaks the protocol of the real CLI without a model and without
a credential. The tests start it through `CLAUDE_BIN`; a JSON script in the
variable `STUB_SCRIPT` steers every scenario. The short form of its script
keys:

| Key | Effect |
|---|---|
| `runs`, `state_file` | A list of run entries; the n-th start of the stub uses the n-th entry (the counter lives in `state_file`); the last entry repeats. |
| `live` | `true` switches the live mode on: stdin is read line by line, one turn per line. Default flat. |
| `mcp` | `false` turns the MCP handshake off. Default on when the command line carries `--mcp-config`. |
| `exit_code` | The exit code of the run (flat) or of a natural end (live). |
| `record_answers` | Path (live): every JSON-RPC answer the stub receives from the proxy, one line each. |
| `lines`, `blocks` | The stdout events: pre-encoded `lines`, or built from `blocks` (with `assistant_events` per block or per response, and `stream_order`). |
| `tools_call`, `call_between_lines` | Flat mode: the `tools/call` goes out after all lines, or after line n. |
| `sleep_before_ms`, `sleep_after_ms`, `sleep_ms` | The delays; a long sleep imitates the frozen CLI. |
| `steps` | Live mode: one step per model response; a step with relay calls chains into the next step when every answer arrived. |
| `tools_calls`, `parallel`, `identical` | Live step: the relay calls of the step, dispatched in parallel or one at a time, optionally identical. |
| `denied` | Live step: the CLI denies the calls — a `user` event with error results, no `tools/call`. |
| `compact_boundary` | Live step: the compaction event is written before the response. |
| `hang`, `exit_code` | Live step: a frozen CLI, or a CLI that dies before the step answers. |
| `user_result_echo` | Live step: the echo of the delivered results (default on). |
| `init` | Live step: replaces the fields of the `system/init` event. |

The complete list with the exact behavior is the doc comment of
`src/bin/stub_claude.rs`.

### The kinds of tests

| Kind | Place | Content |
|---|---|---|
| Unit tests | In the module files, under `#[cfg(test)]` | The ported tests of the Python behavior and each pure function. |
| Integration tests | `tests/` | The real server in the test process, the real `relay` subcommand, the stub CLI as `CLAUDE_BIN`. Files: `endpoints.rs`, `flat_relay.rs`, `live_flow.rs`, `live_sessions.rs`, `relay_binary.rs`, `shim.rs`, with `common/mod.rs`. |
| Checks after the deploy | `probes/` | The acceptance report and the client of the gateway (part 8). |

### The probes

`probes/acceptance_report.py` reads proxy logs and evaluates the criteria of
the acceptance test (part 8). `probes/upstream_checks.py` is the client of the
gateway for the checks P1, P7 and P8. Both are Python 3, standard library
only, and not in the image (`.dockerignore` names the directory).

### Local verification

On a development machine:

```text
cargo fmt --check
cargo clippy --locked --all-targets --features test-stubs -- -D warnings
cargo test --locked --features test-stubs
cargo test --locked --lib
cargo build --release --locked
docker build -t claude-subscription-proxy:local .
docker run -d --name claude-proxy-local -p 127.0.0.1:8080:80 -v claude-proxy-local:/claude-config claude-subscription-proxy:local
curl -fsS http://127.0.0.1:8080/health
docker rm -f claude-proxy-local
docker volume rm claude-proxy-local
```

`/health` needs no credential. The container port is 80: nginx answers it and
forwards to the proxy on the loopback interface. The `test` job of the
pipeline runs the same five gates on the runner (part 9).

The deployment builds nothing in this repository. A merged pull request runs
the pipeline: it makes the version, pushes the image and opens the GitHub
release (part 9). It deploys nothing. Dokploy runs the compose file of the
`ops` repository (`piglet/ai/claude-subscription-proxy/docker-compose.yml`),
which pulls the image. The operational variables of the service ride with
that compose file.
