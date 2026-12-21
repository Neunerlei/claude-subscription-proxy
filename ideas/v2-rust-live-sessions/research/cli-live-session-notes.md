# Research notes — live CLI sessions, cache behavior, launch flags

Status: verified facts with sources, plus hypotheses that need a probe.
Written 2026-12-16 during the ideation for v2. Sources are at the end.

## 1. How the proxy starts the CLI today (flat mode)

Verified in code (both implementations, identical flags):

```
claude --print --input-format stream-json --output-format stream-json
       --include-partial-messages --verbose --no-session-persistence
       --model <model> --tools "" --strict-mcp-config --mcp-config <json>
       --disable-slash-commands --exclude-dynamic-system-prompt-sections
       --setting-sources "" [--append-system-prompt <text> | --append-system-prompt-file <path>]
```

- Python: `proxy.py` L483-520 (`build_claude_argv`). Rust: `src/claude.rs` L117-157.
- stdin receives the stream-json user events, then the proxy CLOSES stdin
  after the first write (`proxy.py` L1099-1101). The CLI reads one event,
  sees end-of-file, runs one turn, exits.
- `--mcp-config` holds either `{"mcpServers":{}}` (tag mode) or the relay
  shim: `{"mcpServers":{"relay":{"command":<python or own binary>,
  "args":[<script>, <spec_path>, <capture_path>]}}}` (`proxy.py` L546-588).
- Shim (`mcp_relay.py` L109-127): on `tools/call` it appends to the capture
  file and never answers. The proxy watches stdout for the first `assistant`
  event with `mcp__relay__*` tool_use blocks and kills the CLI
  (`proxy.py` L1123-1137).
- cwd is `/tmp`; `HOME` and `CLAUDE_CONFIG_DIR` point into the per-credential
  subtree (`proxy.py` L1054-1067).

## 2. Live mode is the same launch with stdin kept open

- Fact (S3): "Streaming input keeps an Agent SDK session open so your
  application can send it more than one message while it runs."
- Fact (S3): "Claude ends each response with a result message." "The client
  keeps the conversation's context from one message to the next."
