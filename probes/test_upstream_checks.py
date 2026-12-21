"""Tests for probes/upstream_checks.py.

The tests run a mock of the gateway on 127.0.0.1 with a free port (an
http.server in a thread) that answers fixed Messages responses. They check
that the four commands send the expected requests (method, path, headers,
JSON shapes, the exact size of the result text), that the captured output
holds the verdict lines and never the key, and that the server stops at the
end of each test.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import upstream_checks as checks


# Fixed Messages responses of the mock, in the shape of the Anthropic API.
TWO_TOOL_USES = {
    "id": "msg_two_calls",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [
        {"type": "tool_use", "id": "toolu_a", "name": "read_file", "input": {"path": "a.txt"}},
        {"type": "tool_use", "id": "toolu_b", "name": "read_file", "input": {"path": "b.txt"}},
    ],
    "stop_reason": "tool_use",
    "usage": {"input_tokens": 10, "output_tokens": 20},
}

ONE_TOOL_USE = {
    "id": "msg_one_call",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [{"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.txt"}}],
    "stop_reason": "tool_use",
    "usage": {"input_tokens": 10, "output_tokens": 20},
}

FINAL_ANSWER = {
    "id": "msg_final",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [{"type": "text", "text": "Read a.txt and b.txt; both files are fine."}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 30, "output_tokens": 40},
}

TEXT_ONE = {
    "id": "msg_text_one",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [{"type": "text", "text": "One."}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 5, "output_tokens": 5},
}

TEXT_TWO = {
    "id": "msg_text_two",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [{"type": "text", "text": "Two."}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 8, "output_tokens": 6},
}

# Answered when a command sends more requests than the script holds.
SPARE_RESPONSE = TEXT_TWO


def make_gateway(script: list[dict], fail_count: int = 0) -> tuple[ThreadingHTTPServer, threading.Thread, list[dict]]:
    """Start a mock gateway on 127.0.0.1 with a free port.

    script:     fixed responses, answered in order; the last one is reused
                when the commands send more requests than the script holds.
    fail_count: number of initial requests answered with HTTP 500.
    Returns (server, thread, records); every record holds the method, the
    path, the headers and the parsed JSON body of one request.
    """
    records: list[dict] = []
    state = {"fails": fail_count}

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            """Answer one POST with the next scripted response."""
            length = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(length)
            records.append(
                {
                    "method": self.command,
                    "path": self.path,
                    "headers": {name.lower(): value for name, value in self.headers.items()},
                    "json": json.loads(raw.decode("utf-8")),
                }
            )
            if state["fails"] > 0:
                state["fails"] -= 1
                body = b'{"error":{"type":"api_error","message":"boom"}}'
                self.send_response(500)
            else:
                response = script.pop(0) if script else SPARE_RESPONSE
                body = json.dumps(response).encode("utf-8")
                self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: object) -> None:  # noqa: A002 - stdlib signature
            """Stay quiet: no request log lines in the test output."""

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
    thread.start()
    return server, thread, records


class GatewayTestCase(unittest.TestCase):
    """Base: a mock gateway per test, stopped at the end of each test."""

    KEY_ENV = "PROBE_TEST_KEY"
    KEY = "sk-test-virtual-key-never-print"
    SESSION_ID = "probe-abcdef0123456789"

    def setUp(self) -> None:
        self.script: list[dict] = []
        self.server, self.thread, self.records = make_gateway(self.script)
        self.addCleanup(self.stop_server)
        os.environ[self.KEY_ENV] = self.KEY

    def stop_server(self) -> None:
        """Stop the mock gateway: no thread may survive the test."""
        os.environ.pop(self.KEY_ENV, None)
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        self.assertFalse(self.thread.is_alive(), "the mock gateway thread survived the test")

    def base_args(self) -> list[str]:
        """The arguments every run shares: the base URL and the key variable."""
        return ["--base-url", f"http://127.0.0.1:{self.server.server_address[1]}", "--key-env", self.KEY_ENV]

    def run_main(self, argv: list[str]) -> tuple[int, str]:
        """Run upstream_checks.main with captured stdout; return (exit code, output).

        argv: the argument list after the program name.
        """
        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            code = checks.main(argv)
        return code, buffer.getvalue()


class TwoCallsTest(GatewayTestCase):
    """The two-calls command (P8)."""

    def test_sends_the_expected_requests(self) -> None:
        self.script.extend([TWO_TOOL_USES, FINAL_ANSWER])
        code, out = self.run_main(self.base_args() + ["--session-id", self.SESSION_ID, "two-calls"])
        self.assertEqual(code, 0, out)
        self.assertEqual(len(self.records), 2, "two-calls sends two requests")

        first, second = self.records
        self.assertEqual(first["method"], "POST")
        self.assertEqual(first["path"], "/v1/messages")
        self.assertEqual(first["headers"]["x-api-key"], self.KEY)
        self.assertEqual(first["headers"]["anthropic-version"], "2023-06-01")
        self.assertTrue(first["headers"]["content-type"].startswith("application/json"))
        self.assertEqual(first["headers"]["x-litellm-session-id"], self.SESSION_ID)
        body = first["json"]
        self.assertEqual(body["model"], "claude-sonnet-5-5")
        self.assertEqual(body["tools"][0]["name"], "read_file")
        self.assertEqual(body["tools"][0]["input_schema"]["properties"]["path"]["type"], "string")
        self.assertEqual(body["messages"][0]["role"], "user")
        # The prompt asks for both calls in ONE response explicitly, and the
        # body carries nothing else new (no tool_choice).
        self.assertIn("Make BOTH tool calls in this one response", body["messages"][0]["content"])
        self.assertNotIn("tool_choice", body)

        # The continuation echoes the assistant blocks and carries two fixed
        # tool_result blocks in block order, is_error false.
        self.assertEqual(second["method"], "POST")
        self.assertEqual(second["path"], "/v1/messages")
        self.assertEqual(second["json"]["messages"][1]["role"], "assistant")
        continuation = second["json"]["messages"][2]
        self.assertEqual(continuation["role"], "user")
        results = continuation["content"]
        self.assertEqual(len(results), 2)
        self.assertEqual([result["tool_use_id"] for result in results], ["toolu_a", "toolu_b"])
        self.assertFalse(any(result["is_error"] for result in results))
        self.assertEqual(results[0]["content"], "a.txt: read ok.")
        self.assertEqual(results[1]["content"], "b.txt: read ok.")

        # The output holds the statuses, the verdict line, and never the key.
        self.assertIn("request 1: HTTP 200", out)
        self.assertIn("stop_reason=tool_use", out)
        self.assertIn("tool_use blocks: 2 (read_file, read_file)", out)
        self.assertIn("request 2 (continuation): HTTP 200", out)
        self.assertIn("verdict: both tool calls reached the caller (2 of 2)", out)
        self.assertNotIn(self.KEY, out)

    def test_one_block_exits_1_and_still_answers(self) -> None:
        # The model made one call although the prompt asked for both: the
        # verdict line says so plainly, the exit code is 1, and the
        # continuation still sends the one result and prints the answer.
        self.script.extend([ONE_TOOL_USE, FINAL_ANSWER])
        code, out = self.run_main(self.base_args() + ["--session-id", self.SESSION_ID, "two-calls"])
        self.assertEqual(code, 1, out)
        self.assertEqual(len(self.records), 2, "the continuation is still sent")
        results = self.records[1]["json"]["messages"][2]["content"]
        self.assertEqual(len(results), 1)
        self.assertEqual(results[0]["tool_use_id"], "toolu_1")
        self.assertIn(
            "verdict: expected 2 tool_use blocks, got 1: "
            "the model did not make both calls - P8 is not decided by this run",
            out,
        )
        self.assertIn("sending the continuation with the 1 tool_result block(s) that came back", out)
        self.assertIn("request 2 (continuation): HTTP 200", out)
        self.assertIn("answer (first 200 characters):", out)
        self.assertNotIn(self.KEY, out)

    def test_no_block_exits_1_without_a_continuation(self) -> None:
        # The model called no tool at all: the same plain verdict with got 0,
        # exit 1, and nothing to continue.
        self.script.extend([FINAL_ANSWER])
        code, out = self.run_main(self.base_args() + ["--session-id", self.SESSION_ID, "two-calls"])
        self.assertEqual(code, 1, out)
        self.assertEqual(len(self.records), 1, "no continuation without a tool_use block")
        self.assertIn(
            "verdict: expected 2 tool_use blocks, got 0: "
            "the model did not make both calls - P8 is not decided by this run",
            out,
        )
        self.assertIn("no tool_use block came back: no continuation to send", out)
        self.assertNotIn(self.KEY, out)


class SizedResultTest(GatewayTestCase):
    """The big-result and error-result commands (P7)."""

    def test_big_result_sends_the_exact_size(self) -> None:
        self.script.extend([ONE_TOOL_USE, FINAL_ANSWER])
        code, out = self.run_main(self.base_args() + ["--session-id", self.SESSION_ID, "big-result", "60000"])
        self.assertEqual(code, 0, out)
        self.assertEqual(len(self.records), 2)
        first, second = self.records
        self.assertEqual(first["path"], "/v1/messages")
        self.assertEqual(first["headers"]["x-litellm-session-id"], self.SESSION_ID)
        self.assertIn("Read a.txt", first["json"]["messages"][0]["content"])
        # The continuation carries one text result of exactly 60000 characters.
        result = second["json"]["messages"][2]["content"][0]
        self.assertEqual(result["type"], "tool_result")
        self.assertEqual(result["tool_use_id"], "toolu_1")
        self.assertFalse(result["is_error"])
        self.assertEqual(len(result["content"]), 60000, "the result text is exactly 60000 characters")
        self.assertIn("request 2 (continuation): HTTP 200", out)
        self.assertIn("answer (first 200 characters):", out)
        self.assertNotIn(self.KEY, out)

    def test_error_result_sends_the_exact_size_and_is_error(self) -> None:
        self.script.extend([ONE_TOOL_USE, FINAL_ANSWER])
        code, out = self.run_main(self.base_args() + ["--session-id", self.SESSION_ID, "error-result", "40000"])
        self.assertEqual(code, 0, out)
        self.assertEqual(len(self.records), 2)
        result = self.records[1]["json"]["messages"][2]["content"][0]
        self.assertEqual(len(result["content"]), 40000, "the result text is exactly 40000 characters")
        self.assertTrue(result["is_error"])
        self.assertNotIn(self.KEY, out)


class TwoTurnsTest(GatewayTestCase):
    """The two-turns command (P1): one user turn per request."""

    def test_tool_call_path_sends_three_requests(self) -> None:
        self.script.extend([ONE_TOOL_USE, FINAL_ANSWER, TEXT_TWO])
        code, out = self.run_main(self.base_args() + ["--session-id", self.SESSION_ID, "two-turns"])
        self.assertEqual(code, 0, out)
        self.assertEqual(len(self.records), 3, "the call path sends three requests")
        first, second, third = self.records
        for record in self.records:
            self.assertEqual(record["method"], "POST")
            self.assertEqual(record["path"], "/v1/messages")
            self.assertEqual(record["headers"]["x-litellm-session-id"], self.SESSION_ID)
            self.assertEqual(record["json"]["tools"][0]["name"], "read_file")
        self.assertEqual(first["json"]["messages"], [{"role": "user", "content": checks.TWO_TURNS_MESSAGE_ONE}])
        # Request 2 continues with the fixed tool_result and nothing else,
        # so the tail is a pure tool_result tail.
        self.assertEqual(second["json"]["messages"][0], {"role": "user", "content": checks.TWO_TURNS_MESSAGE_ONE})
        self.assertEqual(second["json"]["messages"][1], {"role": "assistant", "content": ONE_TOOL_USE["content"]})
        ride = second["json"]["messages"][2]
        self.assertEqual(ride["role"], "user")
        self.assertEqual(len(ride["content"]), 1, "the tool_result rides alone")
        result = ride["content"][0]
        self.assertEqual(result["type"], "tool_result")
        self.assertEqual(result["tool_use_id"], "toolu_1")
        self.assertEqual(result["content"], checks.TWO_TURNS_FIXED_RESULT)
        self.assertFalse(result["is_error"])
        # Request 3 adds the answer of turn 2 and the second user turn, so
        # the tail is one new-user turn.
        self.assertEqual(len(third["json"]["messages"]), 5)
        self.assertEqual(third["json"]["messages"][3], {"role": "assistant", "content": FINAL_ANSWER["content"]})
        self.assertEqual(third["json"]["messages"][4], {"role": "user", "content": checks.TWO_TURNS_MESSAGE_TWO})
        # The statuses and the verdict line name the P1 lines of the call path.
        self.assertIn("turn 1: HTTP 200", out)
        self.assertIn("turn 2: HTTP 200", out)
        self.assertIn("turn 3: HTTP 200", out)
        self.assertIn("the model called the tool: sending the fixed tool_result", out)
        self.assertIn("kind=tool_results", out)
        self.assertIn("kind=user", out)
        self.assertIn("turn=1, turn=2 and turn=3", out)
        self.assertNotIn(self.KEY, out)

    def test_no_call_path_sends_two_requests(self) -> None:
        # The model answers directly: the script says so and sends the second
        # user turn right after; the conversation still runs two user turns
        # in one session, and every tail stays one new-user turn.
        self.script.extend([TEXT_ONE, TEXT_TWO])
        code, out = self.run_main(self.base_args() + ["--session-id", self.SESSION_ID, "two-turns"])
        self.assertEqual(code, 0, out)
        self.assertEqual(len(self.records), 2, "the no-call path sends two requests")
        second = self.records[1]
        self.assertEqual(second["json"]["tools"][0]["name"], "read_file")
        self.assertEqual(len(second["json"]["messages"]), 3)
        self.assertEqual(second["json"]["messages"][1], {"role": "assistant", "content": TEXT_ONE["content"]})
        self.assertEqual(second["json"]["messages"][2], {"role": "user", "content": checks.TWO_TURNS_MESSAGE_TWO})
        self.assertIn("the model did not call the tool: sending the second user turn right after", out)
        self.assertIn("turn 1: HTTP 200", out)
        self.assertIn("turn 2: HTTP 200", out)
        # The verdict line (before the log notes) names the no-call lines and
        # not the kind=tool_results line.
        verdict = out.split("Log lines to look for")[0]
        self.assertIn("verdict (P1): one session open sess=<id8>", verdict)
        self.assertIn("kind=user", verdict)
        self.assertIn("turn=1 and turn=2", verdict)
        self.assertNotIn("kind=tool_results", verdict)
        self.assertNotIn(self.KEY, out)

    def test_default_session_id_is_generated_once(self) -> None:
        self.script.extend([TEXT_ONE, TEXT_TWO])
        code, out = self.run_main(self.base_args() + ["two-turns"])
        self.assertEqual(code, 0, out)
        ids = [record["headers"]["x-litellm-session-id"] for record in self.records]
        self.assertEqual(ids[0], ids[1], "both requests of one run share the session id")
        self.assertRegex(ids[0], r"^probe-[0-9a-f]{16}$")
        self.assertNotIn(self.KEY, out)


class ErrorPathTest(GatewayTestCase):
    """Bad statuses and usage errors."""

    def test_http_500_exits_1_and_prints_the_body(self) -> None:
        server, thread, _ = make_gateway([], fail_count=1)

        def stop() -> None:
            """Stop the extra mock server of this test."""
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

        self.addCleanup(stop)
        url = f"http://127.0.0.1:{server.server_address[1]}"
        code, out = self.run_main(["--base-url", url, "--key-env", self.KEY_ENV, "two-turns"])
        self.assertEqual(code, 1, out)
        self.assertIn("HTTP 500", out)
        self.assertIn("boom", out)
        self.assertNotIn(self.KEY, out)

    def test_missing_key_env_exits_2_without_a_request(self) -> None:
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            code, out = self.run_main(
                ["--base-url", "http://127.0.0.1:1", "--key-env", "PROBE_NO_SUCH_KEY", "two-turns"]
            )
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("PROBE_NO_SUCH_KEY", stderr.getvalue())
        self.assertEqual(self.records, [])


class LogNotesTest(GatewayTestCase):
    """The log lines to look for, printed after each command."""

    def run_notes(self, command: str, characters: int | None = None) -> str:
        """Capture the note text of one command.

        command:    the command name.
        characters: the size argument, or None.
        """
        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            checks.print_log_notes(command, characters)
        return buffer.getvalue()

    def test_notes_per_command(self) -> None:
        self.assertIn("relay sess=<id8 or -> calls=2 names=read_file,read_file", self.run_notes("two-calls"))
        self.assertIn("reason=unrelayed", self.run_notes("two-calls"))
        self.assertIn("reason=oversize", self.run_notes("big-result", 600000))
        self.assertIn("kind=tool_results", self.run_notes("big-result", 60000))
        self.assertNotIn("reason=oversize", self.run_notes("big-result", 60000))
        self.assertIn("never fall back", self.run_notes("error-result", 40000))
        notes = self.run_notes("two-turns")
        self.assertIn("kind=tool_results", notes)
        self.assertIn("kind=user", notes)
        self.assertIn("turn=1, turn=2 and turn=3", notes)
        self.assertIn("turn=1 and turn=2 without the call", notes)


if __name__ == "__main__":
    unittest.main()
