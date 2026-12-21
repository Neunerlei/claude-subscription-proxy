# 1.1. Contracts and stability

## Contract: what is stable

The contracts in this file are the surface that other systems depend on.
These systems are the gateway, the clients behind the gateway, the CLI, and
the operation of the container. A change to a contract needs a new plan. The
behavior behind each contract is in the section files.

- The HTTP surface: five endpoints, one authentication rule, six error bodies.
- The variables: names and defaults of the kept variables.
- The state layout on the volume.
- The service name and the volume name. The port that the gateway uses is 80
  (D35).
- The isolation of the CLI: flags, environment and working directory.
- The log lines that the report of the acceptance test reads.

Examples of every body and stream: [01-01-contracts.example.md](01-01-contracts.example.md).

## HTTP surface

| Method and path | Credential | Purpose |
|---|---|---|
| `POST /v1/messages` | Required | One request of the Anthropic Messages API. Stream or non-stream, with or without tools. |
| `GET /v1/models` | Required (shape only) | The static list of the model aliases. |
| `GET /v1/models/{model_id}` | Required (shape only) | One model of the list. The proxy returns the path parameter as the id. |
| `GET /health` | None | The status of the proxy. |
| `GET /quota` | None | The usage snapshot of each credential. |

- The proxy serves Anthropic format only. It has no OpenAI-compatible endpoint.
- The gateway is the only caller. The proxy accepts no other front door.
- The body limit is `PROXY_MAX_REQUEST_BODY` bytes. A larger body gets status 413.

## Authentication

| Rule | Detail |
|---|---|
| Source of the token | `Authorization: Bearer <token>`. The prefix match ignores case. Without a Bearer token: the `x-api-key` header. |
| Precedence | A Bearer token wins over `x-api-key`. The proxy reads `x-api-key` only without a Bearer token. |
| Accepted value | The token starts with `sk-ant-oat`. Every other value gets 401. |
| Use of the token | The token becomes the variable `CLAUDE_CODE_OAUTH_TOKEN` of the CLI. The proxy writes it nowhere. |
| Message | The 401 message never contains the token. |
| Open endpoints | `/health` and `/quota` need no credential. |
| Texts | The two 401 messages of v2 do not name the API key. Reason: Decisions, question 8. |

Reason for the precedence: the gateway forwarding setting sends every `x-`
header of a client, including the `x-api-key` of the client. The Bearer token
is the credential of the gateway deployment. See
[04-06-conversation-id.md](04-06-conversation-id.md).

Reason for the accepted value: v2 accepts subscription tokens only. A metered
key goes from the gateway directly to Anthropic (Decisions, question 8).

## Request body of `/v1/messages`

| Field | Use |
|---|---|
| `model` | String. The CLI receives it with `--model`. An absent or empty value gives `PROXY_DEFAULT_MODEL`. |
| `system` | A string, or an array of text blocks. The proxy joins the text parts with two newlines. |
| `messages` | Array. An empty array gets 400. |
| `tools` | Array. The proxy reads `name`, `description` and `input_schema` of each entry. |
| `stream` | Boolean. An absent value is `false`. |

The proxy ignores every other field: `max_tokens`, `metadata`, `stop_sequences`,
`temperature`, `top_k`, `top_p`, `tool_choice`, `thinking`, and unknown fields.
The CLI decides these values. This is the behavior of today.

## Error bodies

| Status | `error.type` | When | Extra |
|---|---|---|---|
| 401 | `authentication_error` | No credential, or a credential with another prefix. | |
| 400 | `invalid_request_error` | The body is not JSON: message `invalid JSON body`. `messages` is empty: message `messages array required`. | |
| 413 | `request_too_large` | The body is above the limit. | Decision of this plan: the body is an Anthropic-style error. Today the body is a text of the web server. |
| 429 | `rate_limit_error` | The subscription usage is exhausted. | Headers `x-should-retry: true` and `retry-after` (seconds, when known). Body has `request_id`. |
| 502 | `upstream_error` | Every other failure of the CLI. | |
| 503 | `api_error` | A flat run cannot start its CLI process. Message: `claude could not start: <error of the operating system>`. | Header `retry-after: 5`. |

- Every error body has the shape `{"type":"error","error":{"type":..., "message":...}}`.
- The order of the checks is: authentication, body limit, JSON body, `messages`.
- After the first byte of a stream, a failure is an SSE event `error`, not an HTTP status.

## Responses

| Request | Response |
|---|---|
| Non-stream | The assistant message of the CLI as JSON. `stop_reason` is `tool_use` or `end_turn`. |
| `stream: true` without tools | The `stream_event` events of the CLI, sent as SSE when they arrive. |
| `stream: true` with tools, or any live request | Synthetic SSE from the complete message: `message_start`, one block per content block, `message_delta`, `message_stop`. |

## Variables

