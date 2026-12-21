# 4.6. Conversation id from the client

## Contract

The proxy needs a stable name for a conversation. The base mechanism works for
every client: the proxy matches the history of the request against the
transcript of a session. A session header is an optional accelerator for
clients that send one.

- Content match is the base for every client.
- The header selects a session. The transcript check confirms the continuation.
  A header alone never continues a session.
- The proxy never logs a forwarded header.
- The proxy is client-agnostic. No client has a place in the plan.

Source: Part 6 of `IDEA.md`, Decisions question 11.

## The base: content match

Each request carries the complete conversation. The proxy hashes the messages
and compares them with the transcript of each candidate session. The rules are
in [04-04-session-lifecycle.md](04-04-session-lifecycle.md).

## The accelerator: a session header

| Rule | Detail |
|---|---|
| Accepted names | `x-litellm-session-id`, `x-session-id`, and any header with the form `x-<vendor>-session-id`. |
| Order | When the request has more than one accepted header, the proxy uses the first name of the list. `x-<vendor>-session-id` comes last. |
| Value | An opaque string. The proxy compares values for equality only. Any non-empty value counts; a header with an empty value is no header. |
| Effect | The header makes the set of candidates smaller: only the live sessions of the credential that hold the same value. |
| Check | The transcript check confirms the continuation in every case. |
| Unknown headers | The proxy ignores them and logs none of them. |
| Log | The lines `session open` and `session continue` carry `hint=<yes\|no>`. The value is never in a log line. |

- The proxy reads the header from the first day.
- LiteLLM has a rule for the value: letters, digits, hyphen and underscore, at
  least 8 characters. The proxy has no rule for the value. LiteLLM drops a
  value of another form from its logs.

## Security rule

A client-supplied header makes the lookup smaller. It does not open a session:

1. The header selects sessions of the same credential key only.
2. The transcript check must confirm that the request is a continuation.
3. The pins must be equal.

A request with the session id of another conversation never continues that
conversation. When the named session is not a candidate, the proxy ignores the
header and uses the content match.

## Gateway setting

The header reaches the proxy only through the forwarding setting of the
gateway. The setting is client-agnostic.

`piglet/ai/litellm/config.yaml` gets this top-level key:

```yaml
model_group_settings:
  forward_client_headers_to_llm_api:
    - claude-sonnet-5-5
    - claude-opus-5-5
```

| Rule | Detail |
|---|---|
| Content of the list | Model group names. The list does not hold header names. |
| Groups | The two groups are the only deployments with the route to the proxy. |
| Scope | The setting sends every client header with a name that starts with `x-`, except `x-stainless*`. It also sends `anthropic-beta*`. It never sends `x-litellm-api-key`. |
| Consequence for the credential | The `x-api-key` of a client reaches the proxy. This is why the Bearer token wins. See [01-01-contracts-and-stability.md](01-01-contracts-and-stability.md). |
| Availability | The key exists in gateway version v1.111.1 (`litellm/proxy/litellm_pre_call_utils.py` at the tag `v1.111.1`). |
| Activation | The gateway reads `config.yaml` at start. The change needs a redeploy of the gateway. |
| Verification | The lines `session open ... hint=yes` in the log of the proxy after the deploy. |

An earlier note gave the list as header names. That is wrong: the list holds
model group names.

## Side benefit

LiteLLM groups its logs by conversation when a client sends a session header.
The order of the headers in LiteLLM: `x-litellm-trace-id`, `x-litellm-session-id`,
any `x-<vendor>-session-id`, then `x-session-id`.

## README example, not a step of the plan

The README shows how a client can send the header. The example is a plugin of
OpenCode. The plugin lives on the machine of the client.

Location: `.opencode/plugins/<name>/index.ts`. OpenCode loads the directory
automatically. The hook sets the header on the requests of the main
conversation only:

```ts
await ctx.session.hook("http.request", (event) => {
  event.request.headers.set("x-litellm-session-id", event.sessionID)
})
```

`event.kind` is `primary`, `compaction`, `title` or `generate`. Stamp only
`kind === "primary"`.

Reason (author, Decisions question 11): not everyone uses OpenCode.

## What the proxy does not do

- The proxy does not require a header.
- The proxy does not store the value on disk.
- The proxy does not send the value to the CLI.
