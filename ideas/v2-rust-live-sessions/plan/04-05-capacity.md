# 4.5. Capacity and admission control

## Contract

Each live session is one more CLI process in the container. The proxy must keep
the sum of all sessions below the memory limit of the container. A container
limit alone is not sufficient: at the limit the kernel stops the largest
process, and that can be the proxy itself.

- The proxy reads the memory counters of its container before each new live
  session and at each eviction run.
- The proxy declines a live session before the limit.
- Each CLI process is the first victim at the limit.
- The caps of [04-04-session-lifecycle.md](04-04-session-lifecycle.md) are the
  predictable layer. The memory line is the adaptive layer.
- The numbers are initial values. One user uses the proxy today.

Source: Part 5 of `IDEA.md`.

## The memory limit of the container

| Rule | Detail |
|---|---|
| Limit | 4 GiB (Decisions, question 10). |
| Compose key | `mem_limit: 4g` on the service. |
| Verification | `docker compose config` shows the limit. `docker inspect --format '{{.HostConfig.Memory}}' <container>` gives `4294967296`. |
| Lines | Soft line: 75% of the limit = 3072 MiB. Hard line: 85% of the limit = 3482 MiB. |
| Host | piglet has 32 GB of memory (author, 2026-12-16). The limit is one eighth of it. The author set the value to see how it goes. |

## What the proxy reads

| File below `/sys/fs/cgroup/` | Use |
|---|---|
| `memory.max` | The byte limit. The text `max` means: no limit. |
| `memory.stat` | The value of the line `anon`. This is the memory of the processes. |
| `memory.current` | The log line only. |

- Do not use `memory.current` for a line. The value includes the page cache of
  the container. File reads push the value up, and the line would fire early.
- The proxy saw these files in a Docker container with cgroup v2 on
  2026-12-16 (`docker run --rm --memory 256m alpine`). The same files exist
  on the kernel of piglet. The check after the deploy confirms this. See
  [04-11-probes.md](04-11-probes.md).

## When the memory line is off

| Condition | Effect |
|---|---|
| `memory.max` holds `max` | No line. The caps alone limit the sessions. |
| A file is not readable | Same. The proxy logs one warning line at start. |

## Reading

1. The proxy reads `memory.max` and `anon` in one function. The function
   returns the two numbers or an error.
2. The proxy reads the memory before each new live session and at each
   eviction run.
3. The log line `memory ...` carries the values in MiB.

## Admission rule for a new live session

1. Read `anon` and `max`.
2. When `anon + reserve > 0.75 x max`: evict `Idle` sessions, least recently
   used first. Read again.
3. When the sum is still above the soft line: serve the request in flat mode.
   Reason `memory`. Action `flat`.
4. When `anon > 0.85 x max`: evict `Idle` sessions, then sessions that expect
   results, least recently used first. Serve the request in flat mode. Reason
   `memory`. Action `reject`.

| Term | Meaning |
|---|---|
| `reserve` | `PROXY_SESSION_MEMORY_RESERVE_MIB`, default 512 MiB. Two times the measured memory of one live CLI. The check after the deploy sets the value. |
| Action `evict` | The soft line evicted at least one `Idle` session. |
| Action `flat` | The request ran in flat mode because of the soft line. |
| Action `reject` | The hard line evicted sessions and served the request in flat mode. The action is `reject`, also when the proxy evicted sessions. |

A flat run starts a CLI process too. The proxy does not refuse a flat run for
a memory reason. The container limit and the OOM score protect a flat run.

## Why the cap per credential is not sufficient

The gateway sends one subscription token for both claude deployments. All
sessions of today share one credential. The global cap and the memory line
bound the concurrency, not the cap per credential.

## OOM score

| Rule | Detail |
|---|---|
| Value | The proxy starts each CLI with `oom_score_adj` 500. |
| How | The proxy writes the value in the child process between `fork` and `exec`. See [04-07-rust-shape.example.md](04-07-rust-shape.example.md). |
| Effect | At the limit, the kernel stops a CLI before it stops the proxy. The proxy does not change its own score. The default score is 0. |
| Children | The shim is a child of the CLI. It inherits the score. |
| Limit of the rule | A process can raise its own score. It cannot lower the score without a privilege. |

## The proxy as the first process to survive

At the hard line, the proxy is the process that must survive. It holds the
registry and the HTTP server. The order of the victims at the limit is then:
first a CLI, then the shim processes, and last the proxy.

## 503

The proxy answers 503 `api_error` with `retry-after: 5` only when a flat run
cannot start its CLI process. Example: the process start returns an error of
the operating system.

| Situation | Answer |
|---|---|
| The memory line refuses a live session | Flat run, HTTP 200 when the run succeeds. |
| The start of the CLI of a flat run fails | 503, `retry-after: 5`. The message names the error of the operating system: `claude could not start: No such file or directory (os error 2)`. |

## Log line

`memory anon=<MiB> current=<MiB> max=<MiB> sessions=<n> action=<evict|flat|reject>`

The proxy writes the line when a request reaches a line. It writes no line
below the soft line.

## What v2 does not set

- `memory.high`. Compose has no documented key for it. `mem_reservation` is a
  different setting. See [07-open-questions.md](07-open-questions.md).
