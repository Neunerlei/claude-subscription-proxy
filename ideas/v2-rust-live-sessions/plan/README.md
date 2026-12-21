# claude-subscription-proxy v2 — Implementation plan

> Status: **Decided / Ready for implementation**
>
> The open questions of [07-open-questions.md](07-open-questions.md) need a
> run against the upstream or a user interface. None of them blocks the build.
> The decisions that this plan made on its own are in the same file, section
> "Decisions made in this plan".
>
> This plan is the implementation source. It is self-contained: an
> implementing agent does **not** need the idea discussion, the research
> notes, or the conversation to implement the work.

## Purpose

The work builds v2 of the claude-subscription-proxy. v2 is a new Rust
service. It replaces the Python proxy, which is kept in `history/` of the
code repository `Neunerlei/claude-subscription-proxy`. v2 serves the
Anthropic Messages API through the official `claude` CLI, as today. v2 adds
live sessions: one CLI process per conversation. The prompt cache then covers
the conversation from the second request on.

The plan holds this boundary:

- In scope:
  - the Rust crate, the Dockerfile and the pipeline in the code repository
    `Neunerlei/claude-subscription-proxy`;
  - the compose file of the service in `ops` (D35);
  - the one change of the gateway configuration;
  - the README and the tools of the checks;
  - the rollout and the checks against the upstream.
- Out of scope: an OpenCode plugin, a second front door, horizontal scaling,
  and any change of what the caller sees.

## Source material

These files are historical references. The decisions and reasons are copied
into this plan, so implementation does not depend on reading them.

| Reference | Use |
|---|---|
| [`../IDEA.md`](../IDEA.md) | The Decided idea: intro, non-goals, eleven parts, the decisions of the author, the agent proposals. |
| [`../agent-notes.md`](../agent-notes.md) | The process state and the result of the external review of the idea. |
| [`../research/cli-live-session-notes.md`](../research/cli-live-session-notes.md) | The evidence trail: CLI flags, cache facts, limits of MCP calls, deployment facts. |
| The Python proxy in `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published) (`proxy.py`, `mcp_relay.py`, `test_proxy.py`, `README.md`, `docker-compose.yml`, `Dockerfile`) | The behavior spec of today. In git in `ops` at commit `0588904`. |
| The first Rust draft in `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published) | Reference for the Rust stack and the container pattern. |
| `piglet/ai/litellm/config.yaml` | The gateway deployments and the router settings. |
| `piglet/README.md` | The recipe for a deployment with Dokploy. |

## Non-negotiable principles

1. Tools execute at the caller. Nothing executes a tool in the container.
2. The model sees no proxy mechanics.
3. Each request carries the complete conversation. Flat mode is always possible.
4. LiteLLM is the only front door. The proxy speaks Anthropic format only.
5. Flat mode is the fallback of a request. v2 has no mode switch: the way back is a revert (D34).
6. The caller sees the behavior of today: the same endpoints, the same errors, the same tool relay.
7. Nothing is committed during the build. The author commits and pushes. The
   rollout is one push per repository: the code repository first, then `ops`
   (D35).
8. The dependencies are locked. Each build uses `--locked`.
9. No log line holds a token or a forwarded header.
10. A new version of the CLI needs a new run of the checks against the upstream.

## Document index

