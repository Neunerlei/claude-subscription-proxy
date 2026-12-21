# CLIProxyAPI against claude-subscription-proxy v2 — 2026-12-17

A colleague recommended CLIProxyAPI (`router-for-me/CLIProxyAPI`, in the
local documentation library). The author asked whether it is what v2 builds.
This is the report of a research agent, read-only, with the evidence it found
in the repository and the docs of that library. Web sources are marked.

## Direct answer

No. CLIProxyAPI is a different product for an adjacent problem: a Go,
multi-provider, multi-account protocol gateway. One runs a Claude OAuth login
INSIDE it (it stores and refreshes the credential in auth files); it then
calls `api.anthropic.com/v1/messages` directly over HTTP, with each request
disguised as Claude Code traffic ("cloaking"). It never runs the official
`claude` CLI. v2 is the opposite on the three axes that matter: the
credential rides with each request and is stored nowhere; the official CLI
is the client; one provider (the Claude subscription), with live sessions as
the mechanism.

On prompt caching CLIProxyAPI would probably capture most of the gain that
v2 measured (it does not render the history again; it pins `cache_control`
markers; it offers a session affinity per account) — an inference from the
code, not a measurement. The credential model is the decisive mismatch: "the
proxy stores no credential" is not possible in CLIProxyAPI as built.

## Comparison

| Property | v2 | CLIProxyAPI | Evidence (CLIProxyAPI) |
|---|---|---|---|
| How the subscription is used | The official `claude` CLI, driven over stdin and stdout | The OAuth login of Claude Code, re-implemented in Go; HTTP POST straight to `api.anthropic.com/v1/messages?beta=true`; no CLI process | `internal/auth/claude/anthropic_auth.go` L25-33 (the client id is the one of Claude Code); `claude_executor.go` L31-32; `claude_executor_beta_passthrough_test.go` L29 |
| Credential storage | None: the token of each request | OAuth tokens in auth files, refresh, a pool of accounts | `claude_executor_request.go` L2114-2125; `config.example.yaml` L176-188 |
| Token per request | The core of the design | Not found: clients authenticate with the keys of the proxy itself | `config.example.yaml` L176-184 |
| Cache over a session | A live CLI process per conversation; measured (`cache_r` 1054 → 3653, `cache_w` 190 → 147) | A stateless client: the history of the caller is the request body; `cache_control` on the system block; cache TTL 1 h on OAuth profiles; a date pin to protect the prefix; a session affinity for the cache — OFF by default | `internal/misc/claude_code_instructions.txt` L1; `config.example.yaml` L287-293, L603-605, L624-626 |
| Tools of the client | Relayed to the caller through the shim | The same in effect: the tools ride in the body; no execution in the executor | `code_handlers.go` L76-97 |
| Anthropic Messages API | `/v1/messages`, stream and non-stream, tools | `/v1/messages`, `count_tokens`, models, SSE; plus OpenAI Chat and Responses, Gemini | `internal/api/server_routes.go` L70-110 |
| Subscription exhausted | A hard 429; the gateway falls back | The credential cools down and another account takes the request; the error to the caller when all cool: not found | `sdk/cliproxy/auth/claude_ratelimit_cooldown_test.go` L66-67; `conductor_alias_cooldown_test.go` L57-83 |
| Quota per credential | `/quota`, `quota.json` | Per account, with cooldown; no built-in statistics since v6.10.0 | README, "Usage Statistics" |
| Deployment | One Rust binary with the relay subcommand; image; port 3456 | Go binary; image; port 8317; compose and a cluster compose; a management API | `Dockerfile` L1-37 |
| Size | Rust, about 26,500 lines, 440 tests | Go, 42 packages under `internal/` alone | the tree of the library |
| Maturity, license | v2.0, one user, not pushed | MIT; 1,223 tags; v8.1.29 of 2026-12-16 | `LICENSE`; the tags of the repository |
| Providers | Claude only (a non-goal to add more) | Kimi, OpenAI and Codex, Claude, Gemini and Antigravity, xAI, Meta, Devin, Copilot, Vertex, OpenAI-compatible upstreams | the table of the README |
| Posture towards the terms of Anthropic | The token is used by the real Claude Code only | A fabricated identity of Claude Code ("disguises cloaked requests as the interactive Claude Code CLI"), a map of the header casing, a uTLS fingerprint, a user agent `claude-cli/2.1.321 (external, cli)` by default; no statement on the terms in the repository | `internal/config/claude_cloak.go` L10-14; `claude_executor_request.go` L2062-2075; `config.example.yaml` L651 |

## The cache question

The waste of the flat mode would not exist in CLIProxyAPI — by inference.
The 54% of cache writes come from OUR construction: the whole conversation
rendered into one user message per request, so the cacheable prefix never
grows. CLIProxyAPI sends the history of the caller as it is, like any API
client, and the repository shows deliberate cache engineering. Two caveats:
the cache is per account, and the session affinity is off by default — with
more than one account, the rotation would bounce a conversation between
accounts and destroy the reuse; and the cloaking replaces the system prompt of
the caller with the one of Claude Code by default. Not measured: run one
account, a conversation of two turns with a tool, read the usage of each
request (the method of round 2 of the local checks).

## Options

- (a) Keep v2. What remains: the validation of the fix of the chained calls
  against the real CLI (blocked by the monthly limit of the org), the checks
  on piglet. What stays: no stored credential, the real Claude Code as the
  client, the hard 429 for the gateway, the exact fit into the two
  deployments of the gateway, the learning goal.
- (b) Replace v2. Lost: the token per request (not possible without a fork),
  the posture of the real CLI, the contract of the hard 429, the learning
  goal. To build around it: the deployments of the gateway, the session
  affinity, the cloaking per credential. Risks: the posture towards the
  terms, a dependency with several releases a week.
- (c) Both: CLIProxyAPI for other providers, v2 for Claude. No conflict, one
  service more; no need today (the gateway routes two model groups to the
  proxy).
- (d) One thing to borrow: the reasoning on the session affinity and the
  cache confirms the design of v2.

## Policy (web, third-party reporting — not the text of Anthropic)

Several sources of 2026 report that the usage policy of Anthropic (in effect
2026-11-12) prohibits "reselling, proxying or routing requests through
consumer subscriptions, as well as falsifying the client identity". That
touches the premise of BOTH projects. The cloaking of CLIProxyAPI maps onto
the clause on the identity; v2 makes the real binary of Claude Code the
client. Sources:
https://gigazine.net/gsc_news/en/20260220-anthropic-third-party-block ,
https://kersai.com/anthropic-killed-third-party-claude-access-heres-every-workaround-that-still-works ,
https://help.apiyi.com/en/anthropic-claude-subscription-third-party-tools-openclaw-policy-en.html .
The page of Anthropic itself was not read: treat the wording as unverified.

## Not verified

1. The cache behavior of CLIProxyAPI in practice (the experiment above).
2. The error to the caller when every credential is exhausted.
3. The text of the policy of Anthropic.
4. The size and the test count of CLIProxyAPI (counted from the tree).
5. LiteLLM in front of CLIProxyAPI (inferred from the routes; never run).
