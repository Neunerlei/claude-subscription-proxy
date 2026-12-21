# 4.11. Risks and checks against the upstream

## Contract

The design rests on facts from the documentation of the CLI. Some facts need a
run against the real CLI with a working credential: the upstream.

- The author decided on 2026-12-16: v2 is built complete, then deployed, then
  tested against the upstream. No probe runs before the build.
- Therefore the design works for every outcome of each open fact. The rules
  below name the signal or the value that each fact sets.
- The checks after the deploy measure the facts and set the values.
- The way back to the behavior of today is a pinned image tag, or the Python
  proxy from `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published) (D34, D35).

Source: Part 11 of `IDEA.md`.

## Rules of the design that do not depend on a probe

| Open fact | The rule that works for every outcome | Section |
|---|---|---|
| The order in which the CLI dispatches the calls of one model response is not documented. | The matching rule of the result buffer works for parallel dispatch and for dispatch one call at a time. | [04-03-live-sessions.md](04-03-live-sessions.md) |
| One `assistant` event per content block, or one per response. | The proxy groups the events by `message.id` and returns every block. | [04-03-live-sessions.md](04-03-live-sessions.md) |
| `stream_event` lines in streaming input mode. | `message_stop` is the primary signal. A `tools/call` is the fallback signal when the current model response wrote no `stream_event`. | [04-03-live-sessions.md](04-03-live-sessions.md) |
| A call that the CLI denies, or a block that comes late. | The reason `unrelayed` ends the session. The next request is a fresh start. | [04-03-live-sessions.md](04-03-live-sessions.md) |
| The memory of one live CLI. | The reserve is a variable with an initial value. The caps bound the sessions. | [04-05-capacity.md](04-05-capacity.md) |

## Risk table

| Risk | Check | If it fails |
|---|---|---|
| Streaming input does not serve several turns in one process. | P1 | Revert (D34). Live sessions return to design. |
| The cache does not read the previous prefix in a live session. | P2 | Same as P1. Read the `match fail` lines first. |
| A CLI upgrade changes the permission gate of relayed calls. | P3. After each new image: the checks again. | Add `--allowedTools mcp__relay__*` to the argv. Redeploy. Repeat P3. |
| Token deltas are not available in streaming input. | P4 | No change in v2.0. Live mode uses synthetic SSE. |
| The memory of one live CLI is higher than expected. | P5 | Raise the reserve. Lower the caps. |
| `--bare` does not authenticate with the OAuth token. | P6, optional | v2.0 does not use `--bare`. The result goes in the record. |
| A tool result is above the size that the CLI keeps. | P7 | The session closes with the reason `oversize`. The request is a fresh start. This is the designed path. |
| The CLI dispatches tool calls in an order or a shape that the buffer does not cover. | P8 | The plan changes the matching rule. Flat mode is not affected. |
| The CLI compacts its own history. | The event `system/compact_boundary` | The session ends after the response. The next request is a fresh start. |
| A caller goes away during a turn. | The grace time, then SIGINT | The next request is a fresh start. |
| A newer CLI version changes its events. | The pinned version | Rebuild only with a new run of the checks. |
| The gateway answers a repeated request from its response cache. | Observation O5 | The next request is a fresh start. The cost is one cache write. |
| A call waits longer than `PROXY_SESSION_HELD_TTL`. | The proxy closes the session | The next request is a fresh start. |
| Today's proxy may lose the second call of a turn. | P8, flat path | v2 returns every block. The Python proxy is replaced. |
| The status names in `mcp_servers` differ from `connected`. | Observation O1 | Adjust the `system/init` check. Rebuild. |

## The checks

Each check runs against the deployed service on piglet. The author runs the
commands in a container and the deploys. The agent reads the logs and the
record files. The author exports the proxy log with
`docker logs <container> > upstream-<date>.log` or from the Dokploy UI.

| # | Question | How | Done when |
|---|---|---|---|
| P1 | stdin stays open for several user turns, in one process. | A conversation with two user turns and a tool call, through OpenCode. | The log shows one `session open`, one `session continue ... kind=user` with the same `sess=`, and `turn ok mode=live` lines with `turn=1` and `turn=2`. |
| P2 | the cache reads the previous prefix. | The acceptance task. The report. | The three criteria of [01-goal.md](01-goal.md) pass. |
| P3 | relayed calls pass the permission gate of the CLI. | A request with tools in live mode, through the gateway. | The response holds the `tool_use` block. The log has no `session lost ... unrelayed`. |
| P4 | `stream_event` lines in streaming input mode. | The debug line `response end ... signal=`. | The line names `message_stop`, or it names `tools_call`. |
| P5 | memory of one live CLI on piglet. | The author runs `docker exec <container> ps -eo pid,rss,comm` during a live session: at idle and during a turn. | The two numbers are in the record. |
| P6 | `--bare` with `CLAUDE_CODE_OAUTH_TOKEN`. | Optional. The author runs one command in the container: `CLAUDE_CODE_OAUTH_TOKEN=<token> CLAUDE_CONFIG_DIR=/tmp/bare HOME=/tmp/bare claude --bare -p "Say hi" --tools ""`. | The CLI answers, or the output names the error. |
| P7 | tool results above the sizes of the CLI. | `probes/upstream_checks.py` sends three continuations through the gateway: a text result of 60,000 characters, one of 600,000 characters, and an error result of 40,000 characters. | 60,000: the session continues. 600,000: `session fall back ... reason=oversize`, and the answer arrives. 40,000: the session continues, and the model reports the error. |
| P8 | the granularity of the `assistant` events and the order of the dispatch. | A request that needs two tool calls in one response, through OpenCode and through `probes/upstream_checks.py`. The same request in flat mode. | The debug line names the signal. Both calls reach the caller in live mode and in flat mode. No `unrelayed` line. |

## Observations

| # | Observation | How | Use |
|---|---|---|---|
| O1 | The status names in `mcp_servers` of `system/init`. | The debug line `system init mcp_servers=`. | The `system/init` check uses the right names. |
| O2 | The cgroup files are readable in the container on piglet. | `docker exec <container> sh -c 'cat /sys/fs/cgroup/memory.max; grep ^anon /sys/fs/cgroup/memory.stat'`. | The memory line is on. |
| O3 | The header of a client reaches the proxy. | A request with `x-litellm-session-id` through the gateway. | `session open ... hint=yes`. |
| O4 | The watch path pattern in Dokploy. | The Dokploy UI, before the push. | The push deploys the proxy and the gateway. |
| O5 | The response cache of the gateway and `anthropic_messages`. | Send one request with tools two times through the gateway. | When the second request does not reach the proxy, the cache covers the route. The record names it. |
| O6 | The client sends the history back in a form that matches. | The count of the `match fail` lines in a live run. | Many lines: the match view gets a rule. |
| O7 | The usage of the `result` event. `usage` covers one CLI turn. `total_cost_usd` is a running total. | The `turn ok` lines against the `result` events at debug level. | The quota record stays correct. |

## Tools

| Tool | Content |
|---|---|
| `probes/acceptance_report.py` | Reads a proxy log. Evaluates the criteria. See [04-09-observability.md](04-09-observability.md). |
| `probes/upstream_checks.py` | A small client of the gateway in Python 3 (standard library only). Arguments: `--base-url`, `--key-env <name>`. The script reads the key of the gateway from the variable. Commands: `two-calls` (a request that needs two tool calls), `big-result <characters>` (a continuation with a text result of that size), `error-result <characters>`, `two-turns` (two user turns in one conversation). The script executes no tool: it sends fixed results. |
| The ten files of the acceptance task | The author creates them for each run. See [01-goal.md](01-goal.md). |

- The probes are not in the image. `.dockerignore` names the directory.
- The scripts need the base URL of the gateway and a virtual key. The author
  exports the key in the environment of the run.

## If live mode fails against the upstream

1. The author reverts the commit of v2 on `main` and pushes. Dokploy deploys the
   Python proxy again. The callers see the behavior of today. v2 has no mode
   switch (D34).
2. The agent and the author record the findings in
   `research/upstream-checks-<date>.md`: one row per check with the result and
   the numbers.
3. The agent updates the plan and the initiative page in Hindsight. A change of
   the direction of the idea is a question to the author first.

## The record

`research/upstream-checks-<date>.md` holds:

- the date, the pinned version of the CLI, the gateway version;
- one row per check and per observation: the result, the numbers, the decision;
- the values that change: the tolerance of criterion 1,
  `PROXY_SESSION_MEMORY_RESERVE_MIB`, the status names of O1;
- the lines of the report of the acceptance test.