| File | Contents |
|---|---|
| [`01-goal.md`](01-goal.md) | Goal, current problems, target, success criteria, the acceptance test |
| [`01-01-contracts-and-stability.md`](01-01-contracts-and-stability.md) | The stable surface: HTTP, authentication, variables, state layout, service name, isolation of the CLI, log lines |
| [`01-01-contracts.example.md`](01-01-contracts.example.md) | Every error body, the responses, the SSE stream, the stdin lines, the texts for the model |
| [`04-02-behavior-parity.md`](04-02-behavior-parity.md) | The behavior that v2 keeps; the checklist of the 22 tests |
| [`04-03-live-sessions.md`](04-03-live-sessions.md) | The flow of a live request, the relay channel, the result buffer, the end of a model response, timers, compaction, the empty reply |
| [`04-03-relay.example.md`](04-03-relay.example.md) | The messages of the relay channel and the shim |
| [`04-04-session-lifecycle.md`](04-04-session-lifecycle.md) | States, pins, the content match, continuations, limits, eviction, the repeated request, the caller gone, the fallback reasons |
| [`04-04-session-lifecycle.example.md`](04-04-session-lifecycle.example.md) | The session types, the session loop, the attached requests, the match view |
| [`04-05-capacity.md`](04-05-capacity.md) | The memory limit, the memory lines, the admission rule, the OOM score, the 503 |
| [`04-06-conversation-id.md`](04-06-conversation-id.md) | The content match as the base, the session header, the gateway setting, the plugin example |
| [`04-07-rust-shape.md`](04-07-rust-shape.md) | The crate, the modules, the dependencies, the stub CLI, the kinds of tests, the gates, the code conventions |
| [`04-07-rust-shape.example.md`](04-07-rust-shape.example.md) | The manifest, the module tree, the event reader, the start of a CLI with the OOM score |
| [`04-08-container-and-deployment.md`](04-08-container-and-deployment.md) | The image, the compose file, Dokploy, the pipeline, the move of the directory, the rollout, the rollback |
| [`04-09-observability.md`](04-09-observability.md) | The log lines, the usage of a turn, `/health`, `/quota`, the report |
| [`04-10-documentation.md`](04-10-documentation.md) | The parts of the README, the Rust concepts |
| [`04-11-probes.md`](04-11-probes.md) | The risks and the checks against the upstream after the deploy |
| [`06-implementation-phases.md`](06-implementation-phases.md) | The phases, the task tables, the acceptance of each phase |
| [`07-open-questions.md`](07-open-questions.md) | Resolved questions, open questions, accepted limitations, sealed decisions, decisions of this plan |

The section files `04-NN` mirror the parts `NN` of `IDEA.md`. Part 1 is
`01-goal.md`.

## Prior art and rejected alternatives

| Alternative | Reason for rejection |
|---|---|
| A direct API passthrough with `cache_control` | The subscription token works only as a client of the CLI. A passthrough is fragile. |
| An OpenAI-compatible endpoint on the proxy | The gateway converts between the API formats. |
| A second front door | The gateway does the authentication, the routing, the fallbacks and the logging. |
| Horizontal scaling | Sessions live in the memory of one process. One replica is sufficient for the load. The path to more replicas is in the deferred list: the session affinity of the gateway. |
| A port of the Python code shape | v2 is a new product. The Python proxy is a reference for behavior. |
| The tag protocol and `PROXY_TOOL_MODE` | Dropped (Decisions, question 7). |
| The credential `sk-ant-api*` | Dropped (Decisions, question 8). |
| The confabulation guard | Dropped (Decisions, question 9). It was built for the tag protocol. |
| An OpenCode plugin as a step of the plan | Dropped (Decisions, question 11). The README shows an example. |
| An HTTP MCP endpoint in the proxy, without a shim | The behavior of the CLI with that transport is not verified. |
| One socket per credential | Up to four sessions share one credential. The proxy cannot tell which session a shim serves. |
| The MCP logic in the shim, with a spec file and a capture file (as today) | All MCP logic is in the proxy process. The shim is a pipe. |
| `DISABLE_AUTO_COMPACT=1` as the primary path | Without compaction, a long conversation fails with "prompt is too long". |
| Flat mode for an error result above 11,000 characters | The error travels as marked text. The size annotation covers it. Flat mode stays the alternative (P7). |
| The flat retry at once for an empty reply in live mode | One corrective turn costs less than one cache write. |
| A read share per step as the acceptance criterion | A correct step can have a low share when it adds a large tool result. |
| `neunerlei/nginx` in proxy mode on port 80 | First rejected: the gateway would have to change two `api_base` lines. Chosen on 2026-12-18 (D35): the image family handles binaries better. |
| `memory.current` for the memory line | The value includes the page cache of the container. |
| The idle timer of the CLI as the owner of the expiry | The CLI aborts the call with an error and continues without the real result. |
| `mem_reservation` for `memory.high` | It is a different setting. Compose has no documented key for `memory.high`. |
| To stop the CLI at the first relay event, as today | A second call of the same response can get lost. v2 returns every block. |
| Probes before the build | Decision of the author (2026-12-16): build, deploy, then test against the upstream. |
| An abort at once when the caller goes away | The gateway closes the connection at its timeout and retries at once. Each retry of a long turn would start flat from the beginning. |
| A sum over the `assistant` events for the usage | All events of one model response hold the same usage. |
| `--bare` in v2.0 | Bare mode never reads a stored OAuth credential. The question is open (P6). |

