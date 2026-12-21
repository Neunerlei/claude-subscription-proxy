# 4.2. Behavior that v2 keeps

## Contract

The behavior in this file is the behavior of today's Python proxy. v2 is a new
product, but its callers do not change. The gateway, the clients and the CLI
must see the same behavior.

- v2 keeps the behavior of this file in flat mode and as the base of live mode.
- The Python proxy is a reference for behavior only. v2 does not copy its code.
- The 22 tests of `test_proxy.py` that remain are the checklist.
- `PROXY_TOOL_MODE` and the tag protocol do not exist in v2 (Decisions, question 7).
- The confabulation guard does not exist in v2 (Decisions, question 9).

Source: Part 2 of `IDEA.md`, `proxy.py` at commit `0588904`, `test_proxy.py`.

## Order of the checks

1. Authentication. A failure gives 401.
2. Body limit. A larger body gives 413.
3. JSON body. A failure gives 400 `invalid JSON body`.
4. `messages` is not empty. A failure gives 400 `messages array required`.

Today the proxy creates the directory of the credential after the authentication, before the body checks. v2 keeps this order.

## Body limit and system prompt

| Rule | Detail |
|---|---|
| Body limit | `PROXY_MAX_REQUEST_BODY`, default 33554432 bytes. Reason: a long agent session sends its complete history on each request. A limit of 1 MiB stopped a 263-message session on 2026-12-10. The context window is the real ceiling. The CLI reports it. |
| `system` as a string | The proxy uses the string. |
| `system` as an array | The proxy joins the `text` of the `text` blocks and plain strings with two newlines. Empty parts are left out. Other blocks are left out. |
| Tools present | The proxy appends the tool instruction block to `system` with two newlines, and removes whitespace at the start and at the end of the result. Without a system prompt, the block is the system prompt. |
| System prompt of at most 8192 bytes | The proxy passes it with `--append-system-prompt <text>`. |
| System prompt above 8192 bytes | The proxy writes it to a temporary file and passes `--append-system-prompt-file <path>`. It removes the file when the run ends. Reason: a long argv stops the CLI with an empty stderr. |
| No system prompt | The proxy passes no system prompt argument. |

## Text for the model

| Mode | Text |
|---|---|
| Flat mode with tools | The flat tool instruction block. Verbatim text of today. [01-01-contracts.example.md](01-01-contracts.example.md) |
| Live mode with tools | The live tool instruction block. Decision of this plan. |
| Flat trailer of the first user message | The trailer of today: `Reply to the current user message. If you need any information ...` |
| No tools | No trailer. Decision of this plan: today the proxy adds the trailer of the tag protocol to a request without tools. The tag protocol does not exist in v2. |

Rules:

- Do not put proxy mechanics in the text of the model.
- Keep the rule "never narrate a result you did not receive" in both texts.

## Transcript: the first user message

The proxy puts the complete conversation into one user message. The CLI reads
only this message in flat mode. In live mode the message is the first user
turn. The rendering is the native rendering of today. The tag rendering does
not exist.

| Rule | Detail |
|---|---|
| Last message | When the last message has the role `user`, it is the current message. The other messages are the history. |
| History line | `USER: <text>` or `ASSISTANT: <text>`. Messages with another role are left out. A blank text is left out. |
| Blocks of the history | Text: the text. `tool_use`: `TOOL CALL {"name": ..., "input": ...}`. `tool_result`: `TOOL RESULT: <content>`. A list of blocks inside a result is joined with a newline. Image: `[image omitted]`. Any other block: its JSON. |
| Frame | `=== Previous conversation ===`, the lines, `=== End previous conversation ===`, one empty line. |
| Current message | `=== Current user message ===`, the content, `=== End current user message ===`, one empty line, then the trailer when the request has tools. |
| No history and no current message | The text `(no message)`. |
| Event | `{"type":"user","message":{"role":"user","content":[{"type":"text","text":<combined>"}]}}` and one newline. |

Example: [01-01-contracts.example.md](01-01-contracts.example.md).

## CLI launch

### argv