- Fact (S1): a run with `--input-format stream-json` is described as a
  session whose input can stay open ("Closed stdout: if your program passes
  the `--input-format stream-json` flag and closes both stdin and stdout,
  background commands and Monitor watches can stop").
- Fact (S4 L566): "Keep an Agent SDK or stream-json session's input open".
- Hypothesis P1 (needs probe): the CLI processes several user messages in
  one process when stdin stays open, with one `result` event per turn, and
  `--no-session-persistence` does not change that.
- Hypothesis P4 (needs probe): `--include-partial-messages` works in
  streaming input. S6 says it "Requires `--print` and
  `--output-format stream-json`"; both flags stay set in live mode.

## 3. Why the cache works in a native session and not in flat mode

- Fact (S2): "On a normal turn, the prefix is the entire previous request
  and only the latest exchange is new."
- Fact (S2), layers: system prompt, project context, conversation. "An
  addition to the conversation layer leaves the system prompt and project
  context cached."
- Fact (S2), TTL: the "main conversation" bucket includes "non-interactive
  `-p` runs, and Agent SDK turns". On a Claude subscription within plan
  usage the TTL is one hour. When the account draws on usage credits, the
  TTL drops to five minutes.
- Fact (S2), scope: "the cache is effectively scoped to one machine and
  directory" because the system prompt embeds auto memory paths and the
  conversation opens with an announcement of cwd, platform, shell and OS
  version. "Sessions you run in parallel in the same directory build
  matching prefixes and can read each other's cache." This agrees with the
  measured cross-process read of the `[system+tools]` layer.
- Measured (memory bank, 2026-12-15): flat mode reads only the
  `[system+tools]` layer (1389 tokens bare, 21,491 with 25 tools). The
  end-of-message breakpoint moves every turn, so the conversation layer is
  written on every request and never read. About 54% of prompt tokens are
  cache writes.
- Hypothesis P2 (needs probe): in a live session the second and later turns
  read the conversation layer from cache, measured as growing
  `cache_read_input_tokens` and shrinking `cache_creation_input_tokens` per
  request. This is the acceptance test of the idea.

## 4. What invalidates the cache — constraints for a session

Facts (S2):

- A model switch rebuilds the whole cache. Each model has its own cache.
- An effort level change keeps the cache on Sonnet 5.5, Opus 5.5 and later
  with an API key or a Claude subscription.
- "Tool definitions sit in the system prompt layer, so the cache invalidates
  when the set of tool definitions in the request changes between turns."
- Compaction replaces the history. A Claude Code upgrade changes the system
  prompt or tool definitions.
- Idle compaction: "If you leave a long conversation idle while it is on
  the one-hour TTL, Claude Code can compact it. To turn idle compaction off,
  set `idleCompaction` to `false`" (v2.1.290 or later).

Design consequence D1: a live session pins credential, model, system prompt
and tool set at start. A request that changes one of them is not a
continuation of that session.

Design consequence D3 (revised 2026-12-16 after the review): idle compaction
does not apply to `-p` runs (S11 L2452-2464: interactive terminal, VS Code
chat panel and desktop app only). No setting is needed. Automatic compaction
does apply: the CLI emits `system/compact_boundary` (S10 L82, L246). The
proxy ends the session after that turn.

## 5. Time limits on a held tool call

The shim holds a `tools/call` until the client sends the tool result. Facts:

- S4 L503-509: a per-server `timeout` (milliseconds, at least 1000) in the
  server's config entry caps the whole call and overrides `MCP_TOOL_TIMEOUT`.
  "If the variable is unset, the limit is about 28 hours."
- S5 L363: `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT` — "By default, a call with no
  response or no progress notification fails after 30 minutes on stdio
  servers and five minutes on HTTP, SSE, WebSocket" servers. `0` disables
  the check. v2.1.187 or later; stdio servers were exempt before v2.1.203.
- S4 L511-526: "An MCP tool call in the main conversation that runs past two
  minutes moves to a background task." Exception: "Calls in non-interactive
  mode ... don't move to the background, unless `CLAUDE_AUTO_BACKGROUND_TASKS`
  is set to `1`". `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS=0` turns it off
  (v2.1.212 or later).

Design consequence D2 (revised 2026-12-16 after the review): the live CLI
runs with `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS=0` and
`CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0`. The idle limit does not give a clean
failure: "the tool call aborts with an error instead of waiting" (S4
L503-509). The CLI would put that error into its history and continue the
turn without the real result. The proxy alone owns expiry
(PROXY_SESSION_HELD_TTL, initial value 1800 s): it closes the session, and
the next request runs flat.

## 6. Permissions — observed, mechanism not verified

- Fact (S1): "In a Manual mode `claude -p` run, a call that needs approval is
  denied unless something approves it, such as a PermissionRequest hook or a
  `--permission-prompt-tool`." "With Claude Code v2.1.302 or later, `claude -p`
  runs start in Manual mode when nothing sets a permission mode."
- Observed: neither proxy passes `--allowedTools`, `--permission-mode` or a
  bypass flag (grep over `proxy.py`, `mcp_relay.py`, `src/*.rs` finds none).
  Relayed calls still reach the shim in production (README, memory bank,
  smoke tests 2026-12-10).
- Hypothesis P3 (needs probe): MCP servers passed with `--mcp-config` under
  `--strict-mcp-config` do not need approval in a `-p` run. Until verified,
  the plan treats this as a point that a CLI upgrade can break.

## 7. Other facts from the docs

- S1: SIGTERM makes the CLI exit with code 143 and leaves the turn
  unfinished. SIGINT ends the turn.
- S1: `--bare` skips discovery of hooks, skills, commands, subagents, MCP
  servers, auto memory and CLAUDE.md, and sends no system reminders. "In
  bare mode, Claude Code never reads OAuth credentials or the system
  keychain." "--bare ... will become the default for `-p` in a future
  release." Hypothesis P6 (needs probe): `CLAUDE_CODE_OAUTH_TOKEN` still
  authenticates in bare mode.
- S1: piped stdin is capped at 10 MB.
- Local CLI on the dev machine: 2.1.278. Container CLI: 2.1.326 or later
  (memory bank).

## 8. Deployment facts verified in the repo

- No compose file sets a memory limit (grep for `mem_limit|memory|cpus|
  pids_limit|oom` over the Python proxy, the Rust PoC and the LiteLLM
  compose files). A Docker memory limit as backstop starts with adding one.
- Python compose: service `claude-subscription-proxy`, worker mode, volume
  `claude_proxy_config` (name `litellm_claude_proxy_config`), networks
  `ai-net` and `default`, no host port, `stop_grace_period: 90s`. The gateway
  reaches it at `http://claude-subscription-proxy:3456` (compose comment).
- Rust PoC: nginx front door on port 80, binary on `127.0.0.1:3456`, own
  volume `claude_proxy_config_rust`. Replacing the service in place needs a
  decision on port and volume name.
- Dokploy (S7 L34-72): every piglet service is a Dokploy Compose application
  deployed from this repository, branch `main`. Compose Path is the service's
  compose file. Watch Paths is the service's directory: "pushes that touch
  that path redeploy the service automatically, pushes elsewhere do not."
  This is the documented recipe. The concrete setting lives in the Dokploy UI
  and is not readable from the repository.
- A deploy is a fresh clone plus
  `docker compose up -d --build --remove-orphans`, with `--force-recreate`
  through the Advanced → Command override. The override is set for
  `claude-subscription-proxy`, because the service bind-mounts the entrypoint
  script. Every deploy recreates the container.
- Consequence: the `ideas/` directory of this idea sits inside the service
  directory. Per the recipe, a push that changes it redeploys the production
  proxy.
- Gateway (`piglet/ai/litellm/config.yaml` L37-78): the deployments
  `claude-sonnet-5-5` and `claude-opus-5-5` use `custom_llm_provider: anthropic`,
  `api_base: http://claude-subscription-proxy:3456` and
  `api_key: os.environ/CLAUDE_CODE_OAUTH_TOKEN`. Both deployments send the
  same one subscription token.
- Gateway router settings (L338-356): `routing_strategy: simple-shuffle`,
  `num_retries: 2`, `timeout: 600`, `allowed_fails: 3`, `cooldown_time: 5`.
  Fallbacks: `claude-sonnet-5-5` and `claude-opus-5-5` go to the paid
  OpenRouter deployments. `forward_client_headers_to_llm_api` is not set.
- Image family (S8 L38-41): when `<RUNTIME>_WORKER_COMMAND` is set, the
  container mode is `worker`: "web server disabled, Supervisor runs your
  command." The plain `neunerlei/nginx` image has `proxy` and `static` modes
  only (nginx on port 80).
- Design consequence D5: the Rust binary can run in worker mode on the
  `neunerlei/python-nginx` base that production uses today, bound to
  `0.0.0.0:3456`. Service name, port, volume name and gateway config then
  stay unchanged through the swap.
- Design consequence D6: `num_retries: 2` means the gateway can send the same
  request to the proxy again, up to its 600-second timeout. The proxy must
  treat a repeated continuation idempotently.
- Conversation id, gateway side (L1 L2029-2047, L2119-2176, L2210):
  `forward_client_headers_to_llm_api` forwards EVERY client header with a
  name that starts with `x-` (not `x-stainless*`), plus `anthropic-beta*`.
  Switch: global `general_settings.forward_client_headers_to_llm_api: true`,
  or top-level `model_group_settings.forward_client_headers_to_llm_api:
  [<model group patterns>]`. The list holds MODEL GROUP NAMES, not header
  names. An earlier memory note gave the list as header names; that is wrong.
- Conversation id, OpenCode side (O1 L27, L71; O2 L1515-1533): a server
  plugin can set `event.request.headers.set("x-litellm-session-id",
  event.sessionID)` in `ctx.session.hook("http.request", ...)`. `event.kind`
  is "primary", "compaction", "title" or "generate". Plugins under
  `.opencode/plugins/` load automatically; other directories go into
  `plugins` in opencode.json(c).
- Memory counters, seen 2026-12-16 (`docker run --rm --memory 256m alpine`,
  Docker with cgroup v2): `/sys/fs/cgroup/` holds memory.current,
  memory.events, memory.high, memory.max, memory.min, memory.peak,
  memory.stat. memory.max was 268435456. memory.events held the counters
  low, high, max, oom, oom_kill, oom_group_kill, sock_throttled. The dev
  machine is cgroup2fs. Not yet seen on piglet; the kernel interface is the
  same on Ubuntu.
- Dokploy watch paths (D1 L23-37): "To trigger deployments when any file in
  the `src/` directory changes, use the pattern: `src/*`". How the pattern
  in use on piglet matches the sibling directory
  `piglet/ai/claude-subscription-proxy-rust/` is not verified. The server
  source of Dokploy did not match a search for the matching function in the
  doc-lib checkout.
- RAM of piglet: not in `piglet/README.md` (grep for RAM, memory, GiB on
  2026-12-16). The dev machine has 63575688 kB MemTotal; that is not piglet.

## 9. Probes for the plan

| # | Probe | Done when |
|---|---|---|
| P1 | stdin stays open, two user messages, one process | Two `result` events, process alive between them |
| P2 | cache in a live multi-step session | Per-step criterion of IDEA.md Part 1 holds from step 2 on: cache_r(n) >= cache_r(n-1) + cache_w(n-1) - tolerance; calibrates the tolerance |
| P3 | permission gate for relayed calls | The rule is named and written down |
| P4 | partial messages in streaming input | `stream_event` deltas arrive, or the plan states buffered output |
| P5 | memory of one live CLI | RSS at idle and during a turn, measured on piglet |
| P6 | `--bare` with `CLAUDE_CODE_OAUTH_TOKEN` | Works, or stays off |
| P7 | tool results of 60,000 and 600,000 characters, and an error result of 40,000 characters, through a live session | The first two reach the model intact; the third takes the documented path (error as marked text, or flat) |
| P8 | one model response with two tool calls, and one with two identical calls; the same through the flat path | Recorded: assistant events per block or per response; order of the `tools/call` requests; parallel or sequential dispatch; number of tool_use blocks that reach the caller in flat mode |

## 10. Verified for the review of the idea (2026-12-16)

The external review (claude-review agent) raised thirteen findings. Each
one that rests on documentation was verified before it entered the idea.

- MCP output limits (S4 L1492-1520): the default limit is 25,000 tokens
  (`MAX_MCP_OUTPUT_TOKENS`, S5 L517). A successful result above the limit is
  saved to a file "in the session's `tool-results` directory under
  `~/.claude/projects/`", and the conversation gets the file path instead.
  A successful text result longer than 50,000 characters is saved to a file
  "whatever its token count"; `MAX_MCP_OUTPUT_TOKENS` does not change that
  threshold. An error result (`isError: true`) longer than about 11,000
  characters "keeps only its first 5,000 and last 5,000 characters". A tool
  can raise its threshold with `_meta["anthropic/maxResultSizeChars"]` in
  its `tools/list` entry, "up to a hard ceiling of 500,000 characters"; the
  value replaces `MAX_MCP_OUTPUT_TOKENS` for text content. Images stay under
  `MAX_MCP_OUTPUT_TOKENS`.
- Why it matters here: the CLI runs with `--tools ""`, so the model cannot
  open the saved file. In flat mode tool results travel in the user message
  and have no such limit.
- Assistant events (S10 L68-100): "emitted for each content block in Claude's
  responses ... Each carries a single content block ... the messages from one
  response share a message ID." The page describes the SDK messages. The
  granularity of the raw `stream-json` lines of the CLI is probe P8.
- Compaction (S10 L82, L244-252): a `system` message with subtype
  `compact_boundary` "fires after compaction". Automatic compaction happens
  "when the conversation approaches the auto-compact window".
  `DISABLE_AUTO_COMPACT=1` disables automatic compaction (S5 L484).
- Idle compaction (S11 L2452-2464): on by default only for "an interactive
  terminal session, ... the VS Code extension's chat panel, or the desktop
  app's Code tab". It also needs the one-hour cache TTL, a context of
  200,000 tokens and about an hour of idle time. Not for `-p` runs.
- Timers (S4 L503-509; S5 L363): when the idle limit fires, "the tool call
  aborts with an error instead of waiting for the overall
  `MCP_TOOL_TIMEOUT`". `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0` disables the
  check.
- Gateway response cache (`piglet/ai/litellm/config.yaml` L391-398):
  `litellm_settings.cache: true` with `cache_params.type: redis`. Whether it
  covers `anthropic_messages` requests is not verified.
- LiteLLM session order (L1 L1236-1264): `x-litellm-trace-id`;
  `x-litellm-session-id`; any `x-<vendor>-session-id`; "Codex's unprefixed
  `session-id` / `thread-id`, for Codex callers only"; `x-session-id`.
- `test_proxy.py` has 13 classes, not 12 (counted from the file on
  2026-12-16).
- Side finding, not verified: today's Python proxy stops the CLI at the
  first assistant event that holds a relay call (`proxy.py` L1123-1137). If
  the CLI emits one event per content block, a second tool call of the same
  response does not reach the caller. Probe P8 checks this on the flat path.

## Sources

| Id | Reference |
|---|---|
| S1 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_headless__d4f4e294.md` (scraped 2026-12-10) |
| S2 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_prompt_caching__8921f2a7.md` |
| S3 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_agent_sdk_streaming_vs_single_mode__021de4a5.md` |
| S4 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_mcp__e8ecdafb.md` (L494-600) |
| S5 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_env_vars__aa16149a.md` (L274-278, L359-366) |
| S6 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_cli_reference__3b3cc92a.md` (L125) |
| C1 | `piglet/ai/claude-subscription-proxy/proxy.py`, `mcp_relay.py`, `docker-compose.yml`, `README.md` |
| C2 | `piglet/ai/claude-subscription-proxy-rust/src/claude.rs`, `README.md` |
| M1 | Hindsight memory: measured cache law of 2026-12-15 |
| S7 | `piglet/README.md` L34-75 (Dokploy deployment recipe) |
| S8 | skill `neunerlei-docker-images`, `SKILL.md` L24-73 and `references/*.md` |
| S9 | `piglet/ai/litellm/config.yaml` L24-81 and L334-363 |
| L1 | doc-lib `litellm`: `repos/litellm-git/litellm/proxy/litellm_pre_call_utils.py` (L1160-1200, L1236-1264, L2029-2176, L2210) |
| L2 | doc-lib `litellm`: `docs/docs/docs_litellm_ai__docs_auth_overview__667725dd.md` (L49-50), `docs/docs/docs_litellm_ai__docs_providers_fireworks_ai__fd102927.md` (L166-194) |
| O1 | doc-lib `opencode`: `docs/docs/opencode_ai__docs_build_plugins__a7cc9b53.md` (L14-80) |
| O2 | doc-lib `opencode`: `docs/docs/opencode_ai__docs_build_plugins_server__6deb34ba.md` (L1496-1540) |
| D1 | doc-lib `dokploy`: `docs/docs-dokploy-com/docs_dokploy_com__docs_core_watch_paths__2dbf36d8.md` (L23-37) |
| V1 | Local verification 2026-12-16: `docker run --rm --memory 256m alpine` on the dev machine (cgroup v2 files listed in section 8) |
| V2 | `piglet/ai/claude-subscription-proxy/test_proxy.py` (38 test names in 13 classes) and `proxy.py` L134-333, L591-668, L915-1051, L1398-1532 |
| S10 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_agent_sdk_agent_loop__b174364e.md` (L68-100, L244-252) |
| S11 | doc-lib `claude-code`: `docs/docs/code_claude_com__docs_en_settings_reference__b641351b.md` (L2452-2464) |
| R1 | External review by the `claude-review` agent, 2026-12-16 (session `ses_d7fa6572fffeF713ZCf1gvP3RZ`): thirteen findings; verified and folded into `IDEA.md` the same day |