## Deferred and tracked work

| Item | Where it is tracked |
|---|---|
| Token deltas in live streaming | Q9 in [07-open-questions.md](07-open-questions.md) |
| `--bare` | Q8 |
| `memory.high` | Q10 |
| Thinking blocks in the synthetic SSE | Known limitation |
| Capacity tuning for many users | Known limitation: the numbers are initial values |
| A change of the direction of the idea after a check | Ask the author about an `IDEA-v2.md` first. Never create one unasked. |
| The old item `AD piglet/ai/ai/_tmp/.gitignore` in the working tree | The author resolves it before the push |
| More than one replica of the proxy | "Deferred: more than one replica" in [07-open-questions.md](07-open-questions.md): the session affinity of the gateway, and why the client must send a session header then |

## Terminology

One term for one concept, in every file.

| Term | Meaning |
|---|---|
| Proxy | The v2 service: the Rust binary `claude-subscription-proxy` in server mode. |
| CLI | The official `claude` command that the proxy starts. |
| Shim | The subcommand `relay` of the proxy binary. The CLI starts it as its only MCP server. It pipes JSON-RPC between the CLI and the proxy. |
| Caller | The LiteLLM gateway. It is the only HTTP client of the proxy. |
| Client | The application behind the gateway, for example OpenCode. |
| Upstream | The real CLI with a working credential, and the API of Anthropic behind it. |
| Flat mode | One CLI process per request. The history is one user message. |
| Live mode | One CLI process per conversation. stdin stays open. |
| Session | One CLI process with its state in the registry. A flat run is a session that closes after one turn. |
| Fresh start | The first request of a new session: the history as one user message. |
| CLI turn | From a user line on stdin to the next `result` event. |
| Turn number | The number of the request in its session. The field `turn=` of the turn line. |
| Model response | The content of one API response of the CLI: the `assistant` events with one `message.id`. |
| Response window | The events of the CLI since the last end signal. It holds one model response. |
| Relay call | A `tool_use` block with a name that starts with `mcp__relay__`. |
| Held call | A `tools/call` of the CLI that waits for its result. |
| Result buffer | The tool results of a request, stored by `tool_use` id. |
| Transcript | The list of the hashes of the messages that a session relayed. It is the view of the caller. |
| Match view | The normalized form of a message for the content match. |
| Pins | The model, the system prompt and the tools that a session fixes at start. |
| Tail | The messages of a request after the transcript of a candidate session. |
| Continuation | The tail in canonical form: tool results, a new user message, a repeat, or stale. |
| Candidate | A live session whose transcript is a prefix of the request. |
| Fallback reason | Why a request did not continue the session that it related to, or why a session ended before its next request. |
| Replay | A request with a tail that is equal to an older accepted continuation of the session. |
| Memory line | The soft line (75%) or the hard line (85%) of the anonymous memory. |
| Grace time | The time between "the caller went away" and the end of the turn. |
| Probe | A check against the upstream. The probes run after the deploy. |

## Implementation order

1. **Phase 0.** Move the directory. Keep `ideas/` safe. No commit. A second
   move (2026-12-18, D35) took the code into its own repository.
2. **Phase 1.** The crate and flat mode. The 22 ported tests. The first image.
3. **Phase 2.** Live sessions. The session loop, the matching, the result buffer, the lifecycle, the admission control, the integration tests.
4. **Phase 3.** The final image, the gateway configuration, the README, the tools.
5. **Phase 4.** The author checks the list and pushes two repositories: the code repository, then `ops`. The pipeline builds the image; the push of `ops` deploys.
6. **Phase 5.** The checks against the upstream. The acceptance test. The record and the values.

The task tables are in [06-implementation-phases.md](06-implementation-phases.md).

The verification commands of each change:

```text
cargo fmt --check
cargo clippy --locked --all-targets --features test-stubs -- -D warnings
cargo test --locked --features test-stubs
cargo test --locked --lib
cargo build --release --locked
```