```
<CLAUDE_BIN> --print --input-format stream-json --output-format stream-json
  --include-partial-messages --verbose --no-session-persistence
  --model <model> --tools "" --strict-mcp-config --mcp-config <json>
  --disable-slash-commands --exclude-dynamic-system-prompt-sections
  --setting-sources "" [<system prompt argument>]
  --allowedTools mcp__relay__*
```

| Flag | Reason |
|---|---|
| `--print` | One run without a terminal. |
| `--input-format stream-json` | The proxy writes user turns as JSON lines on stdin. |
| `--output-format stream-json` `--verbose` | The CLI writes one JSON event per line on stdout. `--verbose` is necessary for stream-json output. |
| `--include-partial-messages` | The CLI also writes `stream_event` lines. The proxy uses `message_stop` as the end of a model response. |
| `--no-session-persistence` | The CLI writes no transcripts. The directory of a credential stays small. |
| `--model <model>` | The model of the request, or the default model. |
| `--tools ""` | The CLI has no built-in tool. The model cannot act in the container. |
| `--strict-mcp-config` | The CLI loads only the MCP servers of `--mcp-config`. |
| `--mcp-config <json>` | `{"mcpServers":{}}` without tools. With tools: the relay server `relay`. See [04-03-live-sessions.md](04-03-live-sessions.md). |
| `--disable-slash-commands` | No commands of a person. |
| `--exclude-dynamic-system-prompt-sections` | Dynamic sections leave the system prompt. |
| `--setting-sources ""` | No settings of a person. |
| `--allowedTools mcp__relay__*` | The CLI executes the calls of the relay server without a permission prompt. The check P3 showed the denials with CLI 2.1.345 (the local check of 2026-12-17: `system subtype=permission_denied`, the decision `reject`). Task 5.1.3. The Python proxy has no such flag. |

- The allow rule for the relay tools is the remedy of the check P3. It was
  added before the push, after the local check. A new CLI version can change
  the gate again: the check P3 runs after each new image. See
  [04-11-probes.md](04-11-probes.md).
- v2 does not use `--bare`. See [07-open-questions.md](07-open-questions.md).

### Environment

| Rule | Detail |
|---|---|
| Removed from the inherited environment | `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`. Reason: the credential of the request is the only credential. |
| Also removed | `MCP_TOOL_TIMEOUT`. Reason: the proxy alone owns the time limit of a held call. |
| Set | `CLAUDE_CODE_OAUTH_TOKEN=<token>`, `CLAUDE_CONFIG_DIR=<STATE_DIR>/creds/<key>/home`, `HOME=<same directory>`. |
| Set for the timers of the CLI | `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0`, `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS=0`. See [04-03-live-sessions.md](04-03-live-sessions.md). |
| Set for the output limit of the CLI | `MAX_MCP_OUTPUT_TOKENS=100000`. |
| Kept from the container | Every other variable, for example `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`. |
| Source | The proxy reads the variables of the container with `vars_os`. A variable that is not UTF-8 stays in the list with replacement characters. It does not stop the proxy. |

Flat mode and live mode use the same environment. This gives one code path.

### Working directory

The working directory of every CLI is `/tmp`.

## Relay tool names

| Rule | Detail |
|---|---|
| Sanitized name | Each character that is not in `[a-zA-Z0-9_-]` becomes `_`. The result is cut to 64 characters. An empty result becomes `tool`. |
| Name map | The proxy builds a map from the sanitized name to the original name of the request. |
| Prefix | The CLI calls a tool of the relay server as `mcp__relay__<sanitized name>`. |
| On the way back | The proxy removes the prefix `mcp__relay__` and maps the name back. A name without the prefix is unchanged. The `input` is unchanged. |
| Known limit | Two request tools with the same sanitized name get the same entry in `tools/list`. The last request tool wins in the name map. This is the behavior of today. |

## Response paths

| Request | Path |
|---|---|
| `stream: true`, no tools | Passthrough. The proxy sends each `stream_event` of the CLI as SSE when it arrives. |
| `stream: true`, with tools | The proxy collects the complete response, then sends synthetic SSE. |
| Non-stream | The proxy collects the complete response and sends JSON. |

