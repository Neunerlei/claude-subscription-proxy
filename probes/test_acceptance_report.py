"""Tests for probes/acceptance_report.py.

The tests feed synthetic logs in the exact line format of plan file
04-09-observability.md (time and level before the message) and check the
three criteria of 01-goal.md, the exit codes and the output forms.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import acceptance_report as report


def turn_ok(
    mode: str = "live",
    sess: str = "ab12cd34",
    turn: int = 1,
    in_tok: int = 100,
    out: int = 10,
    cache_r: int = 0,
    cache_w: int = 25000,
    dur: float = 1.23,
    relay: bool = True,
    prefix: str = "2026-12-17T10:00:00.123456Z  INFO ",
    suffix: str = "",
) -> str:
    """Build one `turn ok` line in the exact format of 04-09.

    mode:    flat or live.
    sess:    session id8, or - for flat mode.
    turn:    number of the request in the session.
    in_tok:  the in= field (input tokens).
    out:     the out= field (output tokens).
    cache_r: the cache_r= field (cache read tokens).
    cache_w: the cache_w= field (cache write tokens).
    dur:     the dur= field (seconds, two decimals).
    relay:   the relay= field (true when the request has tools).
    prefix:  the time and level the logger writes before the message
             (a Docker prefix rides here for the around-the-lines test).
    suffix:  extra text around the message (Docker suffix).
    """
    return (
        f"{prefix}turn ok mode={mode} sess={sess} turn={turn} "
        f"in={in_tok} out={out} cache_r={cache_r} cache_w={cache_w} "
        f"dur={dur:.2f} relay={str(relay).lower()}{suffix}"
    )


def fallback_line(sess: str = "ff00ff00", reason: str = "mismatch") -> str:
    """Build one `session fall back` line in the format of 04-09.

    sess:   session id8, or - when no session exists.
    reason: the fall-back reason (a 04-09 name, or anything for the
            unknown-reason row).
    """
    return f"2026-12-17T10:00:09.000000Z  INFO session fall back sess={sess} reason={reason}"


def junk_lines() -> list[str]:
    """Build lines of other forms around the turn lines (04-09 formats)."""
    return [
        "",
        "2026-12-17T10:00:00.000000Z  INFO claude-subscription-proxy listening on http://127.0.0.1:3456 (model=sonnet, claude=claude, mode=live)",
        "2026-12-17T10:00:00.000000Z  INFO -> claude-sonnet-5-5 cred=0123abcd stream=false msgs=1 sys=1234 tools=1 relay=true",
        "2026-12-17T10:00:05.000000Z  INFO relay sess=ab12cd34 calls=2 names=read_file,read_file",
        "2026-12-17T10:00:06.000000Z  INFO memory anon=512 current=600 max=4096 sessions=2 action=flat",
        "2026-12-17T10:00:07.000000Z ERROR turn fail mode=flat sess=- turn=1 status=502 dur=0.50 detail=cli died",
        "2026-12-17T10:00:08.000000Z  INFO session open sess=ab12cd34 cred=0123abcd hint=yes",
        "2026-12-17T10:00:08.500000Z  INFO session continue sess=ab12cd34 kind=tool_results hint=yes",
    ]


def live_turns_session_a() -> list[dict]:
    """The ten live steps of the passing run (session ab12cd34), as field dicts."""
    return [
        {"turn": 1, "in_tok": 100, "out": 10, "cache_r": 0, "cache_w": 25000},
        {"turn": 2, "in_tok": 110, "out": 15, "cache_r": 25000, "cache_w": 2000},
        {"turn": 3, "in_tok": 120, "out": 20, "cache_r": 26000, "cache_w": 1500},
        {"turn": 4, "in_tok": 130, "out": 25, "cache_r": 26500, "cache_w": 1500},
        {"turn": 5, "in_tok": 140, "out": 30, "cache_r": 27000, "cache_w": 1200},
        {"turn": 6, "in_tok": 150, "out": 35, "cache_r": 27200, "cache_w": 1100},
        {"turn": 7, "in_tok": 160, "out": 40, "cache_r": 27300, "cache_w": 1000},
        {"turn": 8, "in_tok": 170, "out": 45, "cache_r": 27400, "cache_w": 900},
        {"turn": 9, "in_tok": 180, "out": 50, "cache_r": 27400, "cache_w": 800},
        {"turn": 10, "in_tok": 190, "out": 55, "cache_r": 27500, "cache_w": 700},
    ]


def live_log(fields: list[dict], sess: str = "ab12cd34") -> str:
    """Render one live log from field dicts.

    fields: the turn field dicts, in log order.
    sess:   the session id8 of every line.
    """
    return "\n".join(turn_ok(sess=sess, **fields) for fields in fields) + "\n"


def control_log(steps: int = 10) -> str:
    """The flat control run: `steps` many `turn ok mode=flat relay=true` lines.

    steps: how many control lines to build (the criteria read the first ten).
    """
    lines = [turn_ok(mode="flat", sess="-", turn=1, in_tok=200, out=20, cache_r=0, cache_w=25000, dur=2.50)]
    for n in range(2, steps + 1):
        lines.append(
            turn_ok(
                mode="flat",
                sess="-",
                turn=1,
                in_tok=200 + n,
                out=20 + n,
                cache_r=21491,
                cache_w=25000,
                dur=2.5 + n / 10,
            )
        )
    return "\n".join(lines) + "\n"


def passing_live_log() -> str:
    """The passing live log: ten steps plus a second session with two turns
    plus one flat line per relay kind (the counts and the session choice
    get exercised)."""
    lines = live_turns_session_a()
    extra = [
        turn_ok(sess="ffff0000", turn=1, in_tok=90, out=9, cache_r=0, cache_w=2000, dur=0.80),
        turn_ok(sess="ffff0000", turn=2, in_tok=95, out=11, cache_r=2000, cache_w=500, dur=0.90),
        turn_ok(mode="flat", sess="-", turn=1, in_tok=80, out=8, cache_r=0, cache_w=300, dur=0.31, relay=False),
        turn_ok(mode="flat", sess="-", turn=1, in_tok=120, out=12, cache_r=0, cache_w=26000, dur=2.05),
    ]
    return live_log(lines) + "\n".join(extra) + "\n"


class ReportTestCase(unittest.TestCase):
    """Base: writers for synthetic log files, removed at teardown."""

    def make_log(self, text: str) -> str:
        """Write a synthetic log to a temporary file and return the path.

        text: the full log text (lines joined with newlines).
        """
        # Keep the scratch below /tmp/opencode when it exists (the rule of
        # the working session), and fall back to the system temp directory
        # so the tests stay portable.
        base = "/tmp/opencode" if os.path.isdir("/tmp/opencode") else None
        handle, path = tempfile.mkstemp(prefix="probe-test-", suffix=".log", dir=base)
        with os.fdopen(handle, "w", encoding="utf-8") as file:
            file.write(text)
        self.addCleanup(os.remove, path)
        return path

    def run_report(self, argv: list[str]) -> tuple[int, str]:
        """Run acceptance_report.main with captured stdout; return (exit code, output).

        argv: the argument list after the program name.
        """
        buffer = io.StringIO()
        with contextlib.redirect_stdout(buffer):
            code = report.main(argv)
        return code, buffer.getvalue()


class PassingLogTest(ReportTestCase):
    """A live log that passes the three criteria, with a control file."""

    def test_passes_all_three_criteria(self) -> None:
        live = self.make_log(passing_live_log())
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 0, out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)
        self.assertIn("criterion 1: ok (9 steps checked, min margin 0)", out)
        self.assertIn(
            "criterion 2: ok (live cache_w steps 2-10 = 10700 below 0.5 x control 225000 = 112500)",
            out,
        )
        self.assertIn("criterion 3: ok (share 0.958 >= 0.75 over steps 2-10)", out)
        # The session with the most turns is picked; the second session and
        # the flat lines of the live log are counted, not taken as steps.
        self.assertIn(
            "live session ab12cd34: 10 live turns in the logs, 10 of 10 taken as steps",
            out,
        )
        self.assertIn("turn ok mode=live: 12", out)
        self.assertIn("turn ok mode=flat: 2", out)
        # Ten table rows: the header plus steps 1 to 10. The rows start with
        # the two-space indent followed by right-justified numbers.
        table_rows = [
            line
            for line in out.splitlines()
            if line.startswith("  ") and line.lstrip() and line.lstrip()[0].isdigit()
        ]
        self.assertEqual(len(table_rows), 10, out)
        # Step 1 has no margin; step 2 has the first one.
        self.assertTrue(table_rows[0].rstrip().endswith("0"), table_rows[0])
        self.assertTrue(table_rows[1].rstrip().endswith("1000"), table_rows[1])


class FailingCriterionTest(ReportTestCase):
    """Logs that fail exactly one criterion each."""

    def test_fails_criterion_1(self) -> None:
        # Step 5 reads 23000 where the line demands 27000: a margin of -4000.
        fields = live_turns_session_a()
        fields[4]["cache_r"] = 23000
        live = self.make_log(live_log(fields))
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 1, out)
        self.assertTrue(out.rstrip().endswith("FAIL"), out)
        self.assertIn("criterion 1: FAIL (1 of 9 steps below the line, min margin -4000)", out)
        self.assertIn("criterion 2: ok", out)
        self.assertIn("criterion 3: ok", out)
        self.assertIn("- criterion 1 failed", out)

    def test_fails_criterion_2(self) -> None:
        # Every step rewrites 30000 tokens: criterion 1 holds (margins 1000),
        # the share holds (0.833), but the live writes are above half of the
        # control's 225000.
        fields = [
            {"turn": n, "in_tok": 100 + n, "out": 10 + n, "cache_r": 30000 * (n - 1), "cache_w": 30000}
            for n in range(1, 11)
        ]
        live = self.make_log(live_log(fields))
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 1, out)
        self.assertIn("criterion 1: ok", out)
        self.assertIn(
            "criterion 2: FAIL (live cache_w steps 2-10 = 270000 is not below 0.5 x control 225000 = 112500)",
            out,
        )
        self.assertIn("criterion 3: ok", out)
        self.assertIn("- criterion 2 failed", out)

    def test_fails_criterion_3(self) -> None:
        # A 100000-token result lands in step 10: criteria 1 and 2 hold, the
        # aggregate share sinks to 0.707.
        fields = [{"turn": 1, "in_tok": 100, "out": 10, "cache_r": 0, "cache_w": 25000}]
        for n in range(2, 10):
            fields.append(
                {"turn": n, "in_tok": 100 + n, "out": 10 + n, "cache_r": 25000 + 1000 * (n - 2), "cache_w": 1000}
            )
        fields.append({"turn": 10, "in_tok": 200, "out": 60, "cache_r": 33000, "cache_w": 100000})
        live = self.make_log(live_log(fields))
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 1, out)
        self.assertIn("criterion 1: ok", out)
        self.assertIn("criterion 2: ok", out)
        self.assertIn("criterion 3: FAIL (share 0.707 < 0.75 over steps 2-10)", out)
        self.assertIn("- criterion 3 failed", out)


class FewerTurnsTest(ReportTestCase):
    """A log with fewer than ten live turns."""

    def test_fewer_than_ten_live_turns_fails(self) -> None:
        fields = live_turns_session_a()[:6]
        live = self.make_log(live_log(fields))
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 1, out)
        self.assertTrue(out.rstrip().endswith("FAIL"), out)
        self.assertIn("live session ab12cd34: 6 live turns in the logs, 6 of 10 taken as steps", out)
        self.assertIn(
            "- live run has 6 of 10 steps: the task did not run ten steps in live mode",
            out,
        )
        # Criterion 2 cannot compare: the live side is short.
        self.assertIn("criterion 2: n/a (live run has 6 of 10 steps)", out)
        # The criteria that can be checked still report over the existing steps.
        self.assertIn("criterion 1: ok (5 steps checked, min margin 0)", out)
        self.assertIn("criterion 3: ok", out)


class TwoFilesTest(ReportTestCase):
    """Two --log files read in order."""

    def test_live_steps_across_two_files(self) -> None:
        # Turns 6 to 10 come in the first file, turns 1 to 5 in the second:
        # the steps are ordered by turn=, not by file order.
        first = self.make_log(live_log(live_turns_session_a()[5:]))
        second = self.make_log(live_log(live_turns_session_a()[:5]))
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", first, "--log", second, "--control", control])
        self.assertEqual(code, 0, out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)
        self.assertIn("live session ab12cd34: 10 live turns in the logs, 10 of 10 taken as steps", out)
        self.assertIn("criterion 1: ok (9 steps checked, min margin 0)", out)
        self.assertIn("criterion 3: ok (share 0.958 >= 0.75 over steps 2-10)", out)


def py_log_line(message: str, second: int = 0) -> str:
    """One line of the Python proxy log: the logging prefix and the message.

    message: the exact message part (one of the format strings of proxy.py).
    second:  only for distinct timestamps in the synthetic log.
    The prefix follows the logging setup of proxy.py:
    "%(asctime)s %(levelname)s %(name)s %(message)s".
    """
    return f"2026-12-17 10:00:{second:02d},123 INFO proxy {message}"


def py_relay_line(
    calls: int = 1,
    dur: float = 2.0,
    names: str = "read_file",
    in_tok: int = 200,
    out: int = 20,
    cache_r: int = 0,
    cache_w: int = 25000,
    second: int = 0,
) -> str:
    """One `relay:` step line of the Python proxy (the exact format of proxy.py).

    calls:   number of tool calls captured.
    dur:     duration in seconds (two decimals).
    names:   the CLI-killed names, joined with ", ".
    in_tok:  the in= field.
    out:     the out= field.
    cache_r: the cache_r= field.
    cache_w: the cache_w= field.
    second:  timestamp second of the synthetic prefix.
    """
    return py_log_line(
        f"relay: {calls} tool call(s) captured in {dur:.2f}s, CLI killed: {names} "
        f"(in={in_tok} out={out} cache_r={cache_r} cache_w={cache_w})",
        second,
    )


def py_answer_line(
    kind: str = "non-stream",
    dur: float = 3.0,
    in_tok: int = 500,
    out: int = 50,
    cache_r: int = 21491,
    cache_w: int = 25000,
    second: int = 30,
) -> str:
    """One final-answer line of the Python proxy (non-stream or stream form).

    kind:    "non-stream" or "stream".
    dur:     duration in seconds (two decimals).
    in_tok:  the in= field.
    out:     the out= field.
    cache_r: the cache_r= field.
    cache_w: the cache_w= field.
    second:  timestamp second of the synthetic prefix.
    """
    return py_log_line(f"{kind} OK in {dur:.2f}s (in={in_tok} out={out} cache_r={cache_r} cache_w={cache_w})", second)


def python_control_log(steps: int = 10) -> str:
    """A Python control log: `steps` relay lines, then the final answer line.

    steps: how many relay step lines to build (the criteria read the first
    ten lines). The numbers mirror control_log() so criterion 2 evaluates
    the same sum.
    """
    lines = [py_relay_line(calls=1, dur=2.50, in_tok=200, out=20, cache_r=0, cache_w=25000, second=1)]
    for n in range(2, steps + 1):
        lines.append(
            py_relay_line(
                calls=1,
                dur=2.5 + n / 10,
                in_tok=200 + n,
                out=20 + n,
                cache_r=21491,
                cache_w=25000,
                second=n,
            )
        )
    lines.append(py_answer_line(kind="non-stream", second=steps + 1))
    return "\n".join(lines) + "\n"


class PythonControlTest(ReportTestCase):
    """Control files in the line forms of the Python proxy (D34): only the
    `relay:` lines are steps; the answer forms are never steps."""

    def test_python_log_gives_ten_steps_and_evaluates_criterion_2(self) -> None:
        # Ten relay lines with growing numbers, then the final answer line:
        # the relay lines are the ten control steps, the answer line is
        # request 11 and stays outside them.
        live = self.make_log(passing_live_log())
        control = self.make_log(python_control_log())
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 0, out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)
        self.assertIn(
            "criterion 2: ok (live cache_w steps 2-10 = 10700 below 0.5 x control 225000 = 112500)",
            out,
        )

    def test_answer_lines_are_never_steps(self) -> None:
        # A title request rides between step 3 and step 4 as a non-stream
        # answer line, the final answer closes the run: the steps are exactly
        # the ten relay lines in order, and the report counts the two answer
        # lines it saw.
        lines = [
            py_relay_line(second=1),
            py_relay_line(second=2),
            py_relay_line(second=3),
            py_answer_line(kind="non-stream", in_tok=90, out=8, cache_r=0, cache_w=3000, second=4),
            py_relay_line(second=5),
            py_relay_line(second=6),
            py_relay_line(second=7),
            py_relay_line(second=8),
            py_relay_line(second=9),
            py_relay_line(second=10),
            py_relay_line(second=11),
            py_answer_line(kind="non-stream", second=12),
        ]
        live = self.make_log(passing_live_log())
        control = self.make_log("\n".join(lines) + "\n")
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 0, out)
        # The ten relay lines are the steps (cache_w 25000 each). The title
        # request carries cache_w=3000 on purpose: if it were counted as a
        # step, the criterion-2 sum would change.
        self.assertIn(
            "criterion 2: ok (live cache_w steps 2-10 = 10700 below 0.5 x control 225000 = 112500)",
            out,
        )
        self.assertIn("python answer lines: 2 (control file)", out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)

    def test_only_four_relay_lines_is_partial(self) -> None:
        # Four relay lines and six answer lines (non-stream and stream): the
        # control run has 4 of 10 steps, criterion 2 is n/a, the verdict
        # names the partial pass.
        lines = [
            py_relay_line(second=1),
            py_relay_line(second=2),
            py_relay_line(second=3),
            py_relay_line(second=4),
        ]
        lines += [py_answer_line(kind="non-stream", second=n) for n in range(5, 8)]
        lines += [py_answer_line(kind="stream", second=n) for n in range(8, 11)]
        live = self.make_log(passing_live_log())
        control = self.make_log("\n".join(lines) + "\n")
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 0, out)
        self.assertIn("criterion 2: n/a (control run has 4 of 10 steps)", out)
        self.assertIn("python answer lines: 6 (control file)", out)
        self.assertTrue(
            out.rstrip().endswith("PASS (partial: criterion 2 not evaluated - control run has 4 of 10 steps)"),
            out,
        )


class RepeatLinesTest(ReportTestCase):
    """A gateway retry writes a second `turn ok` line for a turn (D33)."""

    def test_duplicated_turn_line_yields_ten_steps_and_one_repeat(self) -> None:
        # The duplicate of turn=3 rides right behind the original: the first
        # line stays the step, the repeat is dropped and counted.
        fields = live_turns_session_a()
        lines = live_log(fields).splitlines()
        lines.insert(3, turn_ok(sess="ab12cd34", **fields[2]))
        live = self.make_log("\n".join(lines) + "\n")
        control = self.make_log(control_log())
        # The JSON form proves the ten steps and their order.
        code, out = self.run_report(["--log", live, "--control", control, "--json"])
        self.assertEqual(code, 0, out)
        doc = json.loads(out)
        self.assertTrue(doc["pass"])
        self.assertEqual([step["turn"] for step in doc["steps"]], list(range(1, 11)))
        self.assertEqual(doc["counts"]["repeat_turn_lines"], 1)
        self.assertEqual(doc["counts"]["live"], 11)
        # The text form names the repeat in the counts section.
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 0, out)
        self.assertIn("repeat turn lines: 1", out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)

    def test_duplicate_at_the_end_does_not_push_out_step_10(self) -> None:
        # The repeat arrives after turn=10 in file order: without the dedup
        # the first-ten cut would keep the repeat and lose step 10 (the
        # duplicate's numbers would then fail criterion 1 at step 4).
        fields = live_turns_session_a()
        lines = live_log(fields).splitlines()
        lines.append(turn_ok(sess="ab12cd34", **fields[2]))
        live = self.make_log("\n".join(lines) + "\n")
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control, "--json"])
        self.assertEqual(code, 0, out)
        doc = json.loads(out)
        self.assertTrue(doc["pass"])
        self.assertEqual([step["turn"] for step in doc["steps"]], list(range(1, 11)))
        self.assertEqual(doc["criteria"]["1"]["status"], "ok")
        self.assertEqual(doc["counts"]["repeat_turn_lines"], 1)


class OtherLinesTest(ReportTestCase):
    """Lines of other forms around the turn lines, and the fall-back counts."""

    def test_ignores_other_lines_and_counts_fallbacks(self) -> None:
        fields = live_turns_session_a()
        lines = junk_lines()
        # The third step rides behind a Docker prefix: the parser searches
        # inside the line.
        lines.append(turn_ok(sess="ab12cd34", prefix="<docker> | ", **fields[2]))
        lines += [fallback_line(sess="ff00ff00", reason="mismatch"), fallback_line(sess="-", reason="whatever")]
        for index in (0, 1, 3, 4, 5, 6, 7, 8, 9):
            lines.append(turn_ok(sess="ab12cd34", **fields[index]))
        lines += junk_lines()
        live = self.make_log("\n".join(lines) + "\n")
        control = self.make_log("\n".join(junk_lines()[1:]) + "\n" + control_log())
        code, out = self.run_report(["--log", live, "--control", control])
        self.assertEqual(code, 0, out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)
        self.assertIn("criterion 1: ok (9 steps checked, min margin 0)", out)
        # The known reasons keep their rows of the 04-09 table; the unknown
        # reason gets its own row.
        self.assertIn("session fall back (by reason):", out)
        self.assertIn("    mismatch: 1", out)
        self.assertIn("    whatever: 1", out)
        self.assertIn("    oversize: 0", out)
        self.assertIn("turn ok mode=live: 10", out)
        self.assertIn("turn ok mode=flat: 0", out)


class UsageErrorTest(ReportTestCase):
    """Usage errors exit with code 2."""

    def test_missing_file_exits_2(self) -> None:
        live = self.make_log(passing_live_log())
        code, out = self.run_report(["--log", live, "--control", "/no/such/log.log"])
        self.assertEqual(code, 2)
        self.assertEqual(out, "")

    def test_log_without_live_line_exits_2(self) -> None:
        # Only flat lines: the report cannot even start.
        flat_only = self.make_log(control_log())
        code, out = self.run_report(["--log", flat_only])
        self.assertEqual(code, 2)
        self.assertEqual(out, "")


class PartialPassTest(ReportTestCase):
    """A pass without criterion 2 is a partial pass, and the output says so."""

    def test_partial_pass_text(self) -> None:
        live = self.make_log(passing_live_log())
        # Without a control file: exit 0, verdict names the partial pass.
        code, out = self.run_report(["--log", live])
        self.assertEqual(code, 0, out)
        self.assertIn("criterion 2: n/a (no control file given)", out)
        self.assertTrue(
            out.rstrip().endswith("PASS (partial: criterion 2 not evaluated - no control file given)"),
            out,
        )
        # A control file short of ten steps gives the same partial form.
        short_control = self.make_log(control_log(steps=4))
        code, out = self.run_report(["--log", live, "--control", short_control])
        self.assertEqual(code, 0, out)
        self.assertTrue(
            out.rstrip().endswith("PASS (partial: criterion 2 not evaluated - control run has 4 of 10 steps)"),
            out,
        )
        # A full control run keeps the plain PASS.
        full_control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", full_control])
        self.assertEqual(code, 0, out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)
        self.assertNotIn("partial", out)

    def test_partial_pass_json(self) -> None:
        live = self.make_log(passing_live_log())
        # Without a control file: passed true, partial true.
        code, out = self.run_report(["--log", live, "--json"])
        self.assertEqual(code, 0, out)
        doc = json.loads(out)
        self.assertTrue(doc["pass"])
        self.assertTrue(doc["partial"])
        # A failing run is never partial.
        fields = live_turns_session_a()[:6]
        short_live = self.make_log(live_log(fields))
        code, out = self.run_report(["--log", short_live, "--json"])
        self.assertEqual(code, 1, out)
        doc = json.loads(out)
        self.assertFalse(doc["pass"])
        self.assertFalse(doc["partial"])
        # A full pass (control file with ten steps) has partial false.
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control, "--json"])
        self.assertEqual(code, 0, out)
        doc = json.loads(out)
        self.assertTrue(doc["pass"])
        self.assertFalse(doc["partial"])


class JsonAndToleranceTest(ReportTestCase):
    """The --json form and the --tolerance flag."""

    def test_json_output_of_the_passing_run(self) -> None:
        live = self.make_log(passing_live_log())
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control, "--json"])
        self.assertEqual(code, 0, out)
        doc = json.loads(out)
        self.assertTrue(doc["pass"])
        self.assertEqual(doc["live_session"], "ab12cd34")
        self.assertEqual(len(doc["steps"]), 10)
        self.assertIsNone(doc["steps"][0]["margin1"])
        self.assertEqual(doc["steps"][1]["margin1"], 1000)
        self.assertEqual(doc["criteria"]["2"]["live_w"], 10700)
        self.assertEqual(doc["criteria"]["2"]["control_w"], 225000)
        self.assertEqual(doc["counts"]["live"], 12)
        self.assertEqual(doc["reasons"], [])

    def test_json_output_of_a_failing_run(self) -> None:
        fields = live_turns_session_a()[:6]
        live = self.make_log(live_log(fields))
        code, out = self.run_report(["--log", live, "--json"])
        self.assertEqual(code, 1, out)
        doc = json.loads(out)
        self.assertFalse(doc["pass"])
        self.assertEqual(len(doc["reasons"]), 1)
        self.assertIn("did not run ten steps", doc["reasons"][0])

    def test_tolerance_flag_flips_criterion_1(self) -> None:
        # The step-5 deficit is 4000 beyond the default tolerance of 1000;
        # with 5000 the same log passes.
        fields = live_turns_session_a()
        fields[4]["cache_r"] = 23000
        live = self.make_log(live_log(fields))
        control = self.make_log(control_log())
        code, out = self.run_report(["--log", live, "--control", control, "--tolerance", "5000"])
        self.assertEqual(code, 0, out)
        self.assertIn("acceptance report (tolerance=5000 tokens)", out)
        self.assertIn("criterion 1: ok (9 steps checked, min margin 0)", out)
        self.assertTrue(out.rstrip().endswith("PASS"), out)


if __name__ == "__main__":
    unittest.main()
