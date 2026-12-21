#!/usr/bin/env python3
"""Acceptance report for the claude-subscription-proxy (v2).

The script reads the live log of v2 and the control log of the Python proxy
(two different programs, see the control steps below) and evaluates the
three criteria of the acceptance test (plan file 01-goal.md). It parses the
`turn ok` lines and the `session fall back` lines of plan file
04-09-observability.md. The logger writes a time and a level before the
message, and a line can carry other text around the message (Docker
prefixes), so each pattern is searched inside the line; a line of another
form is ignored.

Live steps: the `turn ok mode=live` lines of the session (sess=) with the
most turns, ordered by turn=; the first ten are steps 1 to 10. The steps
are one line per turn number: when the report meets a second line with a
turn= it already read for the selected session (a gateway retry that joins
the running turn or receives the stored response, decision D33 of
07-open-questions.md), the first line stays the step and the repeat is
dropped and counted under `repeat turn lines` in the counts. Control steps:
the `relay: <n> tool call(s) captured in <s>s, CLI killed: <names> (in=<i>
out=<o> cache_r=<r> cache_w=<w>)` lines of the Python proxy and the `turn
ok mode=flat relay=true` lines of a v2 build with the feature `test-stubs`,
in file order; the first ten are steps 1 to 10. The Python `non-stream OK`
and `stream OK` lines are never steps: they are the final answer and the
requests without tools, and a client sends such requests during a session
(a title, a summary), so the control log holds them in the middle of the
run; the report counts them under `python answer lines`. The control run is
a run of the same task against the Python proxy in production before the
push (decision D34 of 07-open-questions.md): v2 has no mode switch any
more, so a live log and a control log come from different programs. The
numbers mean the same in both step forms. Flat v2 lines have turn=1 on
every line and no repeats (each retry is a new run with its own line), so
the file order is the step order.
A live run with fewer than ten steps is a FAIL: the task did not run ten
steps in live mode.

The criteria (01-goal.md):

  1. for each step n from 2 to 10 of the live run:
       cache_r(n) >= cache_r(n-1) + cache_w(n-1) - tolerance
  2. with a control run of ten steps: sum(cache_w) over steps 2 to 10 of
     the live run is below 0.5 times the same sum of the control run
  3. over steps 2 to 10 of the live run:
       sum(cache_r) / (sum(cache_r) + sum(cache_w)) >= 0.75

Criterion 2 is reported as n/a when no control file is given or one side
has fewer than ten steps. The acceptance test passes only when the three
criteria are evaluated and hold (01-goal.md, "Pass rule"): a run whose
criterion 2 is not evaluated is a partial pass. The exit code stays 0, the
verdict line reads PASS (partial: criterion 2 not evaluated - <why>), and
the JSON result carries "partial": true next to "passed"; "partial" is
false in every other case. The counts at the end cover the --log files:
how many turn lines ran live, how many flat, and the fall-back reasons
(the lines of the control file are the control run's own record, not
traffic of the live run), plus the number of Python answer lines the
report saw in the control file.

Arguments:
  --log <file>      one or more proxy log files, read in the order given
                    (required)
  --control <file>  log of the flat control run (optional)
  --tolerance <n>   tolerance of criterion 1 in tokens (default 1000)
  --json            print the same result as one JSON document, for the
                    record file; usage errors still go to stderr as text

Exit codes:
  0  PASS
  1  FAIL
  2  usage error: a file does not exist or cannot be read, or the --log
     files hold no `turn ok mode=live` line at all
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from dataclasses import dataclass

# The `turn ok` line of 04-09. The field order is a contract and a new field
# goes to the end of the line, so matching this prefix of the message is
# stable against future additions.
TURN_RE = re.compile(
    r"turn ok mode=(flat|live) sess=(\S+) turn=(\d+) "
    r"in=(\d+) out=(\d+) cache_r=(\d+) cache_w=(\d+) "
    r"dur=(\d+(?:\.\d+)?) relay=(true|false)"
)

# The `session fall back` line of 04-09: the reason token runs to the next
# whitespace, so an unknown reason is captured as-is and gets its own row.
FALLBACK_RE = re.compile(r"session fall back sess=(\S+) reason=(\S+)")

# The turn lines of the Python proxy (D34: the control run of the
# acceptance test is a run against the Python proxy before the push). The
# logging prefix holds time, level and logger name before the message; the
# patterns locate the message part and do not rely on the prefix.
PY_RELAY_RE = re.compile(
    r"relay: (\d+) tool call\(s\) captured in (\d+(?:\.\d+)?)s, CLI killed: (.+?) "
    r"\(in=(\d+) out=(\d+) cache_r=(\d+) cache_w=(\d+)\)"
)
PY_ANSWER_RE = re.compile(
    r"(?:non-stream|stream) OK in (\d+(?:\.\d+)?)s "
    r"\(in=(\d+) out=(\d+) cache_r=(\d+) cache_w=(\d+)\)"
)

# The fall-back reasons of the 04-09 table, in the order of that table.
KNOWN_FALLBACK_REASONS = ["mismatch", "dead", "timeout", "cap", "memory", "shape", "oversize"]

# The acceptance task runs ten steps; request 11 holds the last tool results
# and gets the final answer, so it is not a step (01-goal.md).
STEPS = 10
SHARE_THRESHOLD = 0.75  # criterion 3
CRITERION_2_FACTOR = 0.5  # criterion 2: live cache_w below half of control


@dataclass
class Turn:
    """One parsed `turn ok` line."""

    mode: str
    sess: str
    turn: int
    in_tok: int
    out_tok: int
    cache_r: int
    cache_w: int
    relay: bool
    seq: int  # position of the line across all files, for stable ordering


def parse_turn(line: str, seq: int) -> Turn | None:
    """Return the Turn the line describes, or None when the line has another form.

    line: one raw line of a log file (a trailing newline may stay).
    seq:  position of the line across all files, kept for stable ordering.
    """
    match = TURN_RE.search(line)
    if match is None:
        return None
    return Turn(
        mode=match.group(1),
        sess=match.group(2),
        turn=int(match.group(3)),
        in_tok=int(match.group(4)),
        out_tok=int(match.group(5)),
        cache_r=int(match.group(6)),
        cache_w=int(match.group(7)),
        relay=match.group(9) == "true",
        seq=seq,
    )


def parse_fallback(line: str) -> tuple[str, str] | None:
    """Return (sess, reason) of a `session fall back` line, or None.

    line: one raw line of a log file.
    """
    match = FALLBACK_RE.search(line)
    if match is None:
        return None
    return match.group(1), match.group(2)


def read_logs(paths: list[str]) -> tuple[list[Turn], list[tuple[str, str]]]:
    """Read the log files in the order given and return (turns, fallbacks).

    paths: log file paths, read in the order given.
    """
    turns: list[Turn] = []
    fallbacks: list[tuple[str, str]] = []
    seq = 0
    for path in paths:
        with open(path, "r", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                turn = parse_turn(line, seq)
                if turn is not None:
                    turns.append(turn)
                else:
                    # A line parses as at most one of the two forms; try the
                    # second only when the first did not match.
                    fallback = parse_fallback(line)
                    if fallback is not None:
                        fallbacks.append(fallback)
                seq += 1
    return turns, fallbacks


def select_live_steps(turns: list[Turn]) -> tuple[str | None, list[Turn], int]:
    """Pick the live steps: the session with the most turns, ordered by turn=.

    turns: every parsed turn line of the --log files, in file order.
    Returns (session id or None when there is no live line, up to ten turns,
    the number of repeat lines dropped). One line per turn number (D33): the
    first line of a turn number stays the step, a second one is dropped —
    the dedup runs before the cut, so a repeat can never push out a step.
    """
    groups: dict[str, list[Turn]] = {}
    for turn in turns:
        if turn.mode == "live":
            groups.setdefault(turn.sess, []).append(turn)
    if not groups:
        return None, [], 0
    # The dict keeps insertion order, so a tie keeps the session seen first.
    best = max(groups, key=lambda sess: len(groups[sess]))
    seen_turns: set[int] = set()
    unique: list[Turn] = []
    repeats = 0
    for turn in groups[best]:
        if turn.turn in seen_turns:
            # A gateway retry wrote a second line for this turn (D33); the
            # first line stays the step, the repeat is dropped and counted.
            repeats += 1
            continue
        seen_turns.add(turn.turn)
        unique.append(turn)
    steps = sorted(unique, key=lambda turn: turn.turn)
    return best, steps[:STEPS], repeats


def parse_control_line(line: str, seq: int) -> tuple[Turn | None, str]:
    """Parse one control-file line and classify what it was.

    line: one raw line of a control file.
    seq:  position of the line across all control files (used as the turn
          number; the criteria read the steps in file order).
    Returns (step, kind). A step is a Turn for a control step - a Python
    `relay:` line or a v2 `turn ok mode=flat relay=true` line - and None
    otherwise. kind is "relay" (Python relay step), "answer" (Python
    `non-stream OK` / `stream OK`: the final answer and the requests without
    tools, never steps), "flat" (v2 flat step) or "other" (an unparsed line).
    """
    match = PY_RELAY_RE.search(line)
    if match is not None:
        return (
            Turn(
                mode="flat",
                sess="-",
                turn=seq,
                in_tok=int(match.group(4)),
                out_tok=int(match.group(5)),
                cache_r=int(match.group(6)),
                cache_w=int(match.group(7)),
                relay=True,
                seq=seq,
            ),
            "relay",
        )
    if PY_ANSWER_RE.search(line) is not None:
        # The final answer and the requests without tools (a title, a
        # summary): the numbers are never part of the criteria.
        return None, "answer"
    turn = parse_turn(line, seq)
    if turn is not None and turn.mode == "flat" and turn.relay:
        return turn, "flat"
    return None, "other"


def read_control_log(paths: list[str]) -> tuple[list[Turn], int]:
    """Read the control file(s) in the order given.

    paths: control log file paths, read in the order given. A line of
    another form is ignored.
    Returns (the control step lines in file order, the number of Python
    answer lines seen). The steps are the Python `relay:` lines and the v2
    `turn ok mode=flat relay=true` lines (D34); the Python answer forms are
    the final answer and the requests without tools and are never steps.
    """
    steps: list[Turn] = []
    answers = 0
    seq = 0
    for path in paths:
        with open(path, "r", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                step, kind = parse_control_line(line, seq)
                if step is not None:
                    steps.append(step)
                elif kind == "answer":
                    answers += 1
                seq += 1
    return steps, answers


def evaluate(steps: list[Turn], control: list[Turn], tolerance: int) -> dict:
    """Evaluate the three criteria of 01-goal.md and the overall verdict.

    steps:     the live steps (up to ten, ordered by turn=).
    control:   the control steps (up to ten, empty without a control file).
    tolerance: tolerance of criterion 1 in tokens.
    Returns a dict with the keys "1", "2", "3" (one result per criterion,
    each with a status of ok, FAIL or n/a), "reasons" and "passed".
    """
    # Criterion 1: one comparison per consecutive pair of steps.
    margins: dict[int, int] = {}
    for n in range(2, len(steps) + 1):
        previous, current = steps[n - 2], steps[n - 1]
        margins[n] = current.cache_r - (previous.cache_r + previous.cache_w - tolerance)
    if margins:
        crit1 = {
            "status": "ok" if all(margin >= 0 for margin in margins.values()) else "fail",
            "checked": len(margins),
            "failures": sum(1 for margin in margins.values() if margin < 0),
            "min_margin": min(margins.values()),
            "margins": margins,
            "why": None,
        }
    else:
        crit1 = {
            "status": "n/a",
            "checked": 0,
            "failures": 0,
            "min_margin": None,
            "margins": {},
            "why": "no consecutive steps",
        }

    # Criterion 2: the sums run over steps 2 to 10 on both sides.
    live_w = sum(turn.cache_w for turn in steps[1:])
    control_w = sum(turn.cache_w for turn in control[1:]) if control else None
    if len(steps) < STEPS:
        crit2 = {
            "status": "n/a",
            "live_w": live_w,
            "control_w": control_w,
            "limit": None,
            "why": f"live run has {len(steps)} of {STEPS} steps",
        }
    elif control_w is None:
        crit2 = {
            "status": "n/a",
            "live_w": live_w,
            "control_w": None,
            "limit": None,
            "why": "no control file given",
        }
    elif len(control) < STEPS:
        crit2 = {
            "status": "n/a",
            "live_w": live_w,
            "control_w": control_w,
            "limit": None,
            "why": f"control run has {len(control)} of {STEPS} steps",
        }
    else:
        limit = CRITERION_2_FACTOR * control_w
        crit2 = {
            "status": "ok" if live_w < limit else "fail",
            "live_w": live_w,
            "control_w": control_w,
            "limit": limit,
            "why": None,
        }

    # Criterion 3: the share runs over the steps 2 to 10 that exist.
    tail = steps[1:]
    if not tail:
        crit3 = {
            "status": "n/a",
            "sum_r": None,
            "sum_w": None,
            "share": None,
            "over": 0,
            "why": "no steps 2-10",
        }
    else:
        sum_r = sum(turn.cache_r for turn in tail)
        sum_w = sum(turn.cache_w for turn in tail)
        # An all-zero denominator means nothing was read or written; the
        # share of 0 then fails the threshold, which is the safe verdict.
        share = sum_r / (sum_r + sum_w) if (sum_r + sum_w) > 0 else 0.0
        crit3 = {
            "status": "ok" if share >= SHARE_THRESHOLD else "fail",
            "sum_r": sum_r,
            "sum_w": sum_w,
            "share": share,
            "over": len(tail),
            "why": None,
        }

    reasons: list[str] = []
    if len(steps) < STEPS:
        reasons.append(
            f"live run has {len(steps)} of {STEPS} steps: the task did not run ten steps in live mode"
        )
    if crit1["status"] == "fail":
        reasons.append("criterion 1 failed")
    if crit2["status"] == "fail":
        reasons.append("criterion 2 failed")
    if crit3["status"] == "fail":
        reasons.append("criterion 3 failed")
    # The acceptance test passes only when the three criteria are evaluated
    # and hold (01-goal.md, "Pass rule"). A run whose criterion 2 is not
    # evaluated is a partial pass: the exit code stays 0 and the verdict
    # says so. A failing criterion 2 always fails.
    passed = (
        len(steps) == STEPS
        and crit1["status"] == "ok"
        and crit3["status"] == "ok"
        and crit2["status"] in ("ok", "n/a")
    )
    return {"1": crit1, "2": crit2, "3": crit3, "reasons": reasons, "passed": passed}


def count_lines(turns: list[Turn], fallbacks: list[tuple[str, str]], repeat_lines: int = 0, answer_lines: int = 0) -> dict:
    """Count the turn lines, the repeats and the fall-back reasons of the logs.

    turns:        every parsed turn line of the --log files, in file order.
    fallbacks:    every parsed (sess, reason) pair, in file order.
    repeat_lines: number of live lines dropped as repeats of an already-read
                  turn number (D33), shown as `repeat turn lines`.
    answer_lines: number of Python answer lines (`non-stream OK` /
                  `stream OK`) seen in the control file; they are never
                  steps (D34), the count only documents them.
    """
    counts = {
        "live": sum(1 for turn in turns if turn.mode == "live"),
        "flat": sum(1 for turn in turns if turn.mode == "flat"),
        "repeat_turn_lines": repeat_lines,
        "python_answer_lines": answer_lines,
        "fall_back": {reason: 0 for reason in KNOWN_FALLBACK_REASONS},
    }
    unknown: dict[str, int] = {}  # keeps first-appearance order
    for _, reason in fallbacks:
        if reason in counts["fall_back"]:
            counts["fall_back"][reason] += 1
        else:
            # A reason outside the 04-09 table gets its own row.
            unknown[reason] = unknown.get(reason, 0) + 1
    counts["fall_back"].update(unknown)
    return counts


def fmt_number(value: float) -> str:
    """Format a number without a trailing .0 (112500.0 becomes 112500).

    value: the number to format (a criterion-2 limit).
    """
    if value == int(value):
        return str(int(value))
    return str(value)


def render_text(
    session: str | None,
    live_total: int,
    steps: list[Turn],
    criteria: dict,
    counts: dict,
    tolerance: int,
) -> str:
    """Render the plain-text report.

    session:   id8 of the live session the steps come from (None without one).
    live_total: number of `turn ok mode=live` lines of that session.
    steps:     the live steps picked for the table.
    criteria:  the result of evaluate().
    counts:    the result of count_lines().
    tolerance: tolerance of criterion 1 in tokens.
    """
    out: list[str] = []
    out.append(f"acceptance report (tolerance={tolerance} tokens)")
    if session is None:
        out.append("live session: none")
    else:
        out.append(
            f"live session {session}: {live_total} live turns in the logs, "
            f"{len(steps)} of {STEPS} taken as steps"
        )
    out.append("")

    rows = [["step", "turn", "in", "out", "cache_r", "cache_w", "margin1"]]
    for index, turn in enumerate(steps):
        margin = criteria["1"]["margins"].get(index + 1)
        rows.append(
            [
                str(index + 1),
                str(turn.turn),
                str(turn.in_tok),
                str(turn.out_tok),
                str(turn.cache_r),
                str(turn.cache_w),
                "" if margin is None else str(margin),
            ]
        )
    widths = [max(len(row[column]) for row in rows) for column in range(len(rows[0]))]
    for row in rows:
        cells = "  ".join(cell.rjust(width) for cell, width in zip(row, widths))
        out.append("  " + cells.rstrip())
    out.append("")

    crit1 = criteria["1"]
    if crit1["status"] == "n/a":
        out.append(f"criterion 1: n/a ({crit1['why']})")
    else:
        word = "ok" if crit1["status"] == "ok" else "FAIL"
        if crit1["status"] == "ok":
            detail = f"{crit1['checked']} steps checked, min margin {crit1['min_margin']}"
        else:
            detail = (
                f"{crit1['failures']} of {crit1['checked']} steps below the line, "
                f"min margin {crit1['min_margin']}"
            )
        out.append(f"criterion 1: {word} ({detail})")

    crit2 = criteria["2"]
    if crit2["status"] == "n/a":
        out.append(f"criterion 2: n/a ({crit2['why']})")
    else:
        word = "ok" if crit2["status"] == "ok" else "FAIL"
        relation = "below" if crit2["status"] == "ok" else "is not below"
        out.append(
            f"criterion 2: {word} (live cache_w steps 2-10 = {crit2['live_w']} {relation} "
            f"0.5 x control {crit2['control_w']} = {fmt_number(crit2['limit'])})"
        )

    crit3 = criteria["3"]
    if crit3["status"] == "n/a":
        out.append(f"criterion 3: n/a ({crit3['why']})")
    else:
        word = "ok" if crit3["status"] == "ok" else "FAIL"
        relation = ">=" if crit3["status"] == "ok" else "<"
        out.append(
            f"criterion 3: {word} (share {crit3['share']:.3f} {relation} {SHARE_THRESHOLD} "
            f"over steps 2-{crit3['over'] + 1})"
        )

    out.append("")
    out.append("counts:")
    out.append(f"  turn ok mode=live: {counts['live']}")
    out.append(f"  turn ok mode=flat: {counts['flat']}")
    out.append(f"  repeat turn lines: {counts['repeat_turn_lines']}")
    out.append(f"  python answer lines: {counts['python_answer_lines']} (control file)")
    out.append("  session fall back (by reason):")
    for reason, count in counts["fall_back"].items():
        out.append(f"    {reason}: {count}")

    if criteria["reasons"]:
        out.append("")
        out.append("reasons:")
        for reason in criteria["reasons"]:
            out.append(f"  - {reason}")
    out.append("")
    if not criteria["passed"]:
        out.append("FAIL")
    elif criteria["2"]["status"] == "n/a":
        out.append(f"PASS (partial: criterion 2 not evaluated - {criteria['2']['why']})")
    else:
        out.append("PASS")
    return "\n".join(out)


def render_json(
    session: str | None,
    live_total: int,
    steps: list[Turn],
    criteria: dict,
    counts: dict,
    tolerance: int,
) -> str:
    """Render the same result as one JSON document.

    session:   id8 of the live session the steps come from (None without one).
    live_total: number of `turn ok mode=live` lines of that session.
    steps:     the live steps picked for the report.
    criteria:  the result of evaluate().
    counts:    the result of count_lines().
    tolerance: tolerance of criterion 1 in tokens.
    """
    doc = {
        "pass": criteria["passed"],
        # A pass whose criterion 2 was not evaluated is a partial pass.
        "partial": criteria["passed"] and criteria["2"]["status"] == "n/a",
        "tolerance": tolerance,
        "live_session": session,
        "live_turns_in_session": live_total,
        "steps_picked": len(steps),
        "steps": [
            {
                "n": index + 1,
                "turn": turn.turn,
                "in": turn.in_tok,
                "out": turn.out_tok,
                "cache_r": turn.cache_r,
                "cache_w": turn.cache_w,
                # json.dumps renders the None of step 1 as null.
                "margin1": criteria["1"]["margins"].get(index + 1),
            }
            for index, turn in enumerate(steps)
        ],
        "criteria": {
            "1": criteria["1"],
            "2": criteria["2"],
            "3": criteria["3"],
        },
        "counts": counts,
        "reasons": criteria["reasons"],
    }
    return json.dumps(doc, indent=2)


def main(argv: list[str] | None = None) -> int:
    """Run the report and return the process exit code (0 PASS, 1 FAIL, 2 usage).

    argv: argument list as sys.argv[1:] would give it (None: the real argv).
    """
    parser = argparse.ArgumentParser(
        prog="acceptance_report.py",
        description=(
            "Evaluate the three acceptance criteria of 01-goal.md over the "
            "`turn ok` lines of a proxy log (see the module docstring)."
        ),
    )
    parser.add_argument(
        "--log",
        action="append",
        required=True,
        metavar="FILE",
        help="proxy log file; repeat for more files, read in the order given",
    )
    parser.add_argument(
        "--control",
        metavar="FILE",
        help="control log: the Python proxy before the push (D34) or a v2 flat run (criterion 2)",
    )
    parser.add_argument(
        "--tolerance",
        type=int,
        default=1000,
        metavar="TOKENS",
        help="tolerance of criterion 1 in tokens (default: 1000)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="print the same result as one JSON document",
    )
    args = parser.parse_args(argv)

    # argparse exits 2 on its own usage errors; these file checks keep the
    # same exit code for a file that does not exist or cannot be read.
    paths = list(args.log)
    if args.control:
        paths.append(args.control)
    for path in paths:
        if not os.path.isfile(path):
            print(f"acceptance_report: file does not exist: {path}", file=sys.stderr)
            return 2

    try:
        log_turns, log_fallbacks = read_logs(args.log)
        control_steps, answer_lines = read_control_log([args.control]) if args.control else ([], 0)
    except OSError as error:
        print(f"acceptance_report: cannot read the logs: {error}", file=sys.stderr)
        return 2

    if not any(turn.mode == "live" for turn in log_turns):
        print(
            "acceptance_report: the --log files hold no 'turn ok mode=live' line",
            file=sys.stderr,
        )
        return 2

    session, steps, repeats = select_live_steps(log_turns)
    control = control_steps[:STEPS]
    live_total = sum(1 for turn in log_turns if turn.mode == "live" and turn.sess == session)
    criteria = evaluate(steps, control, args.tolerance)
    counts = count_lines(log_turns, log_fallbacks, repeats, answer_lines)
    if args.json:
        print(render_json(session, live_total, steps, criteria, counts, args.tolerance))
    else:
        print(render_text(session, live_total, steps, criteria, counts, args.tolerance))
    return 0 if criteria["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