Rules of the passthrough path:

- The proxy starts the HTTP 200 response at the first `stream_event`. Before
  that point, a failure of the CLI is an HTTP error status.
- Each event is `event: <inner type>\ndata: <inner JSON>\n\n`.
- The usage of the log line comes from the last `message_start` and the last `message_delta`.

Rules of the collected paths:

- The response contains every content block of the last model response, in order.
- `stop_reason` is `tool_use` when the content has a `tool_use` block. It is `end_turn` without a `tool_use` block.
- A message without `id` gets `msg_` plus 24 hex characters, as today.
- Other block types, for example `thinking`, are unchanged in the JSON body. The synthetic SSE does not emit them. This is the behavior of today.

## Empty reply

| Mode | Rule |
|---|---|
| Flat | A reply without a `tool_use` block and without a non-blank `text` block is empty. The proxy runs the CLI again once with the same input. A second empty reply goes to the caller as it is. |
| Flat, passthrough stream | No retry. Bytes are on the way already. This is the behavior of today. |
| Live | One corrective turn, then one retry in flat mode. See [04-03-live-sessions.md](04-03-live-sessions.md). |

Log lines: `empty reply - retrying once` and `reply still empty after one retry`.

## Failure mapping

The classifier reads three inputs of the failed run: the stderr text, the last
2048 bytes of stdout, and the last `rate_limit_event` of the run.

| Signal | Result |
|---|---|
| The regex `usage limit\|rate.?limit\|limit will reset\|too many requests\|\b429\b` (case-insensitive) matches the stderr or the stdout tail. The stdout tail for this regex holds no `rate_limit_event` line (amended on 2026-12-17: CLI 2.1.345 writes one with the status `allowed` after every response, and its type name would turn a crash after a healthy response into a 429). A line that the tail cut from such an event goes too: a line that holds `rate_limit_info` or `rateLimitType` without carrying `"is_api_error_message":true`. A line that carries that flag — the notice of the CLI — stays | 429 |
| The last `rate_limit_event` has `rate_limit_info.status` `rejected`, `denied` or `throttled` | 429 |
| The last `rate_limit_event` has `rate_limit_info.errorCode` `credits_required` | 429 |
| Every other failure | 502 |

| Failure | Prefix of the detail |
|---|---|
| Exit code not 0 | `claude exit <code>` |
| Exit code 0 without an assistant message | `no assistant message produced` |
| Passthrough stream without one `stream_event` | `claude produced no stream events` |

- Detail: `<prefix> in <seconds with two decimals>s: <evidence>`.
- Evidence: the stderr text, or the stdout tail when the stderr is empty. The
  proxy cuts the evidence to 300 characters. Without evidence: `<no output>`.
- The classifier runs only on a failed run. A `rate_limit_event` with the
  status `allowed` or `allowed_warning` does not give a 429: neither
  through its status nor through the wording regex.
- Reason for the stdout tail: newer CLIs report an exhausted usage with exit
  code 1, an empty stderr and a `rate_limit_event` on stdout (2026-12-15).
- Reason for the 429 contract: the gateway maps 429 to a rate-limit error,
  puts the deployment in cooldown and uses the fallback chain. A 502 does not
  carry this signal.
- The proxy reads at most the last 16 KiB of stderr.
- In the passthrough path, a failure after the first byte is an SSE `error` event. The type is `rate_limit_error` or `upstream_error`.

## Quota record

One file per credential: `<STATE_DIR>/creds/<key>/quota.json`.

| Field | Initial value | Update |
|---|---|---|
| `status` | `allowed` | From `rate_limit_info.status`. |
| `resets_at` | `0` | From `rate_limit_info.resetsAt`. |
| `rate_limit_type` | `null` | From `rate_limit_info.rateLimitType`. |
| `overage_status` | `null` | From `rate_limit_info.overageStatus`. |
| `is_using_overage` | `false` | From `rate_limit_info.isUsingOverage`. |
| `session_cost_usd` | `0.0` | Sum of the costs of the CLI turns. Four decimals. |
| `session_turns` | `0` | Plus one for each request that a CLI run serves. |
| `session_started_at` | Start time | Reset with the window. |
| `last_event_at` | `0` | Time of the last `rate_limit_event`. |

