# 7. Open questions

The idea is Decided. This plan resolves what the reading of the documentation
and the source added. The open questions below need a run against the upstream
or a look at a user interface. None of them blocks the build.

## Resolved in this plan

| Question | Solution | Source |
|---|---|---|
| Do the probes run before the build? | No. v2 is built complete, then deployed, then tested against the upstream. The design works for every outcome of each probe. | Author, 2026-12-16 |
| The caller goes away during a turn. | A grace time of `PROXY_SESSION_ABORT_GRACE` seconds (30) before SIGINT and close. A retry of the gateway that arrives in the grace time attaches to the turn. | Author, 2026-12-16 |
| Usage per turn. | Sum over the distinct `message.id` values of the `assistant` events. All events of one model response hold the same usage. | Documentation of the CLI, `agent-sdk/cost-tracking` |
| Cost per CLI turn. | The difference of `total_cost_usd` between two `result` events of one session. The field is a running total in streaming input mode. | Same page |
| Does gateway v1.111.1 know `model_group_settings.forward_client_headers_to_llm_api`? | Yes. | `litellm/proxy/litellm_pre_call_utils.py` at the tag `v1.111.1` |
| Do servers of `--mcp-config` connect under `--bare`? | Yes. "MCP servers: only servers supplied on the command line connect, for example with `--mcp-config`." Bare mode "never reads OAuth credentials or the system keychain". Whether `CLAUDE_CODE_OAUTH_TOKEN` authenticates is open (P6). | Documentation of the CLI, `headless` |
| Does the CLI deny relayed calls in a `-p` run? | Yes, CLI 2.1.345 does without a flag: the local check of 2026-12-17 (P3) shows `system subtype=permission_denied` with the decision `reject` and the source `config`; no `tools/call` reaches the shim; the session ends as `unrelayed detail=denied`. With `--allowedTools mcp__relay__*` both calls of one response reach the shim in block order and the turn completes. v2 passes the flag (task 5.1.3, done before the push). | Documentation pages `permissions`, `headless`; production log lines |
| In which order does the real CLI write the events of a response with tool calls? | Measured locally on 2026-12-17 with CLI 2.1.345 (raw captures; read again line by line in the review of the same day): per content block the `stream_event` lines of the block (start, deltas), then the `assistant` event of that block (the echo), then its `content_block_stop`; the `tools/call` at the stop of its block (one call at a time: the next call goes out after the answer of the one before); `message_stop` after the last stop; `system/init` again at every CLI turn; a `rate_limit_event` with the status `allowed` after every response. | `research/upstream-checks-local-2026-12-17.md` |
| Do the Rust examples compile? | Yes. A scratch build compiled each snippet, ran `clippy -D warnings`, and ran four snippets: the OOM score in the child, the pipe of the shim, the event reader, the canonical hash. | Dev machine, 2026-12-16 |
| Does the forwarding setting exclude `x-litellm-api-key`? | Not verified. The selection function of the setting at v1.111.1 has no exclusion. Another function in the same file removes that header. Whether that function runs first on the route to the proxy is not verified. The proxy ignores every header that it does not read and logs none. The idea says that the header is never forwarded. | `litellm/proxy/litellm_pre_call_utils.py` at the tag `v1.111.1`, L1667–1722 and L1871–1889 |
| What is the Debian version of `neunerlei/python-nginx:3.15`? | Debian 13 (trixie). The image has `curl` at `/usr/bin/curl`, `gosu` and `supervisorctl`. The tag `rust:1.97-slim-trixie` exists. The builder stage uses it. Task 1.7.1 is complete. | `docker run --rm neunerlei/python-nginx:3.15 cat /etc/os-release` and `docker manifest inspect rust:1.97-slim-trixie`, dev machine, 2026-12-16 |
| Does the dependency layer of the Dockerfile work with the stub binary? | Yes. A build with the complete manifest, an empty `src/lib.rs` and a dummy `src/main.rs` passes with `--locked`. The file of the stub binary is not necessary. | Dev machine, 2026-12-16 |

## Open questions

