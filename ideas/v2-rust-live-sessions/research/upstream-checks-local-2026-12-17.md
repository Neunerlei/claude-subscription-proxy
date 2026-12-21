# Upstream checks, local pre-check on the dev machine — 2026-12-17

Local pre-check on the dev machine, image `claude-subscription-proxy:v2-phase2`, CLI 2.1.345, models sonnet and haiku. Run before the deploy, with a subscription credential, against the real CLI inside the production image (containers `csp-upstream` live mode on 127.0.0.1:13456, `csp-upstream-flat` flat mode on 127.0.0.1:13457, both removed afterwards). This is not the acceptance test of 01-goal.md: that runs on piglet through the gateway after the push. The checks of 04-11-probes.md (P1 to P8) and the observations O1 to O7 were measured as far as they are measurable without the gateway chain.

## Headline

**P3 failed.** The pinned CLI 2.1.345 denies every relayed call in `-p` mode: the CLI emits `system subtype=permission_denied` and writes its own `tool_result` (`"Claude requested permissions to use mcp__relay__read, but you haven't granted it yet."`), and no `tools/call` reaches the shim. Every live session that gets a relay call ends with `session lost ... reason=unrelayed detail=denied`. The plan's remedy works: a raw probe with `--allowedTools mcp__relay__*` added to the argv let both calls of one response through to the shim, results came back, the CLI echoed them as `user` events, and the turn completed normally. **Decision: add `--allowedTools "mcp__relay__*"` to `build_argv` in `src/cli.rs`, rebuild the image, redeploy, repeat P3 (and then the live checks P1, P7, P8 and the live half of P2 and the acceptance run).** This is exactly the risk-table row of P3 in 04-11-probes.md; the production evidence that relayed calls reach the shim without a flag was made with an older CLI.

The failure does not affect flat mode as seen by the caller: the proxy still returns every `tool_use` block of the response (the blocks come from the `assistant` events, which arrive before the denial), and the flat acceptance task below completed in exactly the expected 11 requests. The denial only kills the live session and the cache benefit.

## One row per check and per observation