The verification of the deployed service:

```text
curl -fsS http://localhost/health               # in the container, through nginx on port 80: "mode":"live"
python3 probes/acceptance_report.py --log <live log> [--control <log of the Python proxy>]
```

## Quick reference

### Variables

| Variable | Default | Use |
|---|---|---|
| `PROXY_PORT` | `3456` | Port. |
| `PROXY_HOST` | `127.0.0.1` | Address. The image sets it: the proxy stays on the loopback of its container; nginx serves port 80 (D35). |
| `PROXY_DEFAULT_MODEL` | `sonnet` | Model of a request without `model`. |
| `PROXY_SUBPROCESS_TIMEOUT` | `1800` | Limit of one CLI run and of one turn, in seconds. |
| `PROXY_MAX_REQUEST_BODY` | `33554432` | Body limit in bytes. |
| `PROXY_LOG_LEVEL` | `INFO` | Filter of the logger. |
| `PROXY_STATE_DIR` | `~/.claude-subscription-proxy` | The state directory. |
| `CLAUDE_BIN` | `claude` | The CLI. |
| `PROXY_SESSION_IDLE_TTL` | `600` | Idle time of a session, in seconds. |
| `PROXY_SESSION_HELD_TTL` | `1800` | Time that a session waits for results, in seconds. |
| `PROXY_SESSION_MAX_AGE` | `21600` | Maximum age of a session, in seconds. |
| `PROXY_SESSION_MAX_GLOBAL` | `8` | Cap of all live sessions. |
| `PROXY_SESSION_MAX_PER_CREDENTIAL` | `4` | Cap of the live sessions of one credential. |
| `PROXY_SESSION_MEMORY_RESERVE_MIB` | `512` | Memory that a new session needs free, in MiB. |
| `PROXY_SESSION_ABORT_GRACE` | `30` | Grace time of "Caller gone", in seconds. |
| `PROXY_RELAY_BIN` | The running executable | The path of the shim. |

### Reasons of the session lines

| Reason | When |
|---|---|
| `mismatch` | The tail has the right kind for a wrong state, or the pins differ. |
| `shape` | The tail has another form. |
| `dead` | The CLI died during the turn, without a 429. |
| `timeout` | The turn was longer than the limit. |
| `cap` | No free slot for a new session. |
| `memory` | The anonymous memory is above a memory line. |
| `oversize` | A tool result is above the size limit. |
| `compacted` | The CLI compacted its history. |
| `aborted` | The grace time ended without an attached request. |
| `held_ttl` | No continuation arrived in the held time. |
| `unrelayed` | The CLI produced a result for a relay call, or a call came late. |

`session fall back` belongs to a request. `session lost` belongs to a session
that ends without a request.

### Log lines

| Line | Example |
|---|---|
| Request | `-> sonnet cred=0123456789abcdef stream=false msgs=5 sys=2400 tools=25 relay=true` |
| Turn | `turn ok mode=live sess=1a2b3c4d turn=3 in=12 out=40 cache_r=45000 cache_w=1800 dur=5.21 relay=true` |
| Session | `session open sess=1a2b3c4d cred=0123456789abcdef hint=yes` |
| Memory | `memory anon=3100 current=3300 max=4096 sessions=6 action=flat` |

All lines: [04-09-observability.md](04-09-observability.md).

### The two locations

```
claude-subscription-proxy/   (the code repository)
├── Cargo.toml  Cargo.lock  rust-toolchain.toml
├── Dockerfile  README.md
├── .github/workflows/release.yml   the pipeline
├── .github/scripts/sync-cargo-lock.js   the hook of the release: the version in Cargo.lock
├── container/custom/nginx/proxy/  the nginx snippet of the service
├── src/            the library, the binary, the stub CLI
├── tests/          the integration tests
├── probes/         the report and the client of the gateway
├── history/        the Python proxy and the first Rust draft (ignored by Git; only on the machine of the author)
└── ideas/v2-rust-live-sessions/   the idea, the plan, the research

ops/ piglet/ai/claude-subscription-proxy/
├── docker-compose.yml   pulls the image from the registry
└── _dokploy.env         the contract of the Environment tab
```