| Variable | Default | Status |
|---|---|---|
| `PROXY_PORT` | `3456` | Kept. |
| `PROXY_HOST` | `127.0.0.1` | Kept. The image sets it. The proxy listens on the loopback of its container only; nginx is the listener that the gateway reaches (D35). |
| `PROXY_DEFAULT_MODEL` | `sonnet` | Kept. |
| `PROXY_SUBPROCESS_TIMEOUT` | `1800` | Kept. In live mode it applies to one turn. |
| `PROXY_MAX_REQUEST_BODY` | `33554432` | Kept. |
| `PROXY_LOG_LEVEL` | `INFO` | Kept. Values: `ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`, case-insensitive. The names of the Python proxy are aliases: `WARNING` is `WARN`; `CRITICAL` and `FATAL` are `ERROR`. |
| `PROXY_STATE_DIR` | `~/.claude-subscription-proxy` | Kept. |
| `CLAUDE_BIN` | `claude` | Kept. |
| `PROXY_SESSION_IDLE_TTL` | `600` | New. Seconds. |
| `PROXY_SESSION_HELD_TTL` | `1800` | New. Seconds. |
| `PROXY_SESSION_MAX_AGE` | `21600` | New. Seconds. |
| `PROXY_SESSION_MAX_GLOBAL` | `8` | New. |
| `PROXY_SESSION_MAX_PER_CREDENTIAL` | `4` | New. |
| `PROXY_SESSION_MEMORY_RESERVE_MIB` | `512` | New. Decision of this plan. The check after the deploy sets the value. |
| `PROXY_SESSION_ABORT_GRACE` | `30` | New. Seconds. Decision of the author on 2026-12-16. |
| `PROXY_RELAY_BIN` | Path of the running executable | New. Decision of this plan. Tests set it to the test binary. |

- `PROXY_SESSION_MODE` exists only in builds with the feature `test-stubs` (D34):
  the integration tests force flat mode with it. The image serves live mode only;
  a set variable is ignored with one warning line at start.
- `PROXY_TOOL_MODE`, `PROXY_MCP_RELAY_SCRIPT` and `PROXY_MCP_RELAY_PYTHON` do
  not exist in v2. v2 has one tool path, and the shim is a subcommand of the
  binary.
- An invalid value stops the proxy at start with an error line. The proxy does
  not guess a value.

## State layout

`<STATE_DIR>` is `/claude-config/proxy-state` in the container.

| Path | Content |
|---|---|
| `<STATE_DIR>/creds/<key>/quota.json` | The quota record of one credential. Same fields as today. |
| `<STATE_DIR>/creds/<key>/home/` | `CLAUDE_CONFIG_DIR` and `HOME` of the CLI of that credential. |
| `<STATE_DIR>/creds/<key>/run/<session-id>.sock` | New. The socket of one live session. The file exists only while the session lives. |

- `<key>` is the first 16 hex characters of the SHA-256 of the token.
- Exception D26: when the path below the state directory is too long for a
  socket, the sockets live below the temp directory of the system, in
  `claude-subscription-proxy-<key>/run/` (mode `0700`, owned by the proxy).
- The layout below the volume stays. A rollback to the Python proxy keeps the
  volume. The Python proxy ignores the `run/` directory.
- No file holds a token.

## Service name, port and volume

The proxy listens on `127.0.0.1:3456` inside its container. nginx serves
port 80 and forwards to it. The gateway uses port 80 in `api_base` (D35).

| Item | Value | Rule |
|---|---|---|
| Compose service | `claude-subscription-proxy` | Do not change. The gateway uses the name as host. |
| Port of the service | `80` | nginx serves it. D35 changed the port in `api_base` from 3456 to 80. |
| Proxy listener | `127.0.0.1:3456` | Inside the container only. The image sets `PROXY_HOST=127.0.0.1`. |
| Volume | `claude_proxy_config`, name `litellm_claude_proxy_config`, at `/claude-config` | Do not change. |

## Isolation of the CLI

| Rule | Reason |
|---|---|
| The flags of the argv in [04-02-behavior-parity.md](04-02-behavior-parity.md) stay complete. | Each flag removes a part of the environment of a person. Without the flags, the model inherits hooks, MCP servers and settings. |
| The proxy uses `--append-system-prompt`, never `--system-prompt`. | The content is added to the base prompt of the CLI. `--system-prompt` replaces protocol parts of the CLI. |
| The working directory of the CLI is `/tmp`. | The CLI puts its working directory into the first user message. The directory of a credential must not reach the model. |
| `CLAUDE_CONFIG_DIR` and `HOME` point into the directory of the credential. | One account cannot read the state of another account. |

## Log lines

The report of the acceptance test reads two lines: the request line and the
turn line. Their field names are a contract. The formats are in
[04-09-observability.md](04-09-observability.md).

| Rule |
|---|
| Do not change the field names of the request line and of the turn line. |
| Add new fields at the end of a line. |
| No log line contains a forwarded header or a token. |
