# 4.9. Observability

## Contract

The acceptance test and the operation of v2 need facts per request and per
session. The proxy writes one line per request, one line per turn, one line
per session event, and one line per memory event. The lines carry the token
counts that the CLI reports in the `assistant` events.

- No line contains a forwarded header, a header value, or a token.
- The field names of the request line and of the turn line are a contract. See
  [01-01-contracts-and-stability.md](01-01-contracts-and-stability.md).
- A new field goes to the end of a line.

Source: Part 9 of `IDEA.md`.

## Log lines

The plan shows the message of each line. The logger adds a time and a level
before the message.

### Requests and turns

| Line | Format |
|---|---|
| Request | `-> <model> cred=<key> stream=<true\|false> msgs=<n> sys=<bytes> tools=<n> relay=<true\|false>` |
| Turn, success | `turn ok mode=<flat\|live> sess=<id8 or -> turn=<n> in=<i> out=<o> cache_r=<r> cache_w=<w> dur=<s> relay=<true\|false>` |
| Turn, failure | `turn fail mode=<flat\|live> sess=<id8 or -> turn=<n> status=<429\|502\|503> dur=<s> detail=<detail>` |

- `relay` is `true` when the request has `tools`. The field makes each line
  complete on its own: the report of the acceptance test reads only turn lines.
  The field is a decision of this plan.
- `sess` is the first 8 characters of the session id. Flat mode has `-`.
- `turn` is the number of the request in the session. A flat run has `turn=1`.
- `dur` is the time of the request turn in seconds with two decimals.
- `detail` is the detail text of the error, cut to 300 characters.
- The failure line has no `relay=` field.

### Sessions

| Line | Format |
|---|---|
| Open | `session open sess=<id8> cred=<key> hint=<yes\|no>` |
| Continue | `session continue sess=<id8> kind=<tool_results\|user> hint=<yes\|no>` |
| Fall back | `session fall back sess=<id8 or -> reason=<mismatch\|dead\|timeout\|cap\|memory\|shape\|oversize>` |
| Evict | `session evict sess=<id8> reason=<ttl\|max_age\|cap\|memory>` |
| Lost | `session lost sess=<id8> reason=<exit <code>\|signal\|compacted\|aborted\|held_ttl\|unrelayed\|timeout\|empty_twice\|shutdown>` |
| Relay | `relay sess=<id8 or -> calls=<k> names=<name,name>` |

- `hint` says whether the request had a session header. The value of the header
  is never in a line. The field is a decision of this plan.
- `session fall back` belongs to a request that did not continue its session.
  `session lost` belongs to a session that ends without a request.
- The line `lost` has the field `detail=<denied\|late_call>` only for the
  reason `unrelayed`.
- The line `relay` is written when a response holds at least one relay call.

### Memory

`memory anon=<MiB> current=<MiB> max=<MiB> sessions=<n> action=<evict|flat|reject>`

### Replies and the start

| Line | When |
|---|---|
| `empty reply - retrying once` | Flat mode, first empty reply. |
| `reply still empty after one retry` | Flat mode, second empty reply. |
| `empty reply - corrective turn` | Live mode, empty reply. |
| `reply still empty - flat retry` | Live mode, second empty reply. |
| `claude-subscription-proxy listening on http://<host>:<port> (model=<model>, claude=<bin>, mode=<live\|flat>)` | Start. |
| `sockets moved to <directory>: the state path is too long for a socket` | Start or first use, warning. D26. |
| `memory line off: <reason>` | Start, warning. |
| `the stale sockets could not be removed: <error>` | Start, warning. The stale socket files of the boot stay. |
| `PROXY_SESSION_MODE is ignored: this version serves live mode only - the way back is a revert` | Start, warning, when the variable is set in a build without the feature `test-stubs`. D34. |
| `shutdown: the listener stops, the requests in progress have 60 seconds` | SIGTERM or SIGINT, before the live sessions close. |
| `the shutdown budget of 60 seconds is over: ending the CLIs, exiting` | Warning. A flat request did not end in the budget. |

### Debug lines

