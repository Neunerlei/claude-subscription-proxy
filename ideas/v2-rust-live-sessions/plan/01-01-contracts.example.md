# 1.1. Contract examples

These examples show the exact bodies, streams and texts of the contracts. They
are not complete implementations. Field names and values are load-bearing.

## Error bodies

Status 401, no credential:

```json
{"type":"error","error":{"type":"authentication_error","message":"missing credential: send the subscription token as 'Authorization: Bearer <token>' (or 'x-api-key') - an sk-ant-oat* OAuth token (claude setup-token)"}}
```

Status 401, a credential with another prefix:

```json
{"type":"error","error":{"type":"authentication_error","message":"credential rejected: expected an Anthropic OAuth token (sk-ant-oat*). A placeholder value here usually means the LiteLLM deployment for this proxy still carries a dummy api_key instead of the real token"}}
```

Status 400:

```json
{"type":"error","error":{"type":"invalid_request_error","message":"invalid JSON body"}}
{"type":"error","error":{"type":"invalid_request_error","message":"messages array required"}}
```

Status 413:

```json
{"type":"error","error":{"type":"request_too_large","message":"request body exceeds 33554432 bytes"}}
```

The number is the value of `PROXY_MAX_REQUEST_BODY`.

Status 429. The body has `request_id`:

```json
{"type":"error","error":{"type":"rate_limit_error","message":"claude exit 1 in 0.52s: {\"type\":\"rate_limit_event\",\"rate_limit_info\":{\"status\":\"rejected\"}}"},"request_id":"req_5f0c9b7e4a2d4c6b8e0f1a2b"}
```

```text
x-should-retry: true
retry-after: 3599
```

`retry-after` is present only when the quota record knows the reset time.

Status 502:

```json
{"type":"error","error":{"type":"upstream_error","message":"claude exit 1 in 0.52s: <no output>"}}
```

The detail text has the form `<prefix> in <seconds>s: <evidence>`. The proxy
cuts the evidence to 300 characters. Without evidence the proxy writes
`<no output>`.

## Request: what the proxy reads

```json
{
  "model": "sonnet",
  "max_tokens": 1024,
  "system": [{"type": "text", "text": "You are terse."}, {"type": "text", "text": "Answer in German."}],
  "messages": [{"role": "user", "content": "Say hi in one word."}],
  "tools": [{"name": "read", "description": "Read a file", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}],
  "tool_choice": {"type": "auto"},
  "temperature": 0.2,
  "stream": false
}
```

The proxy uses `model`, the two text parts of `system` (joined with two
newlines), `messages`, the three fields of the tool, and `stream`. The proxy
ignores `max_tokens`, `tool_choice` and `temperature`.

## Response, non-stream

```json
{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"I'll check."},{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"/etc/hostname"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":21491,"cache_read_input_tokens":0,"output_tokens":5}}
```

- `stop_reason` is `tool_use` when the content has a `tool_use` block. It is
  `end_turn` without a `tool_use` block. The CLI sends `null`.
- The tool name is the original name of the request. The proxy removes the
  prefix `mcp__relay__` on the way back.

## Response, synthetic SSE

The request has `stream: true` and tools. The proxy sends the complete message
as a stream. The `index` of a block is its position in the content array.

```text
event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":21491,"cache_read_input_tokens":0,"output_tokens":5}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"I'll check."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"/etc/hostname\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"input_tokens":10,"cache_creation_input_tokens":21491,"cache_read_input_tokens":0,"output_tokens":5}}

event: message_stop
data: {"type":"message_stop"}

```

- The response headers are `content-type: text/event-stream`,
  `cache-control: no-cache` and `connection: keep-alive`.
- The proxy emits `text` blocks and `tool_use` blocks. It does not emit other
  block types in the stream. This is the behavior of today.

Failure after the first byte of a passthrough stream:

```text
event: error
data: {"type":"error","error":{"type":"upstream_error","message":"claude exit 1: <stderr text, 300 characters> or <empty>"}}
```

## Lines on the stdin of the CLI

One line per user turn. Each line is one JSON object and one newline.

The first user turn of a session. Flat mode uses the same line:

```json
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"=== Previous conversation ===\nUSER: read /etc/hostname\nASSISTANT: I'll check.\nTOOL CALL {\"name\": \"read\", \"input\": {\"path\": \"/etc/hostname\"}}\n=== End previous conversation ===\n\n=== Current user message ===\nTOOL RESULT: laptop-3-1\nnow summarize\n=== End current user message ===\n\nReply to the current user message. If you need any information from the client's machine, call one of the available tools - the result is delivered to you next turn as a TOOL RESULT entry. Never invent or assume a result you have not received."}]}}
```

The text inside the content block is the text of today, byte for byte. The
JSON envelope of this example has no spaces; the line of today has spaces
after the colons. The CLI parses the line, so the spaces do not matter. The
first line has no field `parent_tool_use_id`. The two later lines follow the
stdin format of the idea.

A new user message of a live session:

```json
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"What is in step02.txt?"}]},"parent_tool_use_id":null}
```

The corrective turn of a live session:

```json
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Your last reply was empty. Answer again."}]},"parent_tool_use_id":null}
```

## Text for the model

The proxy adds one instruction block to the system prompt when the request has
tools. The model sees no proxy mechanics in the text.

Flat mode, the text of today:

```text
## Tool use

The tools available in this session are provided and executed by the client
that started it - they run on the client's machine, not locally. When you
call one, the session pauses and the result is delivered to you in your next
turn as a TOOL RESULT entry in the transcript; you cannot know it before
then.

Earlier TOOL CALL entries in the transcript are your own previous calls, and
their TOOL RESULT entries are what the client actually returned. Never
simulate, guess or narrate a result you have not received in that form - if
you have not received it, call the tool, or say so.
```

Live mode. Decision of this plan: live mode has its own text, because a result
does not arrive as a transcript entry:

```text
## Tool use

The tools available in this session are provided and executed by the client
that started it - they run on the client's machine, not locally. When you
call one, the session pauses until the client returns the result; you cannot
know it before then.

The tool results you receive are what the client actually returned. Never
simulate, guess or narrate a result you have not received - if you have not
received it, call the tool, or say so.
```

The corrective turn:

```text
Your last reply was empty. Answer again.
```

## `GET /health`

```json
{"status":"ok","claude_bin":"claude","default_model":"sonnet","mode":"live","live_sessions":2,"awaiting_results":1}
```

`live_sessions` counts the live sessions in the registry. `awaiting_results`
counts the live sessions in the state `AwaitingResults`.

## `GET /quota`

```json
{"credentials":{"0123456789abcdef":{"status":"allowed","resets_at":0,"rate_limit_type":null,"overage_status":null,"is_using_overage":false,"session_cost_usd":1.25,"session_turns":42,"session_started_at":1797000000.0,"last_event_at":1797000123.0,"config":{"session_window_s":18000}}}}
```

## `GET /v1/models`

```json
{"data":[{"id":"opus","type":"model","display_name":"opus","created_at":"2026-01-01T00:00:00Z"},{"id":"sonnet","type":"model","display_name":"sonnet","created_at":"2026-01-01T00:00:00Z"},{"id":"haiku","type":"model","display_name":"haiku","created_at":"2026-01-01T00:00:00Z"}],"has_more":false,"first_id":"opus","last_id":"haiku"}
```