| # | Question | Blocks |
|---|---|---|
| Q1 | The tolerance of criterion 1. Initial value: 1000 tokens. | The pass rule of the report. Not the build. |
| Q2 | The memory of one live CLI on piglet. Initial reserve: 512 MiB. | Nothing in the build. |
| Q3 | The status names in `mcp_servers` of `system/init`. The plan uses `connected`. | Nothing. Observation O1 corrects the check. |
| Q5 | The watch path pattern in the Dokploy UI. | The push. |
| Q6 | Does the client send the history back in a form that the match view accepts? | Nothing in the build. The share of live requests in the acceptance run shows it. |
| Q7 | Does the response cache of the gateway cover `anthropic_messages` requests? | Nothing. |
| Q8 | Does `--bare` authenticate with `CLAUDE_CODE_OAUTH_TOKEN`? | Nothing in v2.0. v2 does not use `--bare`. |
| Q9 | Are `stream_event` lines present in streaming input mode? | Nothing in v2.0. Token deltas in live mode wait for the answer. |
| Q10 | How to set `memory.high` from compose? | Nothing. v2.0 does not set it. |
| Q11 | Which `PROXY_*` values are set in the Environment tab of Dokploy for the proxy? | The pre-push checklist (task 4.1.1). A value that v2 rejects stops the start of the container. `PROXY_LOG_LEVEL` accepts the names of the Python proxy as aliases since D21. |
| Q12 | What is the exact type of each field in a production `quota.json`? | Nothing in the build. The load reads each field on its own (D24). One look at the file on piglet before the push confirms it. |

## Implementation observations to collect

The observations O1 to O7 are in [04-11-probes.md](04-11-probes.md). The
record `research/upstream-checks-<date>.md` holds the results.

## Known accepted limitations

- Sessions live in the memory of one process. v2 runs in one replica. The path to more replicas is in the next section.
- A request without `tools` always runs in flat mode.
- The synthetic SSE emits `text` and `tool_use` blocks only. This is the behavior of today.
- Two identical relay calls with the same arguments can get the other result when the CLI dispatches them in parallel.
- A tool result above 500,000 characters, or with more than 32 images, makes the session close. The request is a fresh start.
- A client that changes a text or a number format between requests makes the match fail. The request is then a fresh start.
- The proxy ignores `max_tokens`, `temperature`, `tool_choice` and `thinking`. This is the behavior of today.
- `out` in a turn line is a placeholder for each step, as the documentation of the CLI says.
- The CLI reads at most 10 MB of piped stdin (research notes, section 7). A first user message above that size is not verified. The body limit is 32 MiB.
- All numbers of the session limits and of the memory line are initial values. One user uses the proxy.
- No run against the upstream happened before the deploy. The dev machine has CLI 2.1.278; the image pins a newer version.
- `memory.high` is not set.
- Without `stream_event` lines, the proxy cannot see a block that the CLI writes after the first `tools/call` of the same response. The reason `unrelayed` ends the session then. The next request is a fresh start.

## Deferred: more than one replica

The author asked for this entry on 2026-12-16. v2 runs in one replica. A live
session is one running CLI process. No file on a volume can hold a session, on
one machine or across machines. More replicas need one thing: each request of
a conversation must reach the replica that started the session.

| Fact | Detail |
|---|---|
| Mechanism | The session affinity of the gateway: `router_settings.optional_pre_call_checks: ["session_affinity"]`. The first request of a session id selects the deployment. Each later request with the same id goes to that deployment. |
| Availability | The check exists in gateway v1.111.1 (`litellm/router_rust/steps/callbacks.py`, the list `_AFFINITY_CHECKS`). |
| Settings | `deployment_affinity_ttl_seconds` (default 3600) is the idle time of a pin. The strategy `simple-shuffle` is compatible. A request goes to another deployment only when the pinned deployment is in cooldown. |
| Source of the session id | The header `x-litellm-session-id`, any header `x-<vendor>-session-id`, or `metadata.session_id` in the body. These are the headers of [04-06-conversation-id.md](04-06-conversation-id.md). |
| Pins | The pins live in the Redis of the gateway. |
| Setup | One named compose service and one gateway deployment per replica. `scale: N` on one service does not work: the gateway sees one name, and the requests are distributed without an order. |
| Requirement | The client sends a session header. Without a header, the gateway cannot find the conversation. The requests then reach different replicas. Each request is a fresh start: the answer is correct, and the cache benefit is gone. |
| Across machines | The same mechanism. Each machine has its own state volume. The gateway needs a private network route to each replica. Each replica runs the same pinned version of the CLI. |
| What does not change | A deploy still ends the sessions of its replica. Replicas on one machine share the memory of the host. |
| To revisit before the first second replica | `/quota` and the cap per credential count the sessions of one replica only. The route `/v1/messages` must be tested for the affinity: the documentation names the routes for chat, responses and embeddings. |

Sources: documentation of LiteLLM, pages `routing` ("Session Affinity (Sticky
Sessions)") and `proxy/cache_aware_routing`; source at the tag `v1.111.1`.