| Line | Use |
|---|---|
| `match fail sess=<id8> at=<index> why=<role\|content\|tool_use_id>` | The content match failed at message `<index>`. This line shows why a request did not continue a session. |
| `system init mcp_servers=<json>` | The `mcp_servers` field of `system/init`. |
| `removed <n> stale socket files at boot` | The count of 2.1.1: the `*.sock` files below `creds/*/run/` and below the short directory of D26 that a restart left behind. |
| `response end sess=<id8 or -> signal=<message_stop\|tools_call\|user_result\|result>` | The signal that ended a model response. The line answers the question of P4 and of P8. |
| `session repeat sess=<id8> running=<true\|false>` | A repeated request joined the running turn (`true`) or received the stored response (`false`). D33. |
| `result event sess=<id8 or -> cost_usd=<running total> in=<i> out=<o> cache_r=<r> cache_w=<w>` | The `result` event of the CLI, at the end of a CLI turn. `total_cost_usd` is a running total in streaming input mode; the usage covers the whole CLI turn. The observation O7 compares these lines with the `turn ok` lines. A number the event does not hold prints `-`. |

## Levels

| Line | Level |
|---|---|
| Request, turn success, session lines, relay | `INFO` |
| Turn failure 429, empty replies | `WARN` |
| Turn failure 502 and 503 | `ERROR` |
| Memory with the action `evict` | `INFO` |
| Memory with the action `flat` or `reject` | `WARN` |
| Debug lines | `DEBUG` |

`PROXY_LOG_LEVEL` is the filter. `INFO` is the default.

## Usage of a turn

| Field | Source |
|---|---|
| `in` | Sum of `usage.input_tokens`. |
| `out` | Sum of `usage.output_tokens`. |
| `cache_r` | Sum of `usage.cache_read_input_tokens`. |
| `cache_w` | Sum of `usage.cache_creation_input_tokens`. |

- The proxy sums over the distinct `message.id` values of the `assistant`
  events since the continuation of the request. All events of one model
  response hold the same usage. A sum over the events would count a response
  with three blocks three times.
- Reason (documentation of the CLI, page `agent-sdk/cost-tracking`): "When
  Claude uses tools in parallel, multiple messages share the same `id` with
  identical usage data. Track which IDs you've already counted and skip
  duplicates to avoid inflated totals."
- The passthrough path takes the usage from the last `message_start` and the
  last `message_delta`.
- `cache_r` and `cache_w` are reliable. `in` is not reliable through the
  gateway bridge. `out` is a placeholder for each step in the documentation of
  the CLI. The acceptance test reads `cache_r` and `cache_w`.
- The usage of a `result` event covers a complete CLI turn. In live mode, a
  CLI turn spans several requests. The proxy does not use it for a turn line.

## `/health`

```json
{"status":"ok","claude_bin":"claude","default_model":"sonnet","mode":"live","live_sessions":2,"awaiting_results":1}
```

| Field | Content |
|---|---|
| `status`, `claude_bin`, `default_model` | As today. |
| `mode` | `live` in the image (D34). A build with the feature `test-stubs` reports the mode the test set. |
| `live_sessions` | The number of live sessions in the registry. A flat run is not in the count. |
| `awaiting_results` | The number of live sessions in the state `AwaitingResults`. |

## `/quota`

The shape is the shape of today. See
[01-01-contracts.example.md](01-01-contracts.example.md). `session_turns`
counts requests. `session_cost_usd` is the sum of the cost differences of the
CLI turns.

## The report of the acceptance test

`probes/acceptance_report.py` reads the log of the proxy and evaluates the
criteria of [01-goal.md](01-goal.md).

| Property | Detail |
|---|---|
| Language | Python 3, standard library only. The script is not in the image. |
| Input | One log file or more: `--log <file>`. A control file: `--control <file>`, the log of the Python proxy (D34). `--tolerance <tokens>`, default 1000. |
| Live steps | The `turn ok mode=live` lines of the session with the most turns, in the order of `turn=`. One line per turn number: a second line with a number that the report already read (a retry that received the stored response) is not a step. |
| Control steps | The turn lines of the Python proxy in the control file, in the order of the file (D34): `relay: <n> tool call(s) captured in <s>s, CLI killed: <names> (in=<i> out=<o> cache_r=<r> cache_w=<w>)` for a step; `non-stream OK in <s>s (...)` or `stream OK in <s>s (...)` for the final answer. The report still reads `turn ok mode=flat relay=true` lines (a build with the feature `test-stubs`). |
| Output | A table with one row per step: `n`, `turn`, `in`, `out`, `cache_r`, `cache_w`, the margin of criterion 1. Then the aggregate share, the result of criterion 2 when a control file is given, and `PASS` or `FAIL`. |
| Exit code | 0 for `PASS`, 1 for `FAIL`. |

The report lists the count of the fallback reasons in the log. The count shows
how many requests ran in live mode and why the other requests did not.