Rules:

- The window is 5 hours (18000 seconds). When `now - session_started_at` is
  above the window, the proxy sets the cost and the turn count to 0 and
  `session_started_at` to `now`. The proxy checks this at load and before
  each turn count.
- A `rate_limit_event` with a `rate_limit_info` object updates the five
  rate-limit fields and `last_event_at`.
- The proxy writes the file through `quota.json.tmp` and a rename.
- At load, the proxy reads each field on its own. A field of another type
  gets its default value and one warning line. The Python proxy copies each
  field of an event into the file, so a `null` or a float can be there. The
  proxy writes a fresh record only when the file is missing or is not JSON.
  A read error of another kind is an error.
- `retry-after` is the number of whole seconds from now to `resets_at`. The
  proxy sends the header only when `resets_at` is in the future.
- `session_turns` counts requests, not `result` events. Reason: in live mode
  a `result` event comes once per CLI turn, and a CLI turn spans several
  requests.
- The cost of a CLI turn is a difference. The proxy subtracts the
  `total_cost_usd` of the previous `result` event of the session from the
  `total_cost_usd` of this `result` event. The first `result` event of a
  session uses 0 as the previous value. Reason (documentation of the CLI,
  page `agent-sdk/cost-tracking`): in streaming input mode `total_cost_usd`
  is a running total for the whole call. - The proxy keeps no soft warning
  near the limit (decision of 2026-11-26). An exhausted window is a hard
  429. The gateway does the job. - `/quota` returns
  `{"credentials":{"<key>":<record and config>, ...}}` for each credential
  directory with a `quota.json`. `config` holds
  `{"session_window_s":18000}`.

## Other endpoints

- `/v1/models` returns the three aliases `opus`, `sonnet`, `haiku` with
  `created_at` `2026-01-01T00:00:00Z`, `has_more` false, `first_id` `opus`
  and `last_id` `haiku`. The proxy checks the shape of the credential only.
- `/v1/models/{model_id}` returns the path parameter as `id` and `display_name`.
- `/health` keeps `status`, `claude_bin` and `default_model`. See
  [04-09-observability.md](04-09-observability.md).

## Facts in the log of a request

The request line and the turn line carry the same facts as today. The
request line has: model, credential key, stream flag, message count, system
prompt size, tool count. The turn line has: tokens in, tokens out, cache
read, cache write.

## Deliberate differences from today

| Difference | Reason |
|---|---|
| The two 401 messages do not name the API key. A token with the prefix `sk-ant-api` gets 401. | Decisions, question 8. |
| No `PROXY_TOOL_MODE`, no tag protocol. | Decisions, question 7. |
| No confabulation guard. | Decisions, question 9. |
| A request without tools gets no trailer. | D8: the trailer of the tag protocol names a protocol that does not exist. |
| 413 has an Anthropic-style body of the type `request_too_large`. | D12. |
| A CLI that cannot start gives 503 `api_error` with `retry-after: 5`. | D12. |
| With tools, the proxy checks `system/init`. | D3. |
| `session_turns` counts requests. | A `result` event covers a CLI turn. |
| `PROXY_APP_STOP_WAIT_SECS` is 75 (D35 renamed `PYTHON_WORKER_STOP_WAIT_SECS`). | The limit of 60 seconds came from the web server of the Python proxy. |
| The first user line of the CLI is the line of today. Later lines have the field `parent_tool_use_id`. | The stdin format of the idea. |
| `PROXY_HOST=127.0.0.1` comes from the image (D35). The compose file does not set it. The proxy stays on the loopback; nginx serves port 80. | This row prevents a search in the compose file. |
| A failure of the state directory of a credential gives 502 `upstream_error` with the message `credential state: <error>`. | The contract has no own status for it. The Python proxy stops with an internal error of the web server. |
| A `messages` field that is not an array gives 400 `invalid JSON body`. Python gives `messages array required`. | The gateway always sends an array. |

