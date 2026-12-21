# 1. Goal

## Goal

v2 of the claude-subscription-proxy is a new Rust service. It replaces the
Python proxy, which is kept in `history/` in the directory of the code repository (ignored by Git: it stays on the machine of the author and is not published)
`Neunerlei/claude-subscription-proxy`. It serves the Anthropic
Messages API through the official `claude` CLI, as today. It adds live
sessions: one CLI process per conversation. The prompt cache then covers the
conversation from the second request on.

Source: Part 1 of `IDEA.md`.

## Current problems

| Problem | Result | Evidence |
|---|---|---|
| Each request starts a new CLI run. The proxy puts the complete conversation into one user message. | Anthropic reads only the system layer from the prompt cache. It writes the complete conversation to the cache on each request. | Measured on 2026-12-15: about 54% of prompt tokens are cache writes. |
| The cache breakpoint moves with each turn. | A multi-step session costs about 10 to 15 times more prompt tokens than an incremental cache needs. | Cache reads stay fixed at 21,491 tokens with 25 tools and at 1,389 tokens without tools. |
| `proxy.py` holds three generations of code: the tag protocol, the native relay, the guards of flat mode. | The code cannot support a session that lives longer than one request. | 1,599 lines. The proxy stops the CLI at the first relay call. |

## Target

- The caller sees no change. The proxy keeps its endpoints, its authentication, its error bodies and its tool relay.
- A conversation with tools runs in one CLI process. The process keeps stdin open and holds the native multi-turn history.
- Each request that cannot continue a session is a fresh start or runs in flat mode.
- One binary holds the HTTP server and the relay shim.
- The container keeps its service name and state volume. The gateway keeps
  its two deployment lines; it reaches the service on port 80 now (D35).

## Success criteria

1. **Primary goal, measured.** The acceptance test below passes against the deployed service.
2. **Behavior parity.** The proxy passes the 22 ported tests of `test_proxy.py` and the stub-CLI integration tests. See [04-02-behavior-parity.md](04-02-behavior-parity.md).
3. **Learning goal.** The README and the plan explain each Rust concept at the place where the code uses it.
4. **Rollout.** Two pushes put v2 in production: the code repository, then
   `ops` (D35). The way back to the behavior of today is a pinned image tag,
   or the Python proxy from the local `history/` directory (D34, D35).

## Acceptance test of the primary goal

### The task

The task forces ten sequential tool calls, one call per request.

1. The author creates a directory with ten files `step01.txt` to `step10.txt`.
2. Each file `stepNN.txt` contains: `Step NN of 10. Marker: <run-id>-NN. Next: read step<NN+1>.txt. Make one tool call, then report the marker of that step.`
3. `step10.txt` ends with: `Now answer with the list of all ten markers.`
4. The author starts a new OpenCode session with the prompt: `Read <dir>/step01.txt and do exactly what each file says. Make one tool call at a time. Do not read a file before its step.`
5. Each run gets a new run id. The run id makes the requests of two runs different. The gateway cache then cannot answer a repeated run without the proxy.

### The runs

| Run | Mode | When |
|---|---|---|
| Live run | v2 after the deploy | After the deploy, against the upstream |
| Control run | The Python proxy in production (D34) | Before the push, the same day as the live run; same model, same task, new run id |

Each run goes through the real chain: OpenCode → gateway → proxy → CLI. The control
run is the behavior of today, read from the log of the Python proxy.

### The numbers

The report reads the `turn ok` lines of the proxy log. See
[04-09-observability.md](04-09-observability.md).

- A step is one request of the task. Request 1 is step 1. Request 10 is step 10.
  Request 11 holds the last tool results and gets the final answer. Request 11
  is not a step.
- `cache_r(n)` and `cache_w(n)` are the `cache_r=` and `cache_w=` fields of step `n`.
- Live run: the steps are the `turn ok mode=live` lines of the session with the most turns.
- Control run: the steps are the `turn ok mode=flat relay=true` lines in time order.

### The criteria

| # | Criterion | Scope |
|---|---|---|
| 1 | `cache_r(n) >= cache_r(n-1) + cache_w(n-1) - 1000` | Each step `n` from 2 to 10 of the live run |
| 2 | The cache write of a step has the size of the new content of that step, not the size of the history. Measured form: the sum of `cache_w` over steps 2 to 10 of the live run is below 0.5 times the same sum of the control run. | Live run against control run |
| 3 | `sum(cache_r) / (sum(cache_r) + sum(cache_w)) >= 0.75` | Steps 2 to 10 of the live run |

- Criterion 1 means: the content that step `n-1` wrote to the cache is read by step `n`.
- The tolerance of 1000 tokens is an initial value. The live run calibrates it. See [07-open-questions.md](07-open-questions.md).
- Flat mode today reaches about 0.46 for criterion 3.
- A correct step can have a low read share. Example: a step adds a tool result of 30,000 tokens on top of 25,000 cached tokens. The read share of that step is 0.45, and the step is correct. This is why criterion 1 does not use a share per step.
- Criterion 2 is the measurable form of the second criterion of the idea. It is a decision of this plan.

### Pass rule

The acceptance test passes when the live run satisfies the three criteria. The
control run documents the distance. The control run has no pass rule of its own.

### Done when

- The acceptance test passes on piglet after the push.
- The author records the result in `research/acceptance-<date>.md`.