## Decisions that must not be reopened

The decisions of the author in `IDEA.md` (2026-12-16):

- The primary problem is the token waste of flat mode. The Rust rewrite is the means.
- One push, no staged rollout. Rollback is a revert commit and a redeploy.
- v2 is a new product. The Python proxy and the PoC are references only.
- One tool path. The tag protocol and `PROXY_TOOL_MODE` do not exist.
- Subscription tokens only. Another prefix gets 401.
- No confabulation guard. The empty-reply retry stays.
- The memory limit of the container is 4 GiB.
- The conversation id is client-agnostic. Content match is the base. The OpenCode plugin is an example.
- The work location: a new directory with the name of the service. No commit during the build.

Amendment of 2026-12-18 (D35): the rollout is one push per repository — the
code repository first, then `ops`. The rollback pins an image tag, or
redeploys the Python proxy from `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published). The work
location is the code repository `Neunerlei/claude-subscription-proxy`; `ops`
keeps only the compose file.

Amendment of 2026-12-21 (D36): the pipeline of the code repository makes a
version after each merged pull request. It deploys nothing. The first image
comes from the first merged pull request, not from the first push.

Decisions of earlier dates that v2 keeps:

- Tools execute at the caller. Nothing executes a tool in the container (2026-12-10).
- No proxy mechanics in the text of the model.
- LiteLLM stays the only front door. The proxy speaks Anthropic format only.
- An exhausted subscription is a hard 429. No soft warning (2026-11-26).
- The CLI starts without tools, without settings sources, with a neutral working directory, and with a directory per credential.

Decisions of the idea that the plan keeps:

- Flat mode is the fallback of a request. v2 has no mode switch; the way back is a
  revert (D34).
- `Cargo.lock` is committed. Each build uses `--locked`.
- The proxy alone owns the time limit of a held call.
- The CLI compacts its history. The proxy ends the session after that response.
- The result buffer matches a `tools/call` to a block by name and arguments.

## Decisions made in this plan

The author can veto each decision. The veto changes the plan before the build
of the part.

| # | Decision | Reason |
|---|---|---|
| D1 | A request that cannot continue its session (`shape`, `mismatch`, `dead`, `timeout`, `oversize`) is a fresh start: a new session when admission accepts, flat mode otherwise. | The caller receives the same answer as from flat mode. The new session saves one cache write when the conversation continues. |
| D2 | The reason `unrelayed` with the details `denied` and `late_call`. | The CLI can deny a relay call. The caller must still get the calls. |
| D3 | With tools, the `system/init` check: the relay server must be `connected`. Without tools, the proxy does not check `system/init`. | Without the relay server, the model has no tool. Without tools there is no relay server. |
| D4 | The success turn line ends with `relay=<true\|false>`. The session lines `open` and `continue` have `hint=<yes\|no>`. | Each turn line is complete on its own. The report reads turn lines only. |
| D5 | The match view: a string equals a `text` block; the proxy drops `cache_control`, an `is_error` of `false`, and reasoning blocks in assistant content. | The gateway and the clients change these parts between requests. The conversation is the same. |
| D6 | The new user messages of one request are one user turn. | The API combines consecutive user turns. A response per message would be invisible to the caller. |
| D7 | After a corrective turn with a reply, the session continues. The corrective exchange is not in the transcript. | The view of the caller did not change. |
| D8 | Live mode has its own tool instruction block. A request without tools gets no trailer. | A result in live mode is not a transcript entry. The trailer of the tag protocol names a protocol that does not exist. |
| D9 | The error marker `[tool error]`. An empty result is one `text` block with an empty text. More than 32 images is oversize. | The CLI cuts error results above about 11,000 characters. An image counts at most about 1,600 tokens. |
| D10 | The new variables `PROXY_SESSION_ABORT_GRACE` (30), `PROXY_SESSION_MEMORY_RESERVE_MIB` (512), `PROXY_RELAY_BIN` (the running executable). | The author chose the grace time. The reserve must change without a new build. The tests need a path to the real shim. |
| D11 | The session id has 32 hex characters. The proxy checks the socket path length at start. Amended by D26: a too-long path moves the sockets to a short directory. | The path may use at most 107 bytes. The buffer of 108 bytes includes the NUL. |
| D12 | 503 has the body type `api_error` and `retry-after: 5`. 413 has the body type `request_too_large`. | Anthropic-style bodies for the gateway. |
| D13 | The stub CLI is a binary of the crate behind the feature `test-stubs`. The tools of the checks are Python 3 scripts. | The gates need no other language. The scripts run on each machine with Python 3. |
| D14 | The compose file uses `mem_limit: 4g` and the healthcheck with `curl`. Amended by D35: the compose file has no `build` key and pulls the image; the stop wait is `PROXY_APP_STOP_WAIT_SECS` 75; the healthcheck uses port 80. | `mem_limit` is the Compose key for the limit. The image keeps `curl`. |
| D15 | The toolchain is `1.97` in `rust-toolchain.toml`. The crate is a library with a thin binary. | The integration tests use the library. |
| D16 | Criterion 2 of the acceptance test has a measurable form against the control run. | The idea says "about the size of the new content". |
| D17 | At both memory lines, admission evicts `Idle` sessions first. At the hard line, it evicts also sessions that expect results. | An `Idle` session is cheap to close. The proxy must survive the limit. |
| D18 | On SIGTERM the proxy stops the listener, closes the sessions and waits up to 60 seconds for flat requests. A live request in progress receives 503 with `retry-after: 5`. | A deploy must not lose a request that is almost complete. The gateway sends the live request again. |
| D19 | The session loop classifies the tail against its state. The request handler only selects the candidate. | Two requests of one conversation can arrive at the same time. Only the loop sees the state. |
| D20 | The end of a model response is decided per response window: `message_stop`, or a `tools/call` when the window has no `stream_event`. | One process can have responses with `stream_event` lines and responses without them. A rule per process can hang a turn. |
| D21 | `PROXY_LOG_LEVEL` accepts `WARNING`, `CRITICAL` and `FATAL` as aliases of `WARN` and `ERROR`. | The variable is kept from the Python proxy, which accepted these names. A value from the Dokploy environment must not stop the start. |
| D22 | A small formatter writes JSON with the separators of Python (`", "` and `": "`) for the model-visible `TOOL CALL` text and for `partial_json`. The limits are in the doc comment. | Byte parity with the text that the model saw before the switch. The formatter has about 30 lines and no dependency. |
| D23 | The 503 message carries the cause: `claude could not start: <error of the operating system>`. | The operator reads the message in the log of the gateway. |
| D24 | At load, the quota record reads each field on its own with a fallback and one warning line. | The Python proxy copied each field of an event into the file. One field of another type must not erase the record. |
| D25 | The Dockerfile does not copy `rust-toolchain.toml` into the image. | In the image, rustup would look for a toolchain with the name `1.97` and download a second toolchain. |
| D26 | Amends D11. When the socket path below the state directory is too long, the sockets go to a short directory below the temp directory of the system. Live sessions stay on. | A flat run with tools needs a socket too. Flat mode must stay possible. |
| D27 | Each CLI runs in its own process group. `stop` and `interrupt_and_stop` signal the group. | The shim inherits the stderr of the CLI. A shim that stays alive holds the stderr open. |
| D28 | A window with `stream_event` lines completes at `message_stop` when its blocks are as many as its `content_block_start` events; otherwise the stop is pending and the window completes when the count is met. A `tools/call` never ends such a window. A pending stop also ends the window at `result`, at a `user` event and at the next `message_start`. Revised on 2026-12-17 after the second phase review: the first form completed the window at the call, and the call lands at a random position between the stdout lines. | The CLI can write one `assistant` event per content block, and the call comes through a second channel. |
| D29 | The flat run after a second empty reply in live mode has no empty-reply retry of its own. | The idea says: "retries the request once in flat mode". |
| D30 | A relay `tools/call` before any `assistant` event of a window without `stream_event` lines is remembered, and completes the window at the first `assistant` event after it. Known limit: a second block that the CLI writes after that first event falls into a new window. Amended on 2026-12-17 after the review: the remembered call is discarded at the first `stream_event` line of the window — in the order of the real CLI such a call belongs to the response before; the mark of D28 comes only from a call that arrives after a stream line of the window. | The rule must not depend on the order of the events. |
| D31 | In the match view, a float with an integer value counts as that integer. | `1` and `1.0` are one JSON value. Without the rule, two writers of the same number fail the match. |
| D32 | Last resort: when a relay `tools/call` was seen, and the window holds at least one block, and the block count is not met, a quiet period of 100 ms without a new line on stdout ends the window with the blocks that it holds. Not armed without a call. Amended on 2026-12-17 after the local check against the real CLI: the quiet period applies only before the `message_stop` of the window and while no content block of the window is open. | A relay call can come before the last lines of a response: in the order of the real CLI each echo comes before the stop of its block and before the call. Without the quiet period, a response that never meets the count holds the request until the turn limit. Corrected on 2026-12-17 after the third phase review: the first form also armed the timer on a pending `message_stop`, and that cut healthy answers that pause after their `message_stop`. Recommended by the phase reviewer; the author can veto it. |
| D33 | A repeated request is recognized by the hashes of its whole message list: the loop keeps them for the running turn and for the last turn that ended with a response. A request with the same hashes joins the turn or receives the stored response. The debug line is `session repeat sess=<id8> running=<true\|false>`. | Found in the build on 2026-12-17: the transcript grows at the acceptance of a continuation and holds the response after the turn, so a retry of the gateway (the same request again) was no candidate through the rule of the transcript, or arrived with an empty tail. Each retry of a long turn would have started from the beginning — the cost that the grace time of "Caller gone" exists to avoid. |
| D34 | v2 has no mode switch: the image serves live mode only. `PROXY_SESSION_MODE` exists only in builds with the feature `test-stubs`; a set variable in the image is ignored with one warning line at start. Flat mode stays the path of a request (no tools, a fallback, the run after a second empty reply). The way back to the behavior of today is a redeploy of the Python proxy. Amended by D35: a rollback to the previous v2 image pins its tag in the compose file of `ops`; the Python proxy lives in `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published) and must be built from there. The control run of the acceptance test is a run against the Python proxy in production before the push; the report reads the turn lines of the Python proxy. | Decision of the author on 2026-12-17. The switch was never liked: when live mode does not work, the author reverts, and v2 in flat mode is the Python proxy again, so the switch bought nothing but a commit less. The per-request fallbacks keep the flat path load-bearing inside live mode. |
| D35 | v2 is its own public package (2026-12-18). The code repository `Neunerlei/claude-subscription-proxy` holds the crate, `probes/`, `ideas/`, the Dockerfile and the pipeline `.github/workflows/deploy.yml`. The `ops` repository houses only `piglet/ai/claude-subscription-proxy/docker-compose.yml` with `_dokploy.env`. The pipeline builds the image on every push to `main` and pushes it to the public registry: `ghcr.io/neunerlei/claude-subscription-proxy`, tags `latest`, `sha-<short sha>` and `v<version from Cargo.toml>`, `linux/amd64` only. Four jobs: `test` (the five gates), `build-and-push`, `deploy` (the Dokploy deployment webhook through the secret `DOKPLOY_DEPLOYMENT_WEBHOOK`; the job skips until the secret exists), `remove-old-images` (keeps the five newest images). Amended by D36 (2026-12-21): the pipeline is `.github/workflows/release.yml`; it runs on pull requests only, makes a version after a merge, and has no `deploy` job. The runtime base image is `neunerlei/nginx:1.31` in proxy mode: nginx serves port 80, and Supervisor starts the binary through `PROXY_APP_COMMAND`. The proxy listens on `127.0.0.1:3456` inside its container. The gateway reaches the service on port 80: its two claude deployments use `api_base: http://claude-subscription-proxy:80`. | Decision of the author on 2026-12-18: "it is now much more than 3 python files", and the base image family of the author now has a better implementation for Rust and other binaries, with `PROXY_APP_COMMAND` as a keyword. A pipeline builds on each push; the author no longer builds an image inside Dokploy. |
| D36 | The pipeline is a release pipeline (2026-12-21). It runs on pull requests to `main` only: an open pull request runs the five gates; a merged pull request runs the gates, makes a new version, builds the image of that version and opens the GitHub release. Nothing deploys from the code repository: the job `deploy` and the secret `DOKPLOY_DEPLOYMENT_WEBHOOK` are gone. The version is the crate version. The action `TriPSs/conventional-changelog-action` (preset `conventionalcommits`) bumps `version` in `Cargo.toml`: `feat` is a minor version, `fix` and `perf` are a patch, `!` or a `BREAKING CHANGE:` footer is a major version. The hook `.github/scripts/sync-cargo-lock.js` copies the version into `Cargo.lock` (each build runs with `--locked`). The release commit `chore(release): v<version> [skip ci]` and the tag `v<version>` go to `main` after the image. A merge without such a commit makes no release. The image tags stay `v<version>`, `latest` and `sha-<short sha>`; the five newest images stay. | Decision of the author on 2026-12-21: the pipeline makes a new version of a tagged image, as `release.yml` of `keycloak-infrastructure/themes` does; it deploys no service. Measured with the action v6.5.0: the default preset `angular` reads no `!`, so a merge with `feat!:` alone made no release. |