## Checklist: the 22 tests of `test_proxy.py`

The 16 tests of the tag protocol and of the confabulation guard leave the
spec. Two tests verify the opposite of the live design. They carry over as the
intent of flat mode.

| Class and test of `test_proxy.py` | Test of v2 | Module |
|---|---|---|
| `IsEmptyReply.test_empty_shapes` | `is_empty_reply` accepts empty shapes: empty list, `null`, thinking only, blank text | `anthropic` |
| `IsEmptyReply.test_non_empty_shapes` | `is_empty_reply` rejects text and `tool_use` | `anthropic` |
| `ToolNameSanitization.test_round_trip` | sanitize and map back: `read`, `shell`, `doc-lib_find_files`, `hindsight_search_pages`, `weird name.with!stuff` | `relay` |
| `RelayTranslation.test_translate_strips_prefix_and_maps_name` | translation removes the prefix, maps the name, keeps the input, sets `tool_use` | `relay` |
| `RelayTranslation.test_translate_final_answer_keeps_text` | a text answer keeps its text and gets `end_turn` | `relay` |
| `RelayTranslation.test_message_has_relay_calls` | detection of a relay call in a message | `relay` |
| `NativeTranscriptRendering.test_native_renders_tool_call_and_result` | `TOOL CALL`, `TOOL RESULT:`, no tags | `transcript` |
| `NativeTranscriptRendering.test_native_trailer` | the trailer names the `TOOL RESULT entry` | `transcript` |
| `RelayMcpConfig.test_config_and_name_map` | the `--mcp-config` JSON and the name map | `relay` |
| `RelayMcpConfig.test_name_map_for_invalid_characters` | the name map for a name with invalid characters | `relay` |
| `McpRelayProtocol.test_handshake_list_call_capture_withhold` | intent in v2: `initialize` echoes the protocol version, `ping` gets `{}`, `tools/list` returns the tools. In flat mode the proxy does not answer a `tools/call`: it stops the CLI when the response is complete. | `relay`, integration |
| `RelayRunnerIntegration.test_relay_capture_kills_stub` | intent in v2: the proxy returns although the stub sleeps. v2 returns every `tool_use` block of the response. | integration |
| `RelayRunnerIntegration.test_final_answer_path_unchanged` | a final answer through the stub CLI: text and `end_turn` | integration |
| `RateLimitClassification.test_rate_limit_rejected_shapes` | the shapes of a rejection | `cli` |
| `RateLimitClassification.test_event_rejection_with_empty_stderr_is_429` | rejection event with an empty stderr gives 429 with `x-should-retry` | `cli` |
| `RateLimitClassification.test_limit_wording_in_stdout_tail_is_429` | limit wording in the stdout tail gives 429 | `cli` |
| `RateLimitClassification.test_silent_failure_is_502_with_honest_detail` | a silent failure gives 502 with `claude exit 1` and `<no output>` | `cli` |
| `RateLimitClassification.test_stdout_tail_rides_into_detail` | the stdout tail is in the detail | `cli` |
| `RateLimitClassification.test_stdout_tail_is_capped` | the tail stays below the cap of 2048 bytes and keeps the last line | `cli` |
| `ExhaustedCliIntegration.test_rejected_event_yields_429_with_retry_after` | stub with a rejection event: 429, `x-should-retry`, `retry-after` between 3500 and 3600 seconds, `rate_limit_event` in the body | integration |
| `ExhaustedCliIntegration.test_plain_text_usage_limit_on_stdout_yields_429` | stub with limit wording on stdout: 429 | integration |
| `ExhaustedCliIntegration.test_silent_exit_yields_502_with_no_output_marker` | stub with exit 1 and no output: 502 with `<no output>` | integration |

What leaves with the guard: `_narrated_results`, `_norm_for_compare`,
`_history_text`, `_append_user_note`, `_compliance_note`, `COMPLIANCE_NOTE`,
`COMPLIANCE_NOTE_NATIVE`. Of the guards, only `is_empty_reply` stays.
