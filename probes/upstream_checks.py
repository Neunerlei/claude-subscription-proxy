#!/usr/bin/env python3
"""Small client of the LiteLLM gateway for the upstream checks P1, P7 and P8
(plan file 04-11-probes.md).

The script drives one conversation per command against the Anthropic
Messages API of the gateway: POST <base-url>/v1/messages with the headers
x-api-key (the virtual key, read from the environment and never printed),
anthropic-version: 2023-06-01, content-type: application/json and
x-litellm-session-id (the session header the proxy reads as the accelerator
of its session match). The route is /v1/messages: the two claude deployments
of piglet/ai/litellm/config.yaml declare mode: anthropic_messages, and the
gateway serves that API under /v1/messages — the proxy behind them serves
POST /v1/messages too, so no other path is needed. The script executes no
tool: it sends fixed tool_result blocks with short or sized texts, so every
answer comes from the model's view of the result.

Commands:

  two-calls                 one request with one tool definition (read_file
                            with a string argument path) and a user message
                            that asks for both calls in ONE response ("Make
                            BOTH tool calls in this one response"). Prints
                            the status, the stop_reason, the number of
                            tool_use blocks and their names, and the verdict
                            line: both calls reached the caller, or - when
                            the answer holds another number of blocks - the
                            run does not decide P8. The continuation sends
                            the fixed tool_result blocks (is_error false,
                            short texts) for the blocks that came back and
                            prints the status and the first 200 characters
                            of the answer. This is P8.
  big-result <characters>   a request that needs one call; the continuation
                            carries one text result of exactly that many
                            characters (a repeated sentence). Prints the
                            status of the continuation and the first 200
                            characters of the answer. This is P7 (60,000
                            and 600,000).
  error-result <characters> the same with is_error: true. This is P7
                            (40,000).
  two-turns                 the deterministic form of P1 (a conversation
                            with two user turns and a tool call), driven in
                            three requests: request 1 carries the read_file
                            tool definition and asks for one call ("Read
                            a.txt with the tool, then answer in one short
                            sentence."). With a tool_use block in the answer,
                            request 2 continues with the fixed tool_result
                            only (is_error false) and request 3 adds the
                            second user turn ("Say two."); without a call,
                            the script says so and sends the second user turn
                            right after (two requests, two user turns). Every
                            request carries the tool definition and ends in
                            exactly one user turn (a tool_result tail or one
                            new-user tail), so the proxy can log session
                            continue kind=tool_results and kind=user and
                            turn ok mode=live with turn=1, turn=2 and turn=3
                            (turn=1 and turn=2 without the call). Prints the
                            status and the text of each answer, and the
                            verdict line naming the proxy log lines of P1.
                            This is P1 through the script.

After each command the script prints the proxy log lines to look for.

Arguments:

  --base-url <url>     the gateway, for example https://ai.datenknoten.eu
  --key-env <name>     name of the environment variable that holds the
                       virtual key; the value is read from the environment
                       and never printed
  --model <name>       model group to call (default claude-sonnet-5-5)
  --session-id <id>    value of the x-litellm-session-id header (default
                       "probe-" plus 16 hex characters)
  --timeout <seconds>  per-request timeout (default 600)

Exit codes: 0 when every request got HTTP 200 and, for two-calls, the
first answer held exactly two tool_use blocks; 1 otherwise (a bad status, a
transport error, or a two-calls run whose first answer did not hold two
blocks - that run does not decide P8); 2 for a usage error. On a bad status
the script prints the status and the body of the gateway cut to 300
characters. The verdict line of two-calls carries the P8 finding for the
record.
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import sys
import urllib.error
import urllib.request

ANTHROPIC_VERSION = "2023-06-01"
MESSAGES_PATH = "/v1/messages"
SESSION_HEADER = "x-litellm-session-id"
ANSWER_PREVIEW = 200  # characters of an answer shown in the output
BODY_PREVIEW = 300  # characters of an error body shown in the output

# The one tool definition of the commands that need calls. The proxy relays
# it; the script never executes it and always answers with fixed results.
READ_FILE_TOOL = {
    "name": "read_file",
    "description": "Read a text file and return its content.",
    "input_schema": {
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "File to read."},
        },
        "required": ["path"],
    },
}

# The user prompts: the two-call prompt of P8 asks for both calls in ONE
# response explicitly - the plain form ("one call each") made the model send
# a single call through the proxy in the first real run. The one-call prompt
# precedes the sized results of P7.
PROMPT_TWO_CALLS = (
    "Read a.txt and b.txt now. Make BOTH tool calls in this one response, "
    "one call per file. Do not answer before both calls."
)
PROMPT_ONE_CALL = "Read a.txt, then answer in one sentence."

# The user messages of two-turns (the deterministic form of P1): the first
# asks for the one tool call, the second is the bare next user turn. The
# requests still carry the tool definition so the live session keeps its
# tool pins (and so the proxy takes the live path at all).
TWO_TURNS_MESSAGE_ONE = "Read a.txt with the tool, then answer in one short sentence."
TWO_TURNS_MESSAGE_TWO = "Say two."

# The fixed text of the tool_result the script sends when the model answers
# the first turn with a tool call anyway.
TWO_TURNS_FIXED_RESULT = "read ok."

# The fixed short texts of the two tool_result blocks, in block order.
FIXED_RESULT_TEXTS = ["a.txt: read ok.", "b.txt: read ok."]

# The repeated sentence of the sized results (P7); repeated and cut to the
# exact character count the command names.
RESULT_SENTENCE = "Probe result line: the CLI has to keep a tool result of this size intact. "

# A relayed tool result above this size makes the CLI's shim replace it and
# the proxy closes the session with reason=oversize (plan 07-open-questions,
# known accepted limitations), so the log note depends on it.
OVERSIZE_LIMIT_CHARS = 500000


def build_result_text(characters: int) -> str:
    """Build a text of exactly the given number of characters.

    characters: exact length of the result text (a repeated sentence, cut).
    """
    repeats = characters // len(RESULT_SENTENCE) + 1
    return (RESULT_SENTENCE * repeats)[:characters]


def cut(text: str, limit: int) -> str:
    """Return the text cut to the limit, with a marker when it was cut.

    text:  the text to bound.
    limit: maximum number of characters to show.
    """
    if len(text) <= limit:
        return text
    return text[:limit] + f"... [cut at {limit} characters]"


def answer_text(content: object) -> str:
    """Join the text blocks of a response content array into the answer text.

    content: the content value of a Messages response (a list of blocks, or
             a string from a lenient server).
    """
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return ""
    parts = [
        block.get("text", "")
        for block in content
        if isinstance(block, dict) and block.get("type") == "text"
    ]
    return "\n".join(part for part in parts if part)


def tool_uses(content: object) -> list[dict]:
    """Return the tool_use blocks of a response content array, in order.

    content: the content value of a Messages response.
    """
    if not isinstance(content, list):
        return []
    return [
        block
        for block in content
        if isinstance(block, dict) and block.get("type") == "tool_use"
    ]


def send_message(
    base_url: str,
    key: str,
    session_id: str,
    model: str,
    payload: dict,
    timeout: float,
) -> tuple[int | None, object, str]:
    """POST one Messages request to the gateway.

    base_url:   root URL of the gateway (no path).
    key:        virtual key for the x-api-key header; never printed.
    session_id: value of the x-litellm-session-id header.
    model:      model group name to route to.
    payload:    the Messages request body.
    timeout:    per-request timeout in seconds.
    Returns (status, parsed body or None, raw body text); status is None on
    a transport error, with the error text in the raw body slot.
    """
    url = base_url.rstrip("/") + MESSAGES_PATH
    data = json.dumps(payload).encode("utf-8")
    headers = {
        "x-api-key": key,
        "anthropic-version": ANTHROPIC_VERSION,
        "content-type": "application/json",
        SESSION_HEADER: session_id,
    }
    request = urllib.request.Request(url, data=data, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            raw = response.read().decode("utf-8", errors="replace")
            status = response.status
    except urllib.error.HTTPError as error:
        raw = error.read().decode("utf-8", errors="replace")
        status = error.code
    except (urllib.error.URLError, TimeoutError, OSError) as error:
        return None, None, f"transport error: {error}"
    try:
        return status, json.loads(raw), raw
    except json.JSONDecodeError:
        return status, None, raw


def print_bad(status: int | None, raw: str) -> None:
    """Print a failed request: the status (or the transport note) and the body.

    status: HTTP status, or None on a transport error.
    raw:    the raw body, or the transport error text when status is None.
    """
    if status is None:
        print(f"  request failed: {raw}")
    else:
        print(f"  HTTP {status}; body (cut to {BODY_PREVIEW} characters): {cut(raw, BODY_PREVIEW)}")


def request_ok(status: int | None, body: object, raw: str) -> bool:
    """Check a response: HTTP 200 with a parseable JSON body.

    status: HTTP status, or None on a transport error.
    body:   the parsed body, or None when it did not parse.
    raw:    the raw body text, printed when the request failed.
    """
    if status != 200 or body is None:
        print_bad(status, raw)
        return False
    return True


def print_log_notes(command: str, characters: int | None = None) -> None:
    """Print the proxy log lines to look for after a command (04-11).

    command:    the command that ran.
    characters: size argument of big-result/error-result, None otherwise.
    """
    if command == "two-calls":
        print("Log lines to look for (P8) in the proxy log:")
        print("  - relay sess=<id8 or -> calls=2 names=read_file,read_file")
        print("  - response end sess=<id8> signal=<message_stop|tools_call|user_result|result> (DEBUG level)")
        print("  - turn ok ... turn=1 and turn=2 with the same sess= (mode=flat lines mean the session fell back)")
        print("  - no session lost sess=<id8> reason=unrelayed")
    elif command == "big-result":
        print("Log lines to look for (P7) in the proxy log:")
        if characters is not None and characters > OVERSIZE_LIMIT_CHARS:
            print("  - session fall back sess=<id8> reason=oversize: a result above 500,000 characters closes the session")
            print("  - a turn ok line after the fall back (the request is a fresh start), and the answer arrives")
        else:
            print("  - session continue sess=<id8> kind=tool_results")
            print("  - turn ok ... turn=2: the session continues with the result")
    elif command == "error-result":
        print("Log lines to look for (P7) in the proxy log:")
        print("  - session continue sess=<id8> kind=tool_results and turn ok ...: the session continues")
        print("  - no reason=oversize line: error results never fall back")
        print("  - the model reports the error in its answer")
    elif command == "two-turns":
        print("Log lines to look for (P1) in the proxy log:")
        print("  - session open sess=<id8> cred=<key> hint=<yes|no>")
        print("  - with the tool call: session continue sess=<id8> kind=tool_results, then session continue sess=<id8> kind=user with the same sess=")
        print("  - without the call: session continue sess=<id8> kind=user with the same sess=")
        print("  - turn ok mode=live with the same sess=: turn=1, turn=2 and turn=3 (turn=1 and turn=2 without the call)")


def run_two_calls(base_url: str, key: str, session_id: str, model: str, timeout: float) -> bool:
    """Run the two-calls command (P8): one response should carry two calls.

    base_url:   root URL of the gateway.
    key:        virtual key, never printed.
    session_id: value of the session header.
    model:      model group name.
    timeout:    per-request timeout in seconds.
    The prompt asks for both calls in one response explicitly. When the
    first answer holds another number of tool_use blocks than two, the
    verdict line says so and the run does not decide P8: the exit code is
    then 1, while the continuation still sends the results that came back
    and prints the final answer.
    Returns True when every request got HTTP 200 and the first answer held
    exactly two tool_use blocks.
    """
    print("== two-calls (P8) ==")
    payload = {
        "model": model,
        "max_tokens": 1024,
        "tools": [READ_FILE_TOOL],
        "messages": [{"role": "user", "content": PROMPT_TWO_CALLS}],
    }
    status, body, raw = send_message(base_url, key, session_id, model, payload, timeout)
    if not request_ok(status, body, raw):
        return False
    content = body["content"] if isinstance(body, dict) else []
    calls = tool_uses(content)
    print(f"request 1: HTTP {status}")
    print(f"  stop_reason={body.get('stop_reason')}")
    names = ", ".join(str(call.get("name")) for call in calls) or "-"
    print(f"  tool_use blocks: {len(calls)} ({names})")
    both = len(calls) == 2
    if both:
        print("  verdict: both tool calls reached the caller (2 of 2)")
    else:
        print(
            f"  verdict: expected 2 tool_use blocks, got {len(calls)}: "
            f"the model did not make both calls - P8 is not decided by this run"
        )
    if not calls:
        print("  no tool_use block came back: no continuation to send")
        print_log_notes("two-calls")
        return False
    if not both:
        print(f"  sending the continuation with the {len(calls)} tool_result block(s) that came back")
    tool_results = [
        {
            "type": "tool_result",
            "tool_use_id": call["id"],
            "content": FIXED_RESULT_TEXTS[index] if index < len(FIXED_RESULT_TEXTS) else "read ok.",
            "is_error": False,
        }
        for index, call in enumerate(calls)
    ]
    payload = {
        "model": model,
        "max_tokens": 1024,
        "tools": [READ_FILE_TOOL],
        "messages": [
            {"role": "user", "content": PROMPT_TWO_CALLS},
            {"role": "assistant", "content": content},
            {"role": "user", "content": tool_results},
        ],
    }
    status, body, raw = send_message(base_url, key, session_id, model, payload, timeout)
    if not request_ok(status, body, raw):
        return False
    print(f"request 2 (continuation): HTTP {status}")
    print(f"  answer (first {ANSWER_PREVIEW} characters): {cut(answer_text(body.get('content')), ANSWER_PREVIEW)}")
    print_log_notes("two-calls")
    return both


def run_sized_result(
    base_url: str,
    key: str,
    session_id: str,
    model: str,
    timeout: float,
    characters: int,
    is_error: bool,
) -> bool:
    """Run big-result or error-result (P7): one call, one sized text result.

    base_url:   root URL of the gateway.
    key:        virtual key, never printed.
    session_id: value of the session header.
    model:      model group name.
    timeout:    per-request timeout in seconds.
    characters: exact size of the result text.
    is_error:   the tool_result is_error flag (True for error-result).
    Returns True when every request got HTTP 200.
    """
    label = "error-result" if is_error else "big-result"
    print(f"== {label} {characters} (P7) ==")
    payload = {
        "model": model,
        "max_tokens": 1024,
        "tools": [READ_FILE_TOOL],
        "messages": [{"role": "user", "content": PROMPT_ONE_CALL}],
    }
    status, body, raw = send_message(base_url, key, session_id, model, payload, timeout)
    if not request_ok(status, body, raw):
        return False
    content = body["content"] if isinstance(body, dict) else []
    calls = tool_uses(content)
    print(f"request 1: HTTP {status}")
    print(f"  stop_reason={body.get('stop_reason')}")
    print(f"  tool_use blocks: {len(calls)}")
    if len(calls) != 1:
        print(f"  expected one tool_use block, got {len(calls)}: no continuation to send")
        print_log_notes(label, characters)
        return True
    result = {
        "type": "tool_result",
        "tool_use_id": calls[0]["id"],
        "content": build_result_text(characters),
        "is_error": is_error,
    }
    payload = {
        "model": model,
        "max_tokens": 1024,
        "tools": [READ_FILE_TOOL],
        "messages": [
            {"role": "user", "content": PROMPT_ONE_CALL},
            {"role": "assistant", "content": content},
            {"role": "user", "content": [result]},
        ],
    }
    status, body, raw = send_message(base_url, key, session_id, model, payload, timeout)
    if not request_ok(status, body, raw):
        return False
    print(f"request 2 (continuation): HTTP {status}")
    print(f"  answer (first {ANSWER_PREVIEW} characters): {cut(answer_text(body.get('content')), ANSWER_PREVIEW)}")
    print_log_notes(label, characters)
    return True


def run_two_turns(base_url: str, key: str, session_id: str, model: str, timeout: float) -> bool:
    """Run the two-turns command (P1) in its deterministic three-request form.

    base_url:   root URL of the gateway.
    key:        virtual key, never printed.
    session_id: value of the session header.
    model:      model group name.
    timeout:    per-request timeout in seconds.
    Request 1 asks for one read_file call. With a tool_use block in the
    answer, request 2 continues with the fixed tool_result only and request
    3 adds the second user turn; without a call, request 2 adds the second
    user turn right after. Every request ends in exactly one user turn (a
    tool_result tail or one new-user tail): a mixed tail classifies as
    TailShape::Other in the proxy and would fall back (reason=shape).
    Returns True when every request got HTTP 200.
    """
    print("== two-turns (P1) ==")
    payload = {
        "model": model,
        "max_tokens": 256,
        "tools": [READ_FILE_TOOL],
        "messages": [{"role": "user", "content": TWO_TURNS_MESSAGE_ONE}],
    }
    status, body, raw = send_message(base_url, key, session_id, model, payload, timeout)
    if not request_ok(status, body, raw):
        return False
    first_content = body["content"] if isinstance(body, dict) else []
    calls = tool_uses(first_content)
    print(f"turn 1: HTTP {status}")
    print(f"  answer: {answer_text(first_content)}")
    history = [
        {"role": "user", "content": TWO_TURNS_MESSAGE_ONE},
        {"role": "assistant", "content": first_content},
    ]
    if calls:
        # The prompt asked for the call; the continuation carries the fixed
        # tool_result and nothing else.
        print("  the model called the tool: sending the fixed tool_result (is_error false)")
        history.append(
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": calls[0]["id"],
                        "content": TWO_TURNS_FIXED_RESULT,
                        "is_error": False,
                    }
                ],
            }
        )
        payload = {
            "model": model,
            "max_tokens": 256,
            "tools": [READ_FILE_TOOL],
            "messages": history,
        }
        status, body, raw = send_message(base_url, key, session_id, model, payload, timeout)
        if not request_ok(status, body, raw):
            return False
        second_content = body["content"] if isinstance(body, dict) else []
        print(f"turn 2: HTTP {status}")
        print(f"  answer: {answer_text(second_content)}")
        history.append({"role": "assistant", "content": second_content})
    else:
        # The conversation still runs two user turns in one session; the
        # second user turn simply follows the first answer directly.
        print("  the model did not call the tool: sending the second user turn right after")
    # The second user turn rides alone in its request, so the proxy logs
    # session continue kind=user for it.
    history.append({"role": "user", "content": TWO_TURNS_MESSAGE_TWO})
    payload = {
        "model": model,
        "max_tokens": 256,
        "tools": [READ_FILE_TOOL],
        "messages": history,
    }
    status, body, raw = send_message(base_url, key, session_id, model, payload, timeout)
    if not request_ok(status, body, raw):
        return False
    final_content = body["content"] if isinstance(body, dict) else []
    print(f"turn 3: HTTP {status}" if calls else f"turn 2: HTTP {status}")
    print(f"  answer: {answer_text(final_content)}")
    if calls:
        print(
            "  verdict (P1): one session open sess=<id8>, one session continue sess=<id8> kind=tool_results, "
            "one session continue sess=<id8> kind=user with the same sess=, and turn ok mode=live ... "
            "turn=1, turn=2 and turn=3"
        )
    else:
        print(
            "  verdict (P1): one session open sess=<id8>, one session continue sess=<id8> kind=user "
            "with the same sess=, and turn ok mode=live ... turn=1 and turn=2"
        )
    print_log_notes("two-turns")
    return True


def main(argv: list[str] | None = None) -> int:
    """Parse the arguments and run one command.

    argv: argument list as sys.argv[1:] would give it (None: the real argv).
    Returns the process exit code (0 all HTTP 200, 1 otherwise, 2 usage).
    """
    parser = argparse.ArgumentParser(
        prog="upstream_checks.py",
        description="Upstream checks P1, P7 and P8 against the gateway (see the module docstring).",
    )
    parser.add_argument("--base-url", required=True, metavar="URL", help="root URL of the gateway")
    parser.add_argument(
        "--key-env",
        required=True,
        metavar="NAME",
        help="environment variable that holds the virtual key (the value is never printed)",
    )
    parser.add_argument(
        "--model",
        default="claude-sonnet-5-5",
        metavar="NAME",
        help="model group to call (default: claude-sonnet-5-5)",
    )
    parser.add_argument(
        "--session-id",
        default=None,
        metavar="ID",
        help="value of the x-litellm-session-id header (default: probe- plus 16 hex characters)",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=600.0,
        metavar="SECONDS",
        help="per-request timeout in seconds (default: 600)",
    )
    parser.add_argument(
        "command",
        choices=["two-calls", "big-result", "error-result", "two-turns"],
        help="the check to run",
    )
    parser.add_argument(
        "characters",
        nargs="?",
        type=int,
        default=None,
        metavar="CHARACTERS",
        help="result size for big-result and error-result",
    )
    args = parser.parse_args(argv)

    if args.command in ("big-result", "error-result"):
        if args.characters is None:
            parser.error(f"{args.command} needs a character count")
        if args.characters < 1:
            parser.error(f"{args.command} needs a character count of at least 1")
    elif args.characters is not None:
        parser.error(f"{args.command} takes no character count")

    key = os.environ.get(args.key_env, "")
    if not key:
        # Print the name, never the value; the value never enters the output.
        print(f"upstream_checks: environment variable {args.key_env} is not set", file=sys.stderr)
        return 2

    session_id = args.session_id or ("probe-" + secrets.token_hex(8))
    common = (args.base_url, key, session_id, args.model, args.timeout)
    if args.command == "two-calls":
        ok = run_two_calls(*common)
    elif args.command == "big-result":
        ok = run_sized_result(*common, args.characters, is_error=False)
    elif args.command == "error-result":
        ok = run_sized_result(*common, args.characters, is_error=True)
    else:
        ok = run_two_turns(*common)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