| # | Result | Numbers / evidence | Decision it suggests |
|---|---|---|---|
| Smoke (haiku, no tools) | **pass** | HTTP 200, `stop=end_turn`, text `ready`; `-> haiku cred=d10b9d9a... relay=false`; `turn ok mode=flat sess=- turn=1 in=2 out=4 cache_r=649 cache_w=2669 dur=1.19 relay=false`. The credential works, the CLI starts in the image, the network is open, no login needed. | none |
| O1 (`system/init` status names) | **pass** | Debug line: `system init mcp_servers=[{"name":"relay","status":"connected","source":"dynamic"}]`; `mcp_server_errors` absent. Status is exactly `connected`, as the plan assumes. Confirmed a second time in the raw capture. | The `system/init` check needs no adjustment. |
| P3 (relayed calls pass the permission gate) | **fail** | Through the proxy: `session open sess=3bb10891 ... hint=yes`, then `response end sess=3bb10891 signal=user_result`, `session lost sess=3bb10891 reason=unrelayed detail=denied`, `relay sess=3bb10891 calls=1 names=read_file`, `turn ok mode=live ... turn=1 ... relay=true`; the continuation opened a fresh session `f7772e32` and was denied again. Raw capture without the flag: `system subtype=permission_denied` twice, `user` tool_result `is_error: true` with `permission_decision: {"decision":"reject","source":"config"}`, 0 `tools/call` at the shim. Raw capture with `--allowedTools mcp__relay__*`: both `tools/call` arrived (block order `notes.txt`, `todo.txt`), results delivered, `user` echoes, turn completed. | Add `--allowedTools "mcp__relay__*"` to `build_argv`, rebuild, redeploy, repeat P3. |
| P1 (several user turns in one process) | **not run** through the proxy; **pass at the CLI level** | Through the proxy it is blocked by P3: the session dies at the first relay call, so no session reached `turn=2`. Raw capture: three user turns on stdin of ONE process (`two-calls`, `say two`, `say three`), three `result` events, one `session_id` throughout; `system/init` is re-emitted at every turn (the proxy must keep treating later init events as harmless — it does). | Fix P3, then repeat the `two-turns` script form on piglet. |
| P2 (the cache reads the previous prefix) | **not run** live through the proxy (blocked by P3); **pass at the CLI level**; flat table below | Raw capture, one process, three CLI turns, `result` usage per turn: turn 2 `cache_read_input_tokens=3207, cache_creation_input_tokens=59`; turn 3 `cache_read=3266, cache_creation=12`. Reads grow, writes are the new content only — the prefix cache works across turns in one process. | Fix P3, then run the live cache table and the acceptance criteria on piglet. |
| P4 (`stream_event` lines; end-of-response signals) | **pass** | Raw capture: full `stream_event` sequences per model response (`message_start`, `content_block_start/delta/stop`, `message_delta` with `stop_reason`, `message_stop`). Proxy debug lines: `response end sess=- signal=message_stop` on healthy responses; `signal=user_result` on the denial responses (the denial `user` event arrives before `message_stop`, see raw run 1 order). `tools_call` was never needed. | none — D20/D28 hold as designed. |
| P5 (memory of one live CLI) | **pass** (dev-machine numbers; piglet numbers still wanted) | Sampler every 2 s during a 3-turn raw session: one `claude` process (pid 521) served all three turns; VmRSS 131,280–132,556 KiB (≈ 128.2–129.4 MiB), stable between turns and during turns. | The 512 MiB reserve (Q2) has room; measure again on piglet. |
| P6 (`--bare` with `CLAUDE_CODE_OAUTH_TOKEN`) | **not run** | Optional; not part of this pre-check's scope. v2.0 does not use `--bare`. | none |
| P7 (tool result sizes) | **not run** (blocked by P3) | The oversize path needs a live session that survives the call request; with the gate closed every session dies before the continuation, so neither the 60,000 case nor the `session fall back ... reason=oversize` path can be exercised. | Fix P3, then run the three `upstream_checks.py` size commands. |
| P8 (assistant event granularity; dispatch order; both calls reach the caller) | **fail** through the proxy (the `unrelayed` line exists), **pass at the relay level** (raw) | Through the proxy: `session lost ... unrelayed detail=denied` on both live requests (the caller still received the `tool_use` blocks: 1 of 2 in the two-calls script because sonnet emitted 1 call there). Raw capture with the flag: sonnet emitted TWO `tool_use` blocks in one response, TWO `assistant` events with the same `message.id` (one per content block — the grouping rule holds), and both `tools/call` reached the shim in block order. | Fix P3, then repeat P8 through the proxy. |
| O2 (cgroup files readable in the container) | **pass** (dev machine) | `/sys/fs/cgroup/memory.max` = 4294967296 (4 GiB); `memory.stat` anon = 21356544 (≈ 20 MiB at idle). | The memory line can stay on; repeat on piglet. |
| O3 (the session header reaches the proxy) | **pass** | `session open sess=3bb10891 cred=... hint=yes` and `session open sess=f7772e32 ... hint=yes` — both requests carried `x-litellm-session-id`. | none |
| O4 (Dokploy watch path pattern) | **not run** | Needs the Dokploy UI on piglet, before the push. | Do it in the pre-push checklist (task 4.1.1). |
| O5 (gateway response cache and `anthropic_messages`) | **not run** | Needs the gateway chain on piglet. | Send one request with tools two times through the gateway after the deploy. |
| O6 (the client's history form matches) | **pass** locally, weak evidence | `match fail` count: 0 in the live log, 0 in the flat log (19 proxy requests total). Only 2 live continuations happened (both denied afterwards). | Judge on piglet from the acceptance run's live share. |
| O7 (usage of the `result` event) | **pass** with a deviation | `/quota` works: live container `session_turns=3, session_cost_usd=0.0005`; flat container `session_turns=16, session_cost_usd=0.0358`. Deviation: the proxy has no debug line for the CLI's `result` events (the only debug lines are `session repeat`, `response end`, `system init`), so the planned comparison "turn ok lines against the result events at debug level" cannot run as written. The raw capture substitutes: `total_cost_usd` is a running total within one process (0.003344 → 0.003958 → 0.004391 over three turns), and the `result` usage covers the whole CLI turn (turn 1 with two API requests: `cache_read=5896`). Second nuance: denied live sessions are killed before their `result` event, so their cost never reaches the quota record (live container 0.0005 ≈ the smoke turn only). | If the author wants O7 as written, add a debug line for the `result` event; otherwise drop that wording from 04-11-probes.md. |

## Surprises the plan did not expect

1. **The permission gate is closed on CLI 2.1.345** (P3 above). Production evidence ("relayed calls reach the shim without a flag") does not hold for this version.
2. **New event types in the stream**: `system subtype=permission_denied` (with `tool_name`, `tool_use_id`, `message`), `system subtype=status`, and `type=rate_limit_event` (with `rate_limit_info` and five-hour/seven-day windows). The proxy already classifies `rate_limit_event` explicitly (`src/cli.rs` L380, with a test) and ignores unknown `system` subtypes, so nothing breaks — but `permission_denied` would be a cheaper denial signal than the `user` `tool_result` walk, if the author ever wants one.
3. **`system/init` is re-emitted at every CLI turn**, not only at process start. Harmless for the check (relay stays `connected`), worth knowing when reading logs.
4. **The denial arrives before `message_stop`**: the `user` tool_result of a denied call lands inside the response window, so the window ends on the `user_result` signal, not on `message_stop`. The signal taxonomy of D20 covers this; the raw run 1 shows the exact order (`permission_denied` → `user` tool_result → `message_delta stop=tool_use` → `message_stop`).
5. **The result buffer match of run 2 saw arguments of the calls as `{"path": "/tmp/notes.txt"}`** — the model resolved the relative file names of the prompt to `/tmp` paths (the CLI's working directory). Harmless for the matching rule (name + canonical input), but a reminder that canonical-JSON equality is what matches, not the caller's original string.
6. **The model CAN emit two tool calls in one response** when the prompt asks for both explicitly (raw run 2). The two-calls script form got 1 call from the same prompt through the proxy — the two-call behavior is prompt- and run-dependent, so P8's script can under-exercise the response; the raw form ("Make both calls now in one response") exercised it.

## Cache check (P2), the two tables

Live table: **not run** — blocked by P3 (every turn with a relay call ends the session; a live cache table needs a surviving session). The CLI-level evidence in the P2 row above is the stand-in until piglet.

Flat table (container `csp-upstream-flat`, sonnet, session `cacheflat01`, 5 requests, one `turn ok mode=flat` line per request):

| # | request | cache_r | cache_w |
|---|---|---|---|
| 1 | turn 1, tool call | 1054 | 2200 |
| 2 | turn 1, answer | 2006 | 1450 |
| 3 | turn 2, tool call | 2006 | 1565 |
| 4 | turn 2, answer | 2006 | 1718 |
| 5 | turn 3, answer | 2006 | 1862 |

As the plan predicts: `cache_r` stays at the level of the system prompt plus the tools (2006 after the first write), `cache_w` is the whole conversation each time and grows every turn.

## Acceptance test

The live run: **not run** — blocked by P3. Every request would have become a fresh session (the report would show 1 of 10 steps), so the 11 requests were not spent.

The flat control run: `run-id flatctl-a1`, session `accflat01`, sonnet, container `csp-upstream-flat`. The task completed in **exactly 11 requests** (ten steps, then the final answer), `stop_reason` `tool_use` on requests 1–10 and `end_turn` on request 11, and the final answer listed all ten markers `flatctl-a1-01` … `flatctl-a1-10` in order. The flat path of v2 serves the task end-to-end through the real CLI.

Flat control `turn ok` lines (the control table for piglet's comparison):

| step | cache_r | cache_w | dur |
|---|---|---|---|
| 1 | 1054 | 2225 | 1.37 |
| 2 | 2009 | 1395 | 1.50 |
| 3 | 2009 | 1529 | 1.25 |
| 4 | 2009 | 1663 | 1.39 |
| 5 | 2009 | 1797 | 1.28 |
| 6 | 2009 | 1931 | 1.25 |
| 7 | 2009 | 2065 | 1.23 |
| 8 | 2009 | 2199 | 1.27 |
| 9 | 2009 | 2333 | 1.27 |
| 10 | 2009 | 2467 | 1.27 |
| 11 (final answer) | 2009 | 2589 | 1.46 |

`probes/acceptance_report.py --log <live log> --control <flat log>` output (verbatim; FAIL because the live run did not run — the only live turns in the log are the two denied two-calls turns):

```
acceptance report (tolerance=1000 tokens)
live session 3bb10891: 1 live turns in the logs, 1 of 10 taken as steps

  step  turn  in  out  cache_r  cache_w  margin1
     1     1   2   24        0     3176

criterion 1: n/a (no consecutive steps)
criterion 2: n/a (live run has 1 of 10 steps)
criterion 3: n/a (no steps 2-10)

counts:
  turn ok mode=live: 2
  turn ok mode=flat: 1
  repeat turn lines: 0
  python answer lines: 0 (control file)
  session fall back (by reason):
    mismatch: 0
    dead: 0
    timeout: 0
    cap: 0
    memory: 0
    shape: 0
    oversize: 0

reasons:
  - live run has 1 of 10 steps: the task did not run ten steps in live mode

FAIL
```

## Request count, 429s, log hygiene

- Upstream requests: **25 total** — 19 proxy requests (1 smoke haiku, 2 two-calls sonnet, 5 cache flat sonnet, 11 acceptance flat sonnet) plus ≈ 6 CLI API requests inside the two raw probe sessions. Well under the 60-request budget.
- 429s: **none**. Retries: none.
- `grep -c 'sk-ant-'`: live proxy log export **0**, flat proxy log export **0**, raw probe stdout captures **0** and **0**. No token in the record, in any scratch file, or in any log line; the proxy log never names a header value (`cred=` is a fingerprint).

## What must be looked at again on piglet after the deploy

1. **P3 first**: after the `--allowedTools mcp__relay__*` change is built into the image, repeat P3 on piglet through the gateway; only then P1, P7, P8, the live cache table and the acceptance live run are meaningful.
2. **The chain through the gateway**: this pre-check called the proxy directly. The acceptance run of 01-goal.md goes OpenCode → gateway → proxy → CLI; the gateway's header forwarding (`x-litellm-session-id` reaching the proxy as `hint=yes`) and the model group names (`sonnet`/`haiku` vs the deployment model names) are only proven in that chain.
3. **O4**: the Dokploy watch path pattern, before the push.
4. **O5**: send one request with tools two times through the gateway and check whether the second reaches the proxy (response cache over `anthropic_messages`).
5. **O6 with real traffic**: the `match fail` count of a real client's history (OpenCode), from the acceptance run.
6. **P5 on piglet**: `docker exec <container> ps -eo pid,rss,comm` during a live session, at idle and during a turn; the dev-machine number (≈ 129 MiB per CLI) is the prior.
7. **O7**: whether the author wants a debug line for the `result` events; otherwise the raw-capture method above is the way to compare costs.

---

# Round 2 — the final image `claude-subscription-proxy:v2-final`

Second local pre-check on the dev machine, same day, image `claude-subscription-proxy:v2-final` (the `--allowedTools mcp__relay__*` remedy of round 1 is in the argv; D34: the image has no `PROXY_SESSION_MODE`, one container serves live mode; the new `result event` debug line is in). One container (`csp-upstream2`, live mode, 127.0.0.1:13456). No flat container this round: the control table below is the **round-1 flat log of the v2 flat container — a local stand-in; the real control run is the Python proxy before the push**.

## Headline of round 2

**P3 passes now** (two calls of one response reach the caller, the session survives the continuation), and the healthy-path checks (P1, P4, P7, P8's relay level, P2's live cache table, O7) all pass. **But the acceptance run exposed a new blocker: every continuation whose follow-up response chains another tool call kills the session with `session lost … reason=unrelayed detail=late_call`.** The caller never sees a failure (a fresh session serves every request; all 11 requests of the task returned correct responses), but the session — and with it the whole cache benefit — is lost at every step of a chained task. Root cause pinned (see below): the result-delivery `tools/call` sets the D30 `call_pending` flag, which turns into the `stream_over` mark of the NEXT response's window and wrongly arms the D32 quiet period during the argument streaming of the chained call's `tool_use` block; the window then completes early with only the text block, and the chained block's `assistant` event arrives as a "late relay block" of the just-completed response.

## One row per check

| # | Result | Numbers / evidence |
|---|---|---|
| 1. P3 + P8 (two-calls, sonnet) | **pass** | `two tool_use blocks: 2 (read_file, read_file)`, continuation HTTP 200, script exit 0. Log: `session open sess=8e8ed2c6 … hint=yes`; `system init mcp_servers=[{"name":"relay","status":"connected","source":"dynamic"}]`; `response end sess=8e8ed2c6 signal=message_stop`; `relay sess=8e8ed2c6 calls=2 names=read_file,read_file`; `session continue sess=8e8ed2c6 kind=tool_results hint=yes`; `turn ok mode=live sess=8e8ed2c6 turn=1 …` and `turn=2` same `sess=`; NO `unrelayed`. The continuation's `response end` names `signal=tools_call` — the D30 completion at the first `assistant` event (see surprises); the caller received the complete prose answer. |
| 2. P1 (two-turns, sonnet) | **pass** | One `session open sess=f37d72c5`; `session continue … kind=tool_results` then `kind=user`, same `sess=`; `turn ok mode=live` `turn=1`, `turn=2`, `turn=3`. The session was **not** disturbed. The `system init` debug line appeared **once per session** across the whole round (17 init lines, 17 `session open` lines; sessions with 2, 3 and 5 turns each logged one init) — the CLI may re-emit `init` per stdin turn (round-1 raw evidence), but the proxy logs the field once and no turn was disturbed. |
| 3. P7 (haiku) | **pass** | 60,000: `session continue sess=354540d7 kind=tool_results`, `turn ok … turn=2 … cache_r=3991 cache_w=19546` — the session continued. 600,000: `session fall back sess=bf470728 reason=oversize`, fresh session `adca7c53` answered (`turn ok … cache_r=2721 cache_w=195941`) — the designed path. 40,000 error: `session continue sess=c27e19e3 kind=tool_results`, `turn ok turn=2 … cache_w=13067`, no oversize, and the model reported the error ("I couldn't read the contents of `a.txt`: the tool returned an error…"). |
| 4. P2 live cache table (sonnet) | **pass** | Session `ab40abb8`, 5 turns: cache_r 1054 → 3194 → 3384 → 3488 → 3653 (grows, covers the previous turn), cache_w 2140 → 190 → 104 → 165 → 147 (new content only). Table below, next to the flat one. |
| 5. Acceptance, live (sonnet, run `live2-a2`) | **fail** (task completes, session does not survive) | All 11 requests HTTP 200, ten steps + final answer, all markers `live2-a2-01`…`live2-a2-10` correct and in order. But 9 of 10 continuations ended `session lost sess=… reason=unrelayed detail=late_call` ~1.1 s after `session continue kind=tool_results`, then `session fall back … reason=dead` and a fresh session served the request. Only the final continuation (prose-only answer) stayed in-session (`sess=2ae43f22 turn=2`). No acceptance session reached more than `turn=2`, so the report took the 5-turn cache session as "the live session": `live run has 5 of 10 steps`. Criterion 1 ok on those 5 steps (min margin 1000 — exactly at the tolerance), criterion 3 ok (0.958), criterion 2 n/a. Verdict FAIL. `match fail`: 0 during the acceptance run (the 6 in the whole log are benign cross-conversation candidate rejections of the probes script: `at=0 why=content` against the check-1 session, `at=1 why=tool_use_id` between the same-prompt P7 sessions). `session fall back` in the acceptance window: 9× `dead` (each after a `late_call`) + 1× `oversize` from the P7 check. |
| 6. O7 | **pass** | `result event` lines exist and mirror the `turn ok` fields of the same turn exactly (e.g. sess=8e8ed2c6: `cost_usd=0.0158894 in=2 out=88 cache_r=3194 cache_w=199` == the `turn=2` line). `cost_usd` runs as a running total inside a session (f37d72c5: 0.006527 → 0.006997; ab40abb8: 0.0112 → 0.0149 → 0.0169). Relay-call turns (turn ends with calls, session waits) correctly have NO result-event line. `/quota`: `session_turns=27, session_cost_usd=0.257` — 27 is exactly the proxy request count of this round; the 600k result alone cost $0.197. |
| 7. P5 (final image) | **pass** | Sampler every 2 s across the acceptance run: idle live CLIs (three processes of the earlier checks, sampled 7–20× each) sit at 131.1–133.9 MiB VmRSS, drift < 100 KiB per 20 s. Fresh-session CLIs start at 78–85 MiB and climb to ~131–133 MiB within their first turn. One idle CLI survived the whole acceptance window undisturbed. |

## The late_call root cause (the blocker of round 2) — corrected in round 3

**Correction (round 3, after the fix):** the plan's reading attributes the primary cause to the **matching rule, not to D32** (04-03-live-sessions.md, "Result buffer and matching rule", rule 7, added with this fix): after the proxy accepted the tool results of a response, the exchange of that response was complete — and the CLI's next `tools/call` (the chained call of the follow-up model response) was then judged by the *answered* exchange and declared `late`, ending the session. **Rule 7 now parks such a call and the exchange of the next response answers it.** The D30/D32 chain below was a second, real risk and is closed separately: the D32 amendment ("End of a model response") restricts the quiet period to before the `message_stop` of the window and to windows with no open content block, so an argument-delta pause inside an open block can no longer complete a window. The observed facts below stand; the mechanism ranking changes: rule 7 primary, D32 second. The plan also records the measured event order (07-open-questions.md). **Corrected in the review of 2026-12-17:** in the raw captures each `assistant` event (the echo of a block) comes BEFORE the `content_block_stop` of its block and before the call; the `tools/call` at the stop of its block; the next call after the answer of the one before; `message_stop` after the last stop; a `rate_limit_event` with the status `allowed` after every response. The earlier reading of this record ("the `assistant` events after the call") was wrong; the review found a truncation that followed from it (a follow-up with two blocks after two relay calls came back with one).

Observed (round 2): 9 continuations died, each one where the model's follow-up response chained another relay call; every prose-only continuation survived (check 1 turn 2, two-turns turn 2, cache turns 2 and 4, acceptance final). The raw probe of round 1, rerun against the real CLI with a chained prompt (read step01 → report → read step02 in the same response), shows the order the proxy has to handle: the chained `tools/call` is dispatched **at the `content_block_stop` of its block, ~4 ms before `message_stop`**, and the argument deltas of a `tool_use` block contain pauses > 100 ms (measured 168 ms).

Code path of the second risk (src/cli.rs, read-only, as read in round 2 — superseded by the two fixes above):

1. `feed_tools_call` L1617–1628: the result-delivery call arrives while the window is empty and has no stream_event → the third branch sets `call_pending = true` (the D30 remembered-call path). But this call was answered from the result buffer — it is not the dispatch of the response that follows.
2. `feed_stream_event` L1865–1868: the first `stream_event` of the chained response converts the remembered call: `call_pending → window.stream_over = true` — although the stream is not over.
3. The text block is recorded; the `tool_use` block starts (count 2, blocks 1) and its argument deltas pause > 100 ms.
4. `needs_quiet_period` L1646–1650: `(call_pending || stream_over)` → true, blocks non-empty, count not met → the collect runner arms the D32 timer (L2490–2499) → `finish_window` completes the window with only the text block.
5. The `tool_use` block's `assistant` event arrives with the just-completed response's message id → `LateRelayBlock` (L1771–1795) → `session lost … reason=unrelayed detail=late_call`.

Fix status (round 3): both fixes landed in the image `claude-subscription-proxy:v2-final` (rebuilt 17:58 local): rule 7 in the matching rule for the primary cause, and the D32 amendment (quiet period only before the window's `message_stop` and while no content block is open) for the second risk.

## Live cache table next to the flat one

| turn | request | live `cache_r` | live `cache_w` | flat `cache_r` | flat `cache_w` |
|---|---|---|---|---|---|
| 1 | user msg → tool call | 1054 | 2140 | 1054 | 2200 |
| 2 | tool result → answer | 3194 | 190 | 2006 | 1450 |
| 3 | user msg 2 → tool call | 3384 | 104 | 2006 | 1565 |
| 4 | tool result → answer | 3488 | 165 | 2006 | 1718 |
| 5 | user msg 3 → answer | 3653 | 147 | 2006 | 1862 |

Live: reads grow over the previous prefix, writes are the new content only (19× less than flat on step 5). Flat (round-1 stand-in): reads pinned, writes are the whole conversation. The design goal shows itself exactly where the session survives.

## The acceptance report (verbatim)

```
acceptance report (tolerance=1000 tokens)
live session ab40abb8: 5 live turns in the logs, 5 of 10 taken as steps

  step  turn  in  out  cache_r  cache_w  margin1
     1     1   2   24     1054     2140
     2     2   2   85     3194      190     1000
     3     3   4   24     3384      104     1000
     4     4   2  134     3488      165     1000
     5     5   4    8     3653      147     1000

criterion 1: ok (4 steps checked, min margin 1000)
criterion 2: n/a (live run has 5 of 10 steps)
criterion 3: ok (share 0.958 >= 0.75 over steps 2-5)

counts:
  turn ok mode=live: 27
  turn ok mode=flat: 0
  repeat turn lines: 0
  python answer lines: 0 (control file)
  session fall back (by reason):
    mismatch: 0
    dead: 9
    timeout: 0
    cap: 0
    memory: 0
    shape: 0
    oversize: 1

reasons:
  - live run has 5 of 10 steps: the task did not run ten steps in live mode

FAIL
```

(The report took the 5-turn cache session as the live session because no acceptance session held more than one in-session continuation; the control file is the round-1 flat log — a local stand-in for the Python-proxy control.)

## Surprises of round 2

1. **The chained-call `late_call` blocker** (above) — the plan's D30/D32 interaction did not foresee that the result-delivery call occupies the D30 slot of the NEXT response.
2. **`response end … signal=tools_call` on a healthy prose continuation** (check 1, turn 2): the delivery call is remembered, the first `assistant` event completes the window with the ToolsCall signal. Correct per D30 and harmless here — but with a chained call it becomes the early-completion path of the blocker.
3. **`system/init` is logged once per session**, not per turn (17 init lines, 17 opens; a 5-turn session logged one) — the round-1 raw evidence of per-turn re-emission does not surface at the proxy's debug level, and no session was disturbed.
4. **The CLI can emit a `thinking` content block** (block_type `thinking`, an `assistant` event without a block id) and a new `system subtype=thinking_tokens` event (raw probe, sonnet). The proxy ignores unknown `system` subtypes and id-less assistant events — no effect, but the event vocabulary grows again.
5. The 27 `response end` lines: 26 `message_stop`, 1 `tools_call`.

## Request count, 429s, grep counts, cleanup

- Upstream requests: **27 proxy requests** (2 two-calls + 3 two-turns + 6 P7 + 5 cache + 11 acceptance) plus ≈ 5 CLI API requests in the two raw-probe runs (one run without `--allow` that only produced the denial — the operator's error, then repeated with the flag): **≈ 32 total**, under the 45 budget.
- 429s: **none**. Retries: none.
- `grep -c 'sk-ant-'`: `live2-acceptance-live2-a2.log` **0**, `live2-all.log` **0**, raw chain capture **0**. The token value itself verified absent (0 occurrences) from the record and every scratch file.
- Cleanup: `csp-upstream2` stopped and removed, `csp-upstream2-state` removed; `docker ps -a` and `docker volume ls` show nothing named `csp-upstream*`. Two host processes seen at the end (`nl-test-proxy-mode-multi-live-proxy-command`) belong to another session and were left untouched.

## What piglet must show after the deploy (updated)

1. **The `late_call` fix must land before the push** — on piglet, the gateway's retries would multiply the fresh-session churn the blocker causes (each gateway retry of a dead continuation is another full-price request).
2. Then the round-1 list holds: P3 repeat through the gateway, the acceptance live run (it can only pass after the fix — a ten-step task chains a call at every step), O4, O5, O6 with real traffic, P5 on piglet.
3. The healthy-path numbers above (cache table, P1, P7, O7) are the calibration values for the acceptance tolerance on piglet: criterion 1's margin sat exactly at the 1000-token tolerance on the small cache conversation — watch it on the real task.

---

# Round 3 — the final image after the chained-calls fix

Third local pre-check, same day 16:59 UTC, image `claude-subscription-proxy:v2-final` rebuilt 17:58 local from the frozen state with the round-2 fixes (rule 7 of the matching rule; the D32 amendment; the `result event` debug line now prints the usage of the event itself). One container (`csp-upstream3`, live mode, 127.0.0.1:13456, removed after the round).

## Headline of round 3

**Blocked by the subscription, after one request.** The first request of the acceptance run came back HTTP 200, but the answer was the CLI's limit notice, not a model answer:

> You've hit your org's monthly spend limit · ask your admin to raise it at https://claude.ai/admin-settings/usage · your 5-hour limit resets 5:50pm (UTC)

The org monthly spend limit is exhausted — it does **not** reset with the 5-hour window at 17:50 UTC; raising it needs an admin. Per the rules of the briefing (stop at a 429-equivalent; no retries), the round ended here. The fix of round 2 is therefore **not yet validated by this round** — the round-2 blocker stays "fixed in code, unvalidated against the upstream".

## One row per check

| # | Result | Evidence |
|---|---|---|
| 1. Acceptance, live (sonnet, run `live3-a3`) | **not run — blocked after request 1** | `-> sonnet cred=d10b9d9ac5be6ca5 stream=false msgs=1 sys=549 tools=1 relay=true`; `session open sess=1fd0b483 … hint=yes`; `response end sess=1fd0b483 signal=result`; `result event sess=1fd0b483 cost_usd=0 in=0 out=0 cache_r=0 cache_w=0`; `turn ok mode=live sess=1fd0b483 turn=1 in=0 out=0 cache_r=0 cache_w=0 dur=1.19 relay=true`. The CLI produced a `result` with the limit text and **zero usage** — no API request went through; the proxy served it as a normal 200 turn (it cannot tell a limit notice from an answer). |
| 2. P3/P8 sanity | **not run — blocked** | — |
| 3. P1 sanity | **not run — blocked** | — |
| 4. Longer chain | **not run — blocked** | — |
| 5. O7 | **partial, from the one request** | The `result event` line of the new build prints the event's own usage (`in=0 out=0 cache_r=0 cache_w=0 cost_usd=0`), which on this degenerate turn equals the turn totals; the difference from round 2 (usage since the last continuation) is only observable on a multi-request CLI turn, which the block prevented. `/quota`: `"status":"rejected"`, `rate_limit_type:"five_hour"`, `resets_at=1797529800.0` (17:50 UTC), `session_turns=1`, `session_cost_usd=0.0`. |

Note on the degenerate turn: the window completed on the `signal=result` path with no blocks (the CLI answered from its rate-limit guard, without an API request), and the proxy served `turn ok` with zero usage — correct handling of an empty-but-complete CLI turn, worth knowing when reading logs after a limit.

## Surprises of round 3

1. **The subscription limit surfaces as a normal 200 answer**, not as a 429: the CLI puts the limit notice into its `result` text (zero usage), the proxy serves it as a successful turn, and only `/quota`'s `status:"rejected"` shows the state. The plan decision "an exhausted subscription is a hard 429" is not reachable this way — the CLI does not give the proxy a 429 to forward. A caller cannot distinguish a limit notice from a model answer; the record should expect this on piglet too.
2. The `result event` debug line on this build prints the event's own usage — on the only turn of this round it was all zeros, consistent with the CLI never reaching the API.

## Request count, 429s, grep counts, cleanup

- Upstream requests this round: **1** (the acceptance run's first request). No retries. No HTTP 429 — the block is the subscription limit carried in a 200 answer (see surprise 1); the effective state is the same and the round stopped per the briefing's stop rule.
- `grep -c 'sk-ant-'` over `live3-acceptance-live3-a3.log`: **0**.
- Cleanup: `csp-upstream3` stopped and removed, `csp-upstream3-state` removed; nothing named `csp-upstream*` remains; no process of this round left on the host.

## What piglet must show after the deploy (unchanged, plus one)

Everything from the round-2 list stands. Added: when the subscription limit hits on piglet, expect the caller to receive 200 answers carrying the CLI's limit notice with zero usage — the operator detects the state through `/quota` (`status:"rejected"`), not through error responses. And the round-2 blocker (chained-call `late_call`) is fixed in the image but **unvalidated against the upstream**: the first local validation attempt after the fix is this blocked round. The validation must run before the push — on piglet or locally once the credential is raised.

---

# Round 3 (second attempt) — the final image with the chained-calls fix and the hard 429

Same day 20:36 UTC, image `claude-subscription-proxy:v2-final` rebuilt 21:35 local with the chained-calls fix (rule 7 + D32 amendment) and the hard 429 in live mode. One container (`csp-upstream4`, live mode, 127.0.0.1:13456, removed after the round). The subscription had been raised before the round started.

## Headline of round 3 (second attempt)

**The acceptance test passes locally: PASS, exit 0, all three criteria.** One session (`a68387f7`) served the whole task — `turn=1` to `turn=11`, zero `session lost`, zero `session fall back`, zero `match fail` — and all ten markers came back correct and in order. The chained-calls blocker of round 2 is **validated as fixed** against the real CLI: ten chained continuations in a row, none lost. The hard-429 path was **not exercised** this round (the first request returned 200 — the limit had been lifted); its evidence remains the round-3 first-attempt capture (`/tmp/opencode/upstream/raw4-stdout.log`: the CLI's synthetic assistant event carries `api_error_status:429`, `api_error_type:"rate_limit_error"`) and the log contract; validating it against the proxy needs the next exhausted-credential window.

## One row per check

| # | Result | Numbers / evidence |
|---|---|---|
| 0. First request decides | **HTTP 200 with a real answer** — subscription works, full run allowed. The 429 branch (status 429, `x-should-retry: true`, `retry-after`, `turn fail mode=live sess=… turn=1 status=429`) was not exercised. | request 1: `stop=tool_use tools=[('read_file','step01.txt')]` |
| 1. Acceptance, live (sonnet, run `live3b-a3`) | **pass — PASS, exit 0** | 11 requests, one session `sess=a68387f7`, `turn=1`…`turn=11`; 0 `session lost`, 0 `session fall back`, 0 `match fail`; all ten markers `live3b-a3-01`…`live3b-a3-10` correct. `cache_r` per turn: 0 → 3219 → 3330 → 3441 → 3552 → 3663 → 3818 → 3986 → 4097 → 4208 → 4319; `cache_w`: 3219 → 111 → 111 → 111 → 111 → 155 → 168 → 111 → 111 → 111 → 99. Criterion-1 margins all exactly 1000 — a perfect prefix chain (`cache_r(n) = cache_r(n-1) + cache_w(n-1)` at every step). Report verbatim below. |
| 2. P3/P8 sanity (two-calls) | **pass** | 2 of 2 `tool_use` blocks, continuation 200, exit 0. Session `83b64a42`: `turn=1` (`cache_r=1054 cache_w=2140`), `session continue kind=tool_results`, `turn=2` (`cache_r=3194 cache_w=199`, `signal=tools_call` — the D30 completion of the prose answer). No `unrelayed`. |
| 3. P1 sanity (two-turns) | **pass** | Session `26b6f8a1`: `turn=1` (call), `session continue kind=tool_results`, `turn=2`, `session continue kind=user`, `turn=3`. Three turns, one session, not disturbed. |
| 4. Longer chain (cache conversation) | **pass** | Session `f6087df4`, 5 proxy turns over 3 CLI turns on ONE session, no loss: `cache_r` 1054 → 3194 → 3384 → 3483 → 3648; `cache_w` 2140 → 190 → 99 → 165 → 136. The continuation whose follow-up response chained another call survived — the round-2 blocker is gone. |
| 5. O7 | **pass, with the new usage semantics** | Each `result event` now covers its complete CLI turn and matches the **sum** of the session's `turn ok` lines exactly in `in`, `cache_r`, `cache_w` — e.g. sess `83b64a42`: `result event cost_usd=0.0117388 in=4 out=195 cache_r=4248 cache_w=2339` vs turn sums `in` 2+2=4, `cache_r` 1054+3194=4248, `cache_w` 2140+199=2339 — but `out` is consistently **larger** than the sum of the turn lines (195 vs 108; cache session: 137 vs 104 and 180 vs 147), confirming the documented "out is a placeholder" caveat of 04-09. `cost_usd` runs per CLI turn (0.006547 → 0.007025 in the two-turns session). Relay-call turns have no result event (the CLI turn was still open — correct). `/quota`: `status:"allowed"`, `session_turns=21` (11+2+3+5 — exact), `session_cost_usd=0.0644`. |

The 3 `match fail` lines of the round are again benign candidate rejections between different conversations (`sess=83b64a42 at=0 why=content` — the two-turns requests against the two-calls session); the acceptance run itself had none. Response-end signals: 20× `message_stop`, 1× `tools_call` (the D30 prose completion).

## The acceptance report (verbatim)

```
acceptance report (tolerance=1000 tokens)
live session a68387f7: 11 live turns in the logs, 10 of 10 taken as steps

  step  turn  in  out  cache_r  cache_w  margin1
     1     1   2   24        0     3219
     2     2   2   24     3219      111     1000
     3     3   2   24     3330      111     1000
     4     4   2   24     3441      111     1000
     5     5   2   24     3552      111     1000
     6     6   2    3     3663      155     1000
     7     7   2   24     3818      168     1000
     8     8   2   24     3986      111     1000
     9     9   2   24     4097      111     1000
    10    10   2   24     4208      111     1000

criterion 1: ok (9 steps checked, min margin 1000)
criterion 2: ok (live cache_w steps 2-10 = 1100 below 0.5 x control 15204 = 7602)
criterion 3: ok (share 0.968 >= 0.75 over steps 2-10)

counts:
  turn ok mode=live: 11
  turn ok mode=flat: 0
  repeat turn lines: 0
  python answer lines: 0 (control file)
  session fall back (by reason):
    mismatch: 0
    dead: 0
    timeout: 0
    cap: 0
    memory: 0
    shape: 0
    oversize: 0

PASS
```

(The control file is the round-1 flat log of the v2 flat container — a local stand-in; the real control run is the Python proxy before the push.)

## Surprises of round 3 (second attempt)

1. **No anomalies.** The chained-calls fix held across ten chained continuations, the multi-turn sessions were undisturbed, the cache numbers behaved exactly per design, and criterion-1's margins of exactly 1000 confirm a perfect prefix chain end to end.
2. The `result event`'s `out` exceeds the summed `out` of the corresponding `turn ok` lines (see check 5) — harmless for the acceptance criteria (they read `cache_r`/`cache_w`, which sum exactly), but worth knowing before anyone builds a cost view on `out`.
3. The hard-429 path could not be exercised (the subscription had been raised); the 429-mapping evidence stays the round-3 first-attempt capture.

## Request count, grep counts, cleanup

- Upstream requests: **21** (11 acceptance + 2 two-calls + 3 two-turns + 5 cache) — under the 30 budget. No retries.
- No 429 and no limit notice this round (the subscription was raised).
- `grep -c 'sk-ant-'`: `live4-acceptance-live3b-a3.log` **0**, `live4-all.log` **0**.
- Cleanup: `csp-upstream4` stopped and removed, `csp-upstream4-state` removed; nothing named `csp-upstream*` remains in `docker ps -a` or `docker volume ls`; no process of this round left on the host.

## What piglet must show after the deploy (final state of this record)

1. The local validation of the primary goal is complete: the acceptance test passes against the real CLI in the production image with the round-1 flat control as the stand-in. The remaining piglet-only checks: the acceptance run **through the gateway chain** (OpenCode → gateway → proxy → CLI, O3 header forwarding, O5 response cache, O4 Dokploy watch path), O6 with real client traffic, P5 on piglet, and — in the next exhausted-credential window — the hard 429 (`turn fail … status=429`, `session lost … reason=exit 1`) against the proxy.

---

# Round 4 — confirmation of the two-calls follow-up (the fix of the review)

2026-12-17 23:29 UTC, image `claude-subscription-proxy:v2-final`, one container (`csp-upstream5`, live mode, removed after the round). Purpose: confirm the review fix — in the real CLI event order, the SECOND call of a response (dispatched after the first call's answer) must not be fed to the tracker as a signal for the next window, and a follow-up response with two blocks must come back with both blocks. The round-4 log line `response end sess=83b64a42 signal=tools_call` (a one-block answer, so nothing was cut) was the trace of the old defect.

## Headline of round 4

**Blocked by the subscription again, after one request — but this time the hard 429 worked as designed.** The first request of the two-calls check returned **HTTP 429** with body type `rate_limit_error` instead of a 200 with the CLI's notice. The confirmation of the two-blocks fix therefore remains **open** — it needs a working credential window.

## One row per check

| # | Result | Evidence |
|---|---|---|
| 1. two-calls script | **not run — HTTP 429 at request 1** | The proxy log of the turn, verbatim: `-> sonnet cred=d10b9d9ac5be6ca5 stream=false msgs=1 sys=450 tools=1 relay=true` · `session open sess=b94662e4 cred=d10b9d9ac5be6ca5 hint=yes` · `system init mcp_servers=[{"name":"relay","status":"connected","source":"dynamic"}]` · `response end sess=b94662e4 signal=result` · `result event sess=b94662e4 cost_usd=0 in=0 out=0 cache_r=0 cache_w=0` · `session lost sess=b94662e4 reason=exit 0` · `WARN turn fail mode=live sess=b94662e4 turn=1 status=429 dur=0.98 detail=claude exit 0 in 0.97s: {"duration_api_ms":0,"stop_reason":"stop_sequence","session_id":"bf8ff185-...","total_cost_usd":0,"usage":{...all zero...}` (detail cut at the log's 300 characters). The HTTP body: `{"type":"error","error":{"type":"rate_limit_error","message":"claude exit 0 in 0.97s: {...}"}}`. **No `turn ok` line for the turn** — correct. |
| 2. Follow-up with two blocks after two relay calls | **not run — blocked** | — |
| 3. `/quota` | **recorded** | `status:"rejected"`, `rate_limit_type:"five_hour"`, `resets_at=1797557400.0` (22:50 UTC), `session_turns=0`, `session_cost_usd=0.0` — the failed turn is correctly not counted. |

## What this round adds beyond the block

1. **The hard 429 is validated against the real CLI through the proxy**: the caller received HTTP 429 with body type `rate_limit_error` (the CLI's zero-usage result JSON embedded in the error message), the log has the contracted `turn fail mode=live sess=b94662e4 turn=1 status=429` line and `session lost … reason=exit 0`, and no `turn ok`. This closes the round-3 open point "validate the 429 mapping against the proxy".
2. **The exit code varies**: the CLI exited **0** here (round 3's raw capture exited **1**). The classification correctly keyed on the `result` event's `api_error` fields (`status=429` in the turn-fail line, `reason=exit 0` in the lost line), not on the exit code — the `reason=exit 1` wording in the round-3 notes is one observed value, not the contract.

## Request count, grep counts, cleanup

- Upstream requests: **1** (the two-calls request). No retries, per the stop rule.
- `grep -c 'sk-ant-'` over `live5-all.log`: **0**.
- Cleanup: `csp-upstream5` stopped and removed, `csp-upstream5-state` removed; nothing named `csp-upstream*` remains; no process left on the host.

## Open after this round

The two-blocks confirmation (check 2's three-request conversation) and the two-calls `signal=message_stop` on turn 2 must run in the next working-credential window; everything else about the fix's rationale stands as recorded in round 3 (second attempt).

---

# Round 5 — the two-calls follow-up, second attempt

2026-12-18 00:31 UTC, image `claude-subscription-proxy:v2-final` (now also with the review's last round: the flagged-turn shapes and the cap race), one container (`csp-upstream6`, live mode, removed after the round). Purpose: the same confirmation as round 4.

## Headline of round 5

**Blocked again — the subscription is still exhausted. HTTP 429 at the first request; recorded and stopped, no retries.**

| Check | Result | Evidence |
|---|---|---|
| 1. two-calls script | **not run — HTTP 429 at request 1** | The one line, verbatim: `WARN turn fail mode=live sess=2380330d turn=1 status=429 dur=0.79 detail=claude exit 0 in 0.79s: {"duration_api_ms":0,"stop_reason":"stop_sequence","session_id":"1764ae4b-1324-448b-85c2-127e1fd74808","total_cost_usd":0,"usage":{…all zero…}` (detail cut at 300 characters). Companion lines: `session open sess=2380330d … hint=yes`, `system init mcp_servers=[{"name":"relay","status":"connected","source":"dynamic"}]`, `response end sess=2380330d signal=result`, `session lost sess=2380330d reason=exit 0`. No `turn ok`. The HTTP body: `{"type":"error","error":{"type":"rate_limit_error","message":"claude exit 0 in 0.79s: {…}"}}` — the same hard-429 shape as round 4, exit 0 again. |
| 2. Follow-up with two blocks | **not run — blocked** | — |
| 3. `/quota` | **recorded** | `status:"rejected"`, `rate_limit_type:"five_hour"`, `resets_at=1797557400.0` (22:50 UTC — the same window as round 4), `session_turns=0`, `session_cost_usd=0.0`. |

Request count: **1**. `grep -c 'sk-ant-'` over `live6-all.log`: **0**. Cleanup: `csp-upstream6` stopped and removed, `csp-upstream6-state` removed; nothing named `csp-upstream*` remains; no process left on the host.

The confirmation of the two-blocks fix (the review defect) is still open — third attempt needed in a working-credential window. The hard-429 behavior replicated identically (status 429, `rate_limit_error` body, `reason=exit 0`, no `turn ok`, quota turn count 0), which strengthens round 4's validation.
