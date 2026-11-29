#!/usr/bin/env python3
"""Run the script benchmark and compare it with the committed baseline.

The benchmark measures both script executors on the same corpus: one row per
script, carrying the Rust time, the vendored time and their ratio. A row that
got slower between two commits is a regression, and a row that is no longer
measured is a hole in the evidence, so the numbers are locked the way the
dispatch surface is: the harness writes a JSON document, the committed
baseline ``scripts/fixtures/bench/baseline.json`` records the accepted one,
and this check compares the two.

The check is **not** a step of the ordered gate. It builds the harness and
runs it in release; its numbers only mean something on a quiet machine, and a
gate that measured whatever else the machine was doing would fail for reasons
that have nothing to do with the change. It runs on its own, and ``--update``
is the integrator's separate, reviewed action — the same shape as
``surface-lock --update``.

What makes a number comparable is stated rather than remembered:

* the 1-minute load average is read before anything runs; a figure above
  ``--load-max`` (default 2.0) refuses the run unless ``--force`` is given,
  and a limit of 0 refuses every run;
* every harness process is pinned to one core with ``taskset -c <core>``;
* ``--runs`` harness processes run (default 5), one repetition each, which is
  the protocol the perf page records; their samples are merged and the
  harness's own aggregate rule (``min``) is applied to the merged samples;
* the harness's reported aggregate must agree with the aggregate recomputed
  from its own samples — a document whose ``rust_ns`` is not the minimum of
  its ``runs`` is a harness fault, not a slow executor, and the check says so
  instead of comparing it;
* the protocol (repetitions, warmup, aggregate, pin) travels in the baseline,
  and a baseline recorded under another protocol is a finding, not a
  comparison.

A row fails only when **both** its ``rust_ns`` and its ``ratio`` are worse
than the baseline by more than ``--tolerance`` (default 0.15): either metric
alone moves on this host, and a check that failed on one of them would fail
on noise. A row present on one side only is reported and fails, so the
benchmark cannot be shrunk by deleting rows. ``--update`` accepts the current
run as the new baseline and prints what changed, and ``--report PATH`` writes
the markdown report the integrator commits.

Usage:
    uv run --project scripts krkr-gate bench
    uv run --project scripts krkr-gate bench --update
    uv run --project scripts krkr-gate bench --report docs/bench.md
    uv run --project scripts krkr-gate bench --self-test
"""

from __future__ import annotations

import argparse
import json
import shutil
import statistics
import subprocess
import sys
import tempfile
from collections.abc import Callable, Sequence
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any

from ..common import FIXTURES_DIR, REPO_ROOT
from ..framework import report_self_test_failure

ROOT = REPO_ROOT
BASELINE = FIXTURES_DIR / "bench" / "baseline.json"
SELF_TEST_BASELINE = FIXTURES_DIR / "bench" / "self_test_baseline.json"
SELF_TEST_PASS = FIXTURES_DIR / "bench" / "self_test_pass.json"
SELF_TEST_REGRESSED = FIXTURES_DIR / "bench" / "self_test_regressed.json"

#: The harness command; ``--`` separates its options from cargo's.
HARNESS = ("cargo", "run", "--release", "-p", "tjs", "--example", "bench")
#: The lock every cargo invocation in this tree takes (AGENTS §0).
CARGO_LOCK = Path("/tmp") / "cargo.lock"
#: Where the kernel reports the 1-, 5- and 15-minute load averages.
LOADAVG = Path("/proc/loadavg")

DEFAULT_RUNS = 5
DEFAULT_CORE = 6
DEFAULT_TOLERANCE = 0.15
DEFAULT_LOAD_MAX = 2.0

#: The document schema this check reads and writes.
SCHEMA = 1

#: ``rust_ns`` must be the aggregate of its ``runs``; this is how close counts.
AGREEMENT_EPSILON = 1e-6
#: ``ratio`` is ``rust_ns / cpp_ns``, rounded to the four places the harness
#: prints; this is how far it may sit from the division.
RATIO_EPSILON = 1e-3

#: The aggregate rules the check can verify. A document that names another
#: rule is a harness change the check has not been taught, and comparing it
#: would compare numbers nobody knows the meaning of.
AGGREGATES: dict[str, Callable[[Sequence[float]], float]] = {
    "min": min,
    "median": statistics.median,
}

RULE_REGRESSED = "row-regressed"
RULE_ADDED = "row-added"
RULE_REMOVED = "row-removed"
RULE_CHANGED = "row-changed"
RULE_UNMEASURED = "row-unmeasured"
RULE_AGGREGATE = "aggregate-mismatch"
RULE_RATIO = "ratio-mismatch"
RULE_PROTOCOL = "protocol-drift"

#: The fraction of movement the report calls out as a delta.
REPORT_DELTA = 0.01


class BenchError(Exception):
    """A condition that stops the check with a message, never a traceback."""


# ---------------------------------------------------------------------------
# The document
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Protocol:
    """How the numbers were taken: the fact that keeps a baseline usable."""

    runs: int
    warmup: int
    pin: int | None
    aggregate: str


@dataclass(frozen=True)
class Environment:
    """The machine the numbers were taken on.

    Every field but the date is ``None`` when the host could not answer: the
    harness reports the CPU, the governor, the load average, the commit and the
    compiler only when it can read them.
    """

    cpu: str | None
    governor: str | None
    loadavg: float | None
    commit: str | None
    rustc: str | None
    date: str


@dataclass(frozen=True)
class Row:
    """One benchmarked script and the time both executors took on it.

    ``rust_ns``, ``cpp_ns`` and ``ratio`` are ``None`` when the harness could
    not report one: a side that measured nothing, or a ratio the zero
    denominator could not answer. Such a row cannot be compared, and the check
    says so instead of guessing.
    """

    name: str
    kind: str
    iterations: int
    rust_ns: float | None
    cpp_ns: float | None
    ratio: float | None
    rust_runs: tuple[float, ...]
    cpp_runs: tuple[float, ...]


@dataclass(frozen=True)
class Document:
    """One harness document: the protocol, the environment and the rows."""

    protocol: Protocol
    environment: Environment
    rows: tuple[Row, ...]

    def by_name(self) -> dict[str, Row]:
        """The rows keyed by name."""
        return {row.name: row for row in self.rows}


def _positive(value: Any, where: str) -> float:
    """A positive number, or a message that names the site."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise BenchError(f"{where}: not a number ({value!r})")
    if value <= 0:
        raise BenchError(f"{where}: must be positive ({value!r})")
    return float(value)


def _measure(value: Any, where: str) -> float | None:
    """A non-negative number, or ``None`` when the harness could not report one."""
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise BenchError(f"{where}: not a number ({value!r})")
    if value < 0:
        raise BenchError(f"{where}: must not be negative ({value!r})")
    return float(value)


def _count(value: Any, where: str, *, allow_zero: bool = False) -> int:
    """A non-negative integer, or a message that names the site."""
    if isinstance(value, bool) or not isinstance(value, int):
        raise BenchError(f"{where}: not an integer ({value!r})")
    if value < 0 or (value == 0 and not allow_zero):
        raise BenchError(f"{where}: must be positive ({value!r})")
    return value


def _text(value: Any, where: str, *, allow_none: bool = False) -> str | None:
    """A non-empty string, ``None`` when allowed, or a message naming the site."""
    if value is None and allow_none:
        return None
    if not isinstance(value, str) or not value:
        raise BenchError(f"{where}: not a non-empty string ({value!r})")
    return value


def _samples(value: Any, where: str) -> tuple[float, ...]:
    """One repetition list, or a message that names the site."""
    if not isinstance(value, list) or not value:
        raise BenchError(f"{where}: not a non-empty list of numbers")
    samples: list[float] = []
    for index, item in enumerate(value):
        measurement = _measure(item, f"{where}[{index}]")
        if measurement is None:
            raise BenchError(f"{where}[{index}]: the pass reported no time")
        samples.append(measurement)
    return tuple(samples)


def _row(raw: Any, index: int, path: Path) -> Row:
    """One validated row of a document."""
    where = f"{path}: rows[{index}]"
    if not isinstance(raw, dict):
        raise BenchError(f"{where}: not an object")
    runs = raw.get("runs")
    if not isinstance(runs, dict):
        raise BenchError(f"{where}: no object 'runs' carrying the source samples")
    rust_runs = _samples(runs.get("rust"), f"{where}.runs.rust")
    cpp_runs = _samples(runs.get("cpp"), f"{where}.runs.cpp")
    if len(rust_runs) != len(cpp_runs):
        raise BenchError(
            f"{where}: {len(rust_runs)} Rust sample(s) against "
            f"{len(cpp_runs)} vendored sample(s); the two sides did not "
            "take the same number of repetitions"
        )
    return Row(
        name=_text(raw.get("name"), f"{where}.name"),
        kind=_text(raw.get("kind"), f"{where}.kind"),
        iterations=_count(raw.get("iterations"), f"{where}.iterations"),
        rust_ns=_measure(raw.get("rust_ns"), f"{where}.rust_ns"),
        cpp_ns=_measure(raw.get("cpp_ns"), f"{where}.cpp_ns"),
        ratio=_measure(raw.get("ratio"), f"{where}.ratio"),
        rust_runs=rust_runs,
        cpp_runs=cpp_runs,
    )


def _protocol(raw: Any, path: Path) -> Protocol:
    """One validated protocol block of a document."""
    where = f"{path}: protocol"
    if not isinstance(raw, dict):
        raise BenchError(f"{where}: not an object")
    aggregate = raw.get("aggregate")
    if not isinstance(aggregate, str) or aggregate not in AGGREGATES:
        raise BenchError(
            f"{where}: aggregate rule {aggregate!r} is not one this check can "
            f"verify (known: {', '.join(sorted(AGGREGATES))}); teach the check "
            "the rule before trusting a baseline it produced"
        )
    pin = raw.get("pin")
    if pin is not None and (isinstance(pin, bool) or not isinstance(pin, int)):
        raise BenchError(f"{where}.pin: not an integer or null ({pin!r})")
    return Protocol(
        runs=_count(raw.get("runs"), f"{where}.runs"),
        warmup=_count(raw.get("warmup"), f"{where}.warmup", allow_zero=True),
        pin=pin,
        aggregate=aggregate,
    )


def _environment(raw: Any, path: Path) -> Environment:
    """One validated environment block of a document."""
    where = f"{path}: environment"
    if not isinstance(raw, dict):
        raise BenchError(f"{where}: not an object")
    loadavg = _measure(raw.get("loadavg"), f"{where}.loadavg")
    return Environment(
        cpu=_text(raw.get("cpu"), f"{where}.cpu", allow_none=True),
        governor=_text(raw.get("governor"), f"{where}.governor", allow_none=True),
        loadavg=loadavg,
        commit=_text(raw.get("commit"), f"{where}.commit", allow_none=True),
        rustc=_text(raw.get("rustc"), f"{where}.rustc", allow_none=True),
        date=_text(raw.get("date"), f"{where}.date"),
    )


def checked_document(raw: Any, path: Path) -> Document:
    """Validate one harness document, naming the site of every defect."""
    if not isinstance(raw, dict):
        raise BenchError(f"{path}: not a JSON object")
    schema = raw.get("schema")
    if schema != SCHEMA:
        raise BenchError(
            f"{path}: schema {schema!r} is not the {SCHEMA} this check reads"
        )
    protocol = _protocol(raw.get("protocol"), path)
    rows_raw = raw.get("rows")
    if not isinstance(rows_raw, list) or not rows_raw:
        raise BenchError(f"{path}: no non-empty 'rows' list")
    rows = tuple(_row(item, index, path) for index, item in enumerate(rows_raw))
    seen: set[str] = set()
    for row in rows:
        if row.name in seen:
            raise BenchError(f"{path}: two rows are named {row.name!r}")
        seen.add(row.name)
        if len(row.rust_runs) != protocol.runs:
            raise BenchError(
                f"{path}: row {row.name!r} carries {len(row.rust_runs)} "
                f"sample(s), protocol.runs is {protocol.runs}"
            )
    return Document(
        protocol=protocol,
        environment=_environment(raw.get("environment"), path),
        rows=rows,
    )


def load_document(path: Path, what: str) -> Document:
    """Read and validate one JSON document."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise BenchError(f"cannot read {what} {path}: {exc}") from exc
    try:
        raw = json.loads(text)
    except json.JSONDecodeError as exc:
        raise BenchError(f"{what} {path} is not JSON: {exc}") from exc
    return checked_document(raw, path)


def _plain(value: float | None) -> int | float | None:
    """A number as JSON prints it: an integer when it is one, null when absent."""
    if value is None:
        return None
    return int(value) if float(value).is_integer() else value


def document_json(document: Document) -> dict[str, Any]:
    """The document as the harness writes it, ready to commit as the baseline."""
    return {
        "schema": SCHEMA,
        "protocol": {
            "runs": document.protocol.runs,
            "warmup": document.protocol.warmup,
            "pin": document.protocol.pin,
            "aggregate": document.protocol.aggregate,
        },
        "environment": {
            "cpu": document.environment.cpu,
            "governor": document.environment.governor,
            "loadavg": document.environment.loadavg,
            "commit": document.environment.commit,
            "rustc": document.environment.rustc,
            "date": document.environment.date,
        },
        "rows": [
            {
                "name": row.name,
                "kind": row.kind,
                "iterations": row.iterations,
                "rust_ns": _plain(row.rust_ns),
                "cpp_ns": _plain(row.cpp_ns),
                "ratio": _plain(row.ratio),
                "runs": {
                    "rust": [_plain(value) for value in row.rust_runs],
                    "cpp": [_plain(value) for value in row.cpp_runs],
                },
            }
            for row in document.rows
        ],
    }


# ---------------------------------------------------------------------------
# Running the harness
# ---------------------------------------------------------------------------


def parse_load_average(text: str) -> float:
    """The 1-minute load average out of a ``/proc/loadavg`` line."""
    fields = text.split()
    if not fields:
        raise BenchError(f"{LOADAVG} is empty; the load average cannot be read")
    try:
        return float(fields[0])
    except ValueError as exc:
        raise BenchError(
            f"{LOADAVG}: the 1-minute figure {fields[0]!r} is not a number"
        ) from exc


def read_load_average(path: Path = LOADAVG) -> float:
    """Read the 1-minute load average, refusing a machine it cannot see."""
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise BenchError(
            f"cannot read {path}: {exc} — the load average is what decides "
            "whether a number is a result"
        ) from exc
    return parse_load_average(text)


def busy(load: float, limit: float) -> bool:
    """Whether the machine is too busy to measure, given the caller's limit.

    A limit of 0 (or less) refuses every run: no 1-minute average can prove a
    machine quiet enough for a measurement the caller declared intolerant.
    """
    if limit <= 0:
        return True
    return load > limit


def require_tool(tool: str, purpose: str) -> str:
    """The path of a tool the measurement needs, or a message naming it."""
    path = shutil.which(tool)
    if path is None:
        raise BenchError(f"`{tool}` is not installed; {purpose}")
    return path


def merge_documents(documents: Sequence[Document]) -> Document:
    """Merge the per-process documents into one, under the harness's rule.

    The harness compares both executors on the same rows, so the row set, the
    row kinds, the iteration counts and the protocol must agree across the
    processes; a disagreement is reported rather than averaged away.
    """
    if not documents:
        raise BenchError("no harness run produced a document")
    first = documents[0]
    for index, document in enumerate(documents[1:], 2):
        for field in ("runs", "warmup", "pin", "aggregate"):
            if getattr(document.protocol, field) != getattr(first.protocol, field):
                raise BenchError(
                    f"harness process {index} took {field} "
                    f"{getattr(document.protocol, field)!r}, process 1 took "
                    f"{getattr(first.protocol, field)!r}; the repetitions are "
                    "not the same protocol and cannot be merged"
                )
        if [row.name for row in document.rows] != [row.name for row in first.rows]:
            raise BenchError(
                f"harness process {index} measured a different row set than "
                "process 1; the rows cannot be merged"
            )
    aggregate = AGGREGATES[first.protocol.aggregate]
    rows: list[Row] = []
    for index, row in enumerate(first.rows):
        rust_runs: list[float] = []
        cpp_runs: list[float] = []
        for document in documents:
            other = document.rows[index]
            if other.kind != row.kind:
                raise BenchError(
                    f"row {row.name!r} is a {row.kind!r} row in one process "
                    f"and a {other.kind!r} row in another"
                )
            if other.iterations != row.iterations:
                raise BenchError(
                    f"row {row.name!r} ran {row.iterations} iteration(s) in "
                    f"one process and {other.iterations} in another"
                )
            rust_runs.extend(other.rust_runs)
            cpp_runs.extend(other.cpp_runs)
        rust_ns = aggregate(rust_runs)
        cpp_ns = aggregate(cpp_runs)
        rows.append(
            Row(
                name=row.name,
                kind=row.kind,
                iterations=row.iterations,
                rust_ns=rust_ns,
                cpp_ns=cpp_ns,
                ratio=round(rust_ns / cpp_ns, 4) if cpp_ns else None,
                rust_runs=tuple(rust_runs),
                cpp_runs=tuple(cpp_runs),
            )
        )
    runs = first.protocol.runs * len(documents)
    if len(rows[0].rust_runs) != runs:
        raise BenchError(
            f"merged {len(rows[0].rust_runs)} sample(s) per row, the "
            f"protocol accounts for {runs}"
        )
    return Document(
        protocol=Protocol(
            runs=runs,
            warmup=first.protocol.warmup,
            pin=first.protocol.pin,
            aggregate=first.protocol.aggregate,
        ),
        environment=replace(
            first.environment,
            loadavg=max(
                (
                    document.environment.loadavg
                    for document in documents
                    if document.environment.loadavg is not None
                ),
                default=None,
            ),
        ),
        rows=tuple(rows),
    )


def measure(
    *,
    runs: int,
    core: int,
    corpora: Sequence[str],
    scripts: Sequence[str],
    quiet: bool,
) -> Document:
    """Run the harness once per repetition, merge the documents, check them."""
    taskset = require_tool(
        "taskset", "every repetition is pinned to one core with taskset"
    )
    flock = require_tool("flock", "cargo runs take the shared lock /tmp/cargo.lock")
    documents: list[Document] = []
    if not quiet:
        print(
            f"bench: cargo runs under the shared lock {CARGO_LOCK}",
            file=sys.stderr,
        )
    with tempfile.TemporaryDirectory(prefix="krkr-bench-") as scratch:
        for index in range(runs):
            target = Path(scratch) / f"repetition-{index + 1}.json"
            if not quiet:
                print(
                    f"bench: repetition {index + 1}/{runs} -> {target}",
                    file=sys.stderr,
                )
            command = [
                taskset,
                "-c",
                str(core),
                flock,
                str(CARGO_LOCK),
                *HARNESS,
                "--",
                "--runs",
                "1",
                "--pin",
                str(core),
                "--json",
                str(target),
            ]
            for name in corpora:
                command += ["--corpus", name]
            for script in scripts:
                command += ["--script", str(script)]
            result = subprocess.run(
                command, cwd=ROOT, stdout=subprocess.PIPE, text=True
            )
            if result.returncode != 0:
                raise BenchError(
                    f"the harness failed ({result.returncode}) on repetition "
                    f"{index + 1}/{runs}:\n    {' '.join(command)}\n"
                    + "".join(
                        f"    {line}\n" for line in result.stdout.splitlines()
                    )
                )
            if not target.is_file():
                raise BenchError(
                    f"the harness exited 0 without writing {target}; nothing "
                    "can be compared"
                )
            documents.append(load_document(target, "the harness document"))
            problems = document_problems(documents[-1], f"repetition {index + 1}")
            if problems:
                raise BenchError(
                    "the harness's document contradicts itself, so it is not "
                    "compared:\n"
                    + "".join(
                        f"    [{problem.rule}] {problem.message}\n"
                        for problem in problems
                    )
                )
    merged = merge_documents(documents)
    if merged.protocol.runs != runs:
        raise BenchError(
            f"asked for {runs} repetition(s), the harness produced "
            f"{merged.protocol.runs} sample(s) per row; the protocol in the "
            "baseline would not describe the run"
        )
    return merged


# ---------------------------------------------------------------------------
# The comparison
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Problem:
    """One finding of the comparison: a rule, the row it concerns, the text."""

    rule: str
    row: str
    message: str


@dataclass(frozen=True)
class Comparison:
    """One row of the printed table: the run beside the baseline."""

    name: str
    rust_ns: float | None
    cpp_ns: float | None
    ratio: float | None
    baseline_rust_ns: float | None
    baseline_ratio: float | None
    rust_delta: float | None
    ratio_delta: float | None
    verdict: str


def _agree(left: float, right: float) -> bool:
    """Whether two aggregates are the same number rather than near it."""
    return abs(left - right) <= max(
        AGREEMENT_EPSILON, abs(right) * AGREEMENT_EPSILON
    )


def document_problems(document: Document, label: str) -> list[Problem]:
    """The harness's own numbers that contradict each other."""
    problems: list[Problem] = []
    aggregate = AGGREGATES[document.protocol.aggregate]
    for row in document.rows:
        for side, samples, reported in (
            ("rust_ns", row.rust_runs, row.rust_ns),
            ("cpp_ns", row.cpp_runs, row.cpp_ns),
        ):
            if reported is None:
                continue
            recomputed = aggregate(samples)
            if _agree(recomputed, reported):
                continue
            problems.append(
                Problem(
                    RULE_AGGREGATE,
                    row.name,
                    f"{label} row `{row.name}`: {side} {reported:g} is not "
                    f"the {document.protocol.aggregate} of its runs "
                    f"({recomputed:g})",
                )
            )
        if row.rust_ns is None or row.cpp_ns is None or row.ratio is None:
            continue
        if row.cpp_ns == 0:
            continue
        expected = row.rust_ns / row.cpp_ns
        if abs(expected - row.ratio) <= RATIO_EPSILON:
            continue
        problems.append(
            Problem(
                RULE_RATIO,
                row.name,
                f"{label} row `{row.name}`: ratio {row.ratio:g} is not "
                f"rust_ns/cpp_ns ({expected:.4f})",
            )
        )
    return problems


def compare(
    current: Document, baseline: Document, tolerance: float
) -> tuple[list[Comparison], list[Problem]]:
    """Compare a run with the baseline under the both-worse rule."""
    problems = document_problems(baseline, "baseline")
    problems += document_problems(current, "the run")
    if current.protocol.runs != baseline.protocol.runs:
        problems.append(
            Problem(
                RULE_PROTOCOL,
                "",
                f"this run took {current.protocol.runs} repetition(s), the "
                f"baseline {baseline.protocol.runs}; the two aggregates are "
                "not comparable",
            )
        )
    if current.protocol.aggregate != baseline.protocol.aggregate:
        problems.append(
            Problem(
                RULE_PROTOCOL,
                "",
                f"this run aggregates with {current.protocol.aggregate!r}, "
                f"the baseline with {baseline.protocol.aggregate!r}",
            )
        )

    now = current.by_name()
    before = baseline.by_name()
    comparisons: list[Comparison] = []
    for name in sorted(set(now) | set(before)):
        row, base = now.get(name), before.get(name)
        if row is None:
            problems.append(
                Problem(
                    RULE_REMOVED,
                    name,
                    f"`{name}` is in the baseline but not in this run — a "
                    "removed row shrinks the benchmark",
                )
            )
            comparisons.append(
                Comparison(
                    name,
                    None,
                    None,
                    None,
                    base.rust_ns,
                    base.ratio,
                    None,
                    None,
                    "removed",
                )
            )
            continue
        if base is None:
            problems.append(
                Problem(
                    RULE_ADDED,
                    name,
                    f"`{name}` is measured but not in the baseline — record "
                    "it with --update, or the benchmark grew unrecorded",
                )
            )
            comparisons.append(
                Comparison(
                    name,
                    row.rust_ns,
                    row.cpp_ns,
                    row.ratio,
                    None,
                    None,
                    None,
                    None,
                    "added",
                )
            )
            continue
        missing = [
            side
            for side, current_value, base_value in (
                ("rust_ns", row.rust_ns, base.rust_ns),
                ("cpp_ns", row.cpp_ns, base.cpp_ns),
                ("ratio", row.ratio, base.ratio),
            )
            if current_value is None or base_value is None
        ]
        if missing:
            problems.append(
                Problem(
                    RULE_UNMEASURED,
                    name,
                    f"`{name}`: no {', '.join(missing)} — one side measured "
                    "nothing, so the row cannot be compared",
                )
            )
            comparisons.append(
                Comparison(
                    name,
                    row.rust_ns,
                    row.cpp_ns,
                    row.ratio,
                    base.rust_ns,
                    base.ratio,
                    None,
                    None,
                    "unmeasured",
                )
            )
            continue
        if base.rust_ns == 0 or base.ratio == 0:
            problems.append(
                Problem(
                    RULE_UNMEASURED,
                    name,
                    f"`{name}`: the baseline reports rust_ns "
                    f"{base.rust_ns:g} and ratio {base.ratio:g}; a zero "
                    "cannot be a denominator",
                )
            )
            comparisons.append(
                Comparison(
                    name,
                    row.rust_ns,
                    row.cpp_ns,
                    row.ratio,
                    base.rust_ns,
                    base.ratio,
                    None,
                    None,
                    "unmeasured",
                )
            )
            continue
        rust_delta = (row.rust_ns - base.rust_ns) / base.rust_ns
        ratio_delta = (row.ratio - base.ratio) / base.ratio
        changed = row.kind != base.kind or row.iterations != base.iterations
        if changed:
            problems.append(
                Problem(
                    RULE_CHANGED,
                    name,
                    f"`{name}` is a {row.kind} row of {row.iterations} "
                    f"iteration(s), the baseline a {base.kind} row of "
                    f"{base.iterations}; the times are not comparable",
                )
            )
        if rust_delta > tolerance and ratio_delta > tolerance:
            verdict = "regressed"
            problems.append(
                Problem(
                    RULE_REGRESSED,
                    name,
                    f"`{name}`: rust_ns {row.rust_ns:g} is {rust_delta:+.1%} "
                    f"and ratio {row.ratio:g} is {ratio_delta:+.1%} over the "
                    f"baseline (tolerance {tolerance:.0%})",
                )
            )
        elif rust_delta < -tolerance and ratio_delta < -tolerance:
            verdict = "faster"
        elif changed:
            verdict = "changed"
        else:
            verdict = "ok"
        comparisons.append(
            Comparison(
                name,
                row.rust_ns,
                row.cpp_ns,
                row.ratio,
                base.rust_ns,
                base.ratio,
                rust_delta,
                ratio_delta,
                verdict,
            )
        )
    return comparisons, problems


# ---------------------------------------------------------------------------
# Printing
# ---------------------------------------------------------------------------


def _ns(value: float | None) -> str:
    """A nanosecond figure, or ``-`` when the side has no measurement."""
    return "-" if value is None else f"{value:,.0f}"


def _ratio(value: float | None) -> str:
    """A ratio, or ``-`` when the harness could not report one."""
    return "-" if value is None else f"{value:.4f}"


def _or_dash(value: str | None) -> str:
    """A string the host may not have answered, or ``-``."""
    return "-" if value is None else value


def _load(value: float | None) -> str:
    """A load average, or ``-`` when the kernel did not report one."""
    return "-" if value is None else f"{value:.2f}"


def _percent(delta: float | None) -> str:
    """A signed percentage, or ``-`` when there is nothing to compare."""
    return "-" if delta is None else f"{delta * 100:+.1f}%"


def table_lines(comparisons: Sequence[Comparison]) -> list[str]:
    """The comparison as an aligned table, header first."""
    header = (
        "row",
        "rust_ns",
        "cpp_ns",
        "ratio",
        "base ratio",
        "Δ rust",
        "Δ ratio",
        "verdict",
    )
    body = [
        (
            item.name,
            _ns(item.rust_ns),
            _ns(item.cpp_ns),
            _ratio(item.ratio),
            _ratio(item.baseline_ratio),
            _percent(item.rust_delta),
            _percent(item.ratio_delta),
            item.verdict,
        )
        for item in comparisons
    ]
    widths = [
        max(len(header[column]), *(len(row[column]) for row in body))
        for column in range(len(header))
    ]
    lines = []
    for index, row in enumerate([header, *body]):
        cells = [
            row[0].ljust(widths[0]),
            *(row[column].rjust(widths[column]) for column in range(1, len(row))),
        ]
        lines.append("  " + "  ".join(cells))
        if index == 0:
            lines.append("  " + "  ".join("-" * width for width in widths))
    return lines


def print_protocol(
    document: Document,
    *,
    runs: int,
    core: int,
    load: float,
    tolerance: float,
    forced: bool,
) -> None:
    """Print what makes this run comparable."""
    load_note = f"load {load:.2f}" + (" (forced)" if forced else "")
    print(
        f"bench: {len(document.rows)} row(s), {runs} harness process(es) × "
        f"1 run each, aggregate {document.protocol.aggregate}, core {core}, "
        f"{load_note}, tolerance {tolerance:.0%}"
    )


def print_findings(problems: Sequence[Problem]) -> None:
    """Print every finding, one per line."""
    for problem in problems:
        print(f"  [{problem.rule}] {problem.message}")


def verdict_line(problems: Sequence[Problem], tolerance: float) -> str:
    """The one-line summary of the comparison."""
    regressed = sum(1 for problem in problems if problem.rule == RULE_REGRESSED)
    added = sum(1 for problem in problems if problem.rule == RULE_ADDED)
    removed = sum(1 for problem in problems if problem.rule == RULE_REMOVED)
    unmeasured = sum(1 for problem in problems if problem.rule == RULE_UNMEASURED)
    changed = sum(1 for problem in problems if problem.rule == RULE_CHANGED)
    other = (
        len(problems) - regressed - added - removed - unmeasured - changed
    )
    if not problems:
        return (
            f"bench: OK — no row is worse on both metrics by more than "
            f"{tolerance:.0%}"
        )
    parts = []
    if regressed:
        parts.append(f"{regressed} row(s) worse on both metrics")
    if unmeasured:
        parts.append(f"{unmeasured} row(s) without a measurement")
    if changed:
        parts.append(f"{changed} row(s) measure another workload")
    if added:
        parts.append(f"{added} row(s) not in the baseline")
    if removed:
        parts.append(f"{removed} row(s) removed from the benchmark")
    if other:
        parts.append(f"{other} protocol or aggregate finding(s)")
    return "bench: FAILED — " + ", ".join(parts)


# ---------------------------------------------------------------------------
# The report
# ---------------------------------------------------------------------------


def report_lines(
    *,
    document: Document,
    comparisons: Sequence[Comparison],
    problems: Sequence[Problem],
    runs: int,
    core: int,
    tolerance: float,
    baseline_known: bool,
    accepted: bool = False,
    path: str = "docs/bench.md",
) -> list[str]:
    """The markdown report of one run.

    ``accepted`` frames the run as the one ``--update`` recorded: the deltas
    are then against the previous baseline, and the verdict is the record, not
    a pass/fail on it.
    """
    environment = document.environment
    lines = [
        "# The script benchmark",
        "",
        f"Generated by `uv run --project scripts krkr-gate bench --report {path}`; "
        "the numbers are the run's and the deltas are "
        "against `scripts/fixtures/bench/baseline.json`. Do not hand-edit the "
        "file — regenerate it.",
        "",
        "## Protocol",
        "",
        "| field | value |",
        "|---|---|",
        f"| harness processes | {runs} |",
        "| runs per process | 1 |",
        f"| repetitions | {document.protocol.runs} |",
        f"| warmup | {document.protocol.warmup} |",
        f"| aggregate | {document.protocol.aggregate} |",
        f"| core | {core} |",
        f"| tolerance | {tolerance:.0%} |",
        "",
        "## Environment",
        "",
        "| field | value |",
        "|---|---|",
        f"| cpu | {_or_dash(environment.cpu)} |",
        f"| governor | {_or_dash(environment.governor)} |",
        f"| load average (1 min) | {_load(environment.loadavg)} |",
        f"| commit | {_or_dash(environment.commit)} |",
        f"| rustc | {_or_dash(environment.rustc)} |",
        f"| date | {environment.date} |",
        "",
        "## Rows",
        "",
        "| row | rust_ns | cpp_ns | ratio | baseline ratio | Δ rust "
        "| Δ ratio | verdict |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for item in comparisons:
        lines.append(
            "| `{name}` | {rust} | {cpp} | {ratio} | {base} | {drust} | "
            "{dratio} | {verdict} |".format(
                name=item.name,
                rust=_ns(item.rust_ns),
                cpp=_ns(item.cpp_ns),
                ratio=_ratio(item.ratio),
                base=_ratio(item.baseline_ratio),
                drust=_percent(item.rust_delta),
                dratio=_percent(item.ratio_delta),
                verdict=item.verdict,
            )
        )
    if not baseline_known:
        lines += ["", "No baseline was compared: this run is the recorded one."]
    lines += ["", "## Deltas", ""]
    listed = 0
    for item in comparisons:
        if item.verdict in ("added", "removed", "unmeasured"):
            lines.append(
                f"- `{item.name}`: {item.verdict} — see the table above"
            )
            listed += 1
            continue
        if item.rust_delta is None or item.ratio_delta is None:
            continue
        if (
            abs(item.rust_delta) > REPORT_DELTA
            or abs(item.ratio_delta) > REPORT_DELTA
            or item.verdict != "ok"
        ):
            lines.append(
                f"- `{item.name}`: rust_ns {_ns(item.baseline_rust_ns)} → "
                f"{_ns(item.rust_ns)} ({_percent(item.rust_delta)}), ratio "
                f"{_ratio(item.baseline_ratio)} → {_ratio(item.ratio)} "
                f"({_percent(item.ratio_delta)}) — {item.verdict}"
            )
            listed += 1
    if not listed:
        lines.append(
            f"- No row moved by more than {REPORT_DELTA:.0%} on either metric."
        )
    if problems:
        lines += [
            "",
            "## Changes from the previous baseline" if accepted else "## Findings",
            "",
        ]
        lines += [f"- `[{problem.rule}]` {problem.message}" for problem in problems]
    if accepted:
        lines += [
            "",
            f"**bench: baseline updated — {len(document.rows)} row(s) "
            "recorded**",
            "",
        ]
    else:
        lines += ["", f"**{verdict_line(problems, tolerance)}**", ""]
    return lines


# ---------------------------------------------------------------------------
# Self-test
# ---------------------------------------------------------------------------


def _fixture(path: Path) -> Document:
    return load_document(path, "the bench self-test fixture")


def self_test_problems() -> list[str]:
    """The comparison logic checked against the three committed documents.

    The pass document is a run that must compare clean — including a row whose
    Rust time is 30% worse while its ratio improved, which is noise and not a
    regression. The regressed document differs from it in one row only, and
    that row must be the one finding. The checks below also drive the rules
    the fixtures cannot hold as files: a row present on one side only, a row
    that measures another workload, a document whose aggregate contradicts
    its own samples, and two processes merged under the harness's rule.
    """
    problems: list[str] = []
    try:
        baseline = _fixture(SELF_TEST_BASELINE)
        passing = _fixture(SELF_TEST_PASS)
        regressed = _fixture(SELF_TEST_REGRESSED)
    except BenchError as exc:
        return [str(exc)]

    for path, document in (
        (SELF_TEST_BASELINE, baseline),
        (SELF_TEST_PASS, passing),
        (SELF_TEST_REGRESSED, regressed),
    ):
        for problem in document_problems(document, path.name):
            problems.append(f"{path.name}: {problem.message}")

    clean, findings = compare(passing, baseline, DEFAULT_TOLERANCE)
    if findings:
        problems.append(
            "the pass fixture produced "
            + ", ".join(f"`{problem.rule}`" for problem in findings)
        )
    verdicts = {item.name: item.verdict for item in clean}
    if verdicts != {"array_push": "ok", "dict_get": "ok", "locals": "ok"}:
        problems.append(f"the pass fixture verdicts are {verdicts}")
    noise = next(item for item in clean if item.name == "array_push")
    if noise.rust_delta is None or noise.rust_delta <= DEFAULT_TOLERANCE:
        problems.append(
            "the pass fixture's noise row must be worse on rust_ns alone "
            f"(delta {noise.rust_delta})"
        )
    if noise.ratio_delta is None or noise.ratio_delta >= 0:
        problems.append(
            f"the pass fixture's noise row must have a better ratio "
            f"(delta {noise.ratio_delta})"
        )

    broken, findings = compare(regressed, baseline, DEFAULT_TOLERANCE)
    regressed_rows = [
        problem.row for problem in findings if problem.rule == RULE_REGRESSED
    ]
    if regressed_rows != ["locals"]:
        problems.append(
            f"the regressed fixture must flag `locals` and nothing else, "
            f"flagged {regressed_rows}"
        )
    if len(findings) != 1:
        problems.append(
            "the regressed fixture must produce one finding, produced "
            + ", ".join(f"`{problem.rule}`" for problem in findings)
        )
    other = {item.name: item.verdict for item in broken}
    if other.get("array_push") != "ok" or other.get("dict_get") != "ok":
        problems.append(f"the regressed fixture changed another row: {other}")

    # A row the run no longer measures, and a row the baseline never recorded.
    shrunk = replace(
        passing, rows=tuple(row for row in passing.rows if row.name != "dict_get")
    )
    _table, findings = compare(shrunk, baseline, DEFAULT_TOLERANCE)
    if [problem.rule for problem in findings] != [RULE_REMOVED]:
        problems.append(
            "a dropped row must be reported as removed, reported "
            + ", ".join(f"`{problem.rule}`" for problem in findings)
        )
    grown_row = Row(
        name="stack_push",
        kind="corpus",
        iterations=10000,
        rust_ns=500.0,
        cpp_ns=1000.0,
        ratio=0.5,
        rust_runs=(500.0,),
        cpp_runs=(1000.0,),
    )
    grown = replace(passing, rows=(*passing.rows, grown_row))
    _table, findings = compare(grown, baseline, DEFAULT_TOLERANCE)
    if [problem.rule for problem in findings] != [RULE_ADDED]:
        problems.append(
            "a row the baseline lacks must be reported as added, reported "
            + ", ".join(f"`{problem.rule}`" for problem in findings)
        )

    # A row that measures another workload than the baseline's row of that name.
    retimed = replace(
        passing,
        rows=tuple(
            replace(row, iterations=row.iterations * 2)
            if row.name == "locals"
            else row
            for row in passing.rows
        ),
    )
    _table, findings = compare(retimed, baseline, DEFAULT_TOLERANCE)
    if [problem.rule for problem in findings] != [RULE_CHANGED]:
        problems.append(
            "another iteration count must be reported as a changed row, "
            "reported " + ", ".join(f"`{problem.rule}`" for problem in findings)
        )

    # A document whose reported aggregate is not the aggregate of its samples.
    twisted = replace(
        passing,
        rows=tuple(
            replace(
                row,
                rust_ns=row.rust_ns * 2,
                ratio=round(row.rust_ns * 2 / row.cpp_ns, 4),
            )
            if row.name == "locals"
            else row
            for row in passing.rows
        ),
    )
    _table, findings = compare(twisted, baseline, DEFAULT_TOLERANCE)
    twisted_rules = [problem.rule for problem in findings]
    if RULE_AGGREGATE not in twisted_rules or RULE_RATIO in twisted_rules:
        problems.append(
            "an aggregate that contradicts its samples must be reported, "
            "reported " + ", ".join(f"`{rule}`" for rule in twisted_rules)
        )

    # A ratio that is not the two times divided.
    mismatched = replace(
        passing,
        rows=tuple(
            replace(row, ratio=round(row.ratio * 2, 4))
            if row.name == "locals"
            else row
            for row in passing.rows
        ),
    )
    _table, findings = compare(mismatched, baseline, DEFAULT_TOLERANCE)
    if RULE_RATIO not in [problem.rule for problem in findings]:
        problems.append(
            "a ratio that does not divide must be reported, reported "
            + ", ".join(f"`{problem.rule}`" for problem in findings)
        )

    # A baseline taken under another protocol is not comparable.
    trimmed_rows = tuple(
        replace(row, rust_runs=row.rust_runs[:4], cpp_runs=row.cpp_runs[:4])
        for row in passing.rows
    )
    trimmed = replace(
        passing,
        protocol=replace(passing.protocol, runs=4),
        rows=trimmed_rows,
    )
    _table, findings = compare(trimmed, baseline, DEFAULT_TOLERANCE)
    if [problem.rule for problem in findings] != [RULE_PROTOCOL]:
        problems.append(
            "another repetition count must be reported as protocol drift, "
            "reported " + ", ".join(f"`{problem.rule}`" for problem in findings)
        )

    # A row the harness could not measure: a zero denominator has no ratio.
    unmeasured = replace(
        passing,
        rows=tuple(
            replace(row, ratio=None) if row.name == "locals" else row
            for row in passing.rows
        ),
    )
    _table, findings = compare(unmeasured, baseline, DEFAULT_TOLERANCE)
    if [problem.rule for problem in findings] != [RULE_UNMEASURED]:
        problems.append(
            "a row without a ratio must be reported as unmeasured, reported "
            + ", ".join(f"`{problem.rule}`" for problem in findings)
        )

    # The host may answer none of the environment; the document is still read.
    raw = json.loads(SELF_TEST_PASS.read_text(encoding="utf-8"))
    for field in ("cpu", "governor", "loadavg", "commit", "rustc"):
        raw["environment"][field] = None
    try:
        nullable = checked_document(raw, SELF_TEST_PASS)
    except BenchError as exc:
        problems.append(f"a host with no environment answers must be read: {exc}")
    else:
        if nullable.environment.loadavg is not None:
            problems.append(
                "a null load average must stay null " f"({nullable.environment.loadavg})"
            )

    # A baseline row whose denominator is zero cannot be divided by.
    zeroed = replace(
        baseline,
        rows=tuple(
            replace(row, rust_ns=0.0, ratio=0.0) if row.name == "locals" else row
            for row in baseline.rows
        ),
    )
    _table, findings = compare(passing, zeroed, DEFAULT_TOLERANCE)
    if RULE_UNMEASURED not in [problem.rule for problem in findings]:
        problems.append("a zero baseline must be reported, not divided by")

    # Two processes merged under the harness's rule.
    def one(value: float, cpp: float) -> Document:
        rows = tuple(
            replace(
                row,
                rust_ns=value,
                cpp_ns=cpp,
                ratio=round(value / cpp, 4),
                rust_runs=(value,),
                cpp_runs=(cpp,),
            )
            for row in passing.rows
        )
        return replace(
            passing,
            protocol=replace(passing.protocol, runs=1),
            rows=rows,
        )

    merged = merge_documents([one(1000.0, 2000.0), one(900.0, 2000.0)])
    merged_row = merged.by_name()["locals"]
    if merged.protocol.runs != 2:
        problems.append(
            f"the merged protocol has {merged.protocol.runs} repetitions, not 2"
        )
    if merged_row.rust_ns != 900.0 or len(merged_row.rust_runs) != 2:
        problems.append(
            f"the merged row reports {merged_row.rust_ns} over "
            f"{len(merged_row.rust_runs)} sample(s), not the minimum of two"
        )

    if parse_load_average("0.42 0.31 0.20 1/123 456") != 0.42:
        problems.append("the load average is not read from the first field")
    try:
        parse_load_average("busy")
    except BenchError:
        pass
    else:
        problems.append("a malformed load average must be refused")
    if not busy(0.5, 0.0):
        problems.append("a limit of 0 must refuse every run")
    if not busy(2.5, 2.0) or busy(1.9, 2.0):
        problems.append("the busy rule does not compare against --load-max")
    return problems


def self_test() -> int:
    """Run the comparison self-test and print its one-line verdict."""
    problems = self_test_problems()
    if problems:
        report_self_test_failure(
            "ERROR: bench self-test failed",
            problems,
            "  Fix the comparison; do not silence the self-test.",
        )
        return 1
    print(
        "bench: self-test ok (3 fixture documents, 8 comparison rules, "
        "the load rule and the merge)"
    )
    return 0


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------


def _shown(path: Path) -> Path:
    """A path as the messages name it: from the repository root when it is in it."""
    try:
        return path.relative_to(ROOT)
    except ValueError:
        return path


def write_report(
    path: Path,
    *,
    document: Document,
    comparisons: Sequence[Comparison],
    problems: Sequence[Problem],
    runs: int,
    core: int,
    tolerance: float,
    baseline_known: bool,
    accepted: bool = False,
) -> None:
    """Write the markdown report, naming where it went."""
    target = path if path.is_absolute() else ROOT / path
    target.parent.mkdir(parents=True, exist_ok=True)
    lines = report_lines(
        document=document,
        comparisons=comparisons,
        problems=problems,
        runs=runs,
        core=core,
        tolerance=tolerance,
        baseline_known=baseline_known,
        accepted=accepted,
        path=_shown(target),
    )
    target.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"bench: report written -> {_shown(target)}")


def run(args: argparse.Namespace) -> int:
    """Measure, compare, and report under the caller's flags."""
    if self_test() != 0:
        return 1

    load = read_load_average()
    over = busy(load, args.load_max)
    if over and not args.force:
        print(
            f"bench: refusing to measure — the 1-minute load average is "
            f"{load:.2f}, above --load-max {args.load_max:.2f}."
        )
        print("  A number taken on a busy machine is not a result (docs/perf.md §1).")
        print("  Wait for the machine to go quiet, or pass --force to measure anyway.")
        return 1
    if over:
        print(
            f"bench: measuring on a loaded machine (load {load:.2f} > "
            f"--load-max {args.load_max:.2f}) because --force was given.",
            file=sys.stderr,
        )
    elif not args.quiet:
        print(f"bench: load average {load:.2f} (limit {args.load_max:.2f})")

    if not args.update and not BASELINE.is_file():
        raise BenchError(
            f"no baseline at {_shown(BASELINE)} — create it once with\n"
            "    uv run --project scripts krkr-gate bench --update"
        )

    document = measure(
        runs=args.runs,
        core=args.core,
        corpora=args.corpus or (),
        scripts=args.script or (),
        quiet=args.quiet,
    )
    if (
        document.protocol.pin is not None
        and document.protocol.pin != args.core
        and not args.quiet
    ):
        print(
            f"bench: note: the harness reports pin {document.protocol.pin}, "
            f"the check pinned core {args.core}",
            file=sys.stderr,
        )
    if not args.quiet:
        print_protocol(
            document,
            runs=args.runs,
            core=args.core,
            load=load,
            tolerance=args.tolerance,
            forced=over,
        )

    if args.update:
        missing = [
            row.name
            for row in document.rows
            if row.rust_ns is None or row.cpp_ns is None or row.ratio is None
        ]
        if missing:
            raise BenchError(
                "the run did not measure every row, so it cannot become the "
                "baseline:"
                + "".join(f"\n    {name}" for name in missing)
            )
        previous = (
            load_document(BASELINE, "the baseline") if BASELINE.is_file() else None
        )
        if previous is None:
            comparisons: list[Comparison] = []
            problems: list[Problem] = []
        else:
            comparisons, problems = compare(document, previous, args.tolerance)
        BASELINE.parent.mkdir(parents=True, exist_ok=True)
        BASELINE.write_text(
            json.dumps(document_json(document), indent=2) + "\n", encoding="utf-8"
        )
        if previous is None:
            print(
                f"bench: baseline created — {len(document.rows)} row(s) -> "
                f"{_shown(BASELINE)}"
            )
        else:
            print("")
            for line in table_lines(comparisons):
                print(line)
            print("")
            print_findings(problems)
            worse = [
                problem.row for problem in problems if problem.rule == RULE_REGRESSED
            ]
            print(
                f"bench: baseline updated — {len(document.rows)} row(s) -> "
                f"{_shown(BASELINE)}"
            )
            if worse:
                print(
                    f"  {len(worse)} row(s) are worse than the previous "
                    f"baseline: " + ", ".join(worse)
                )
            else:
                print(
                    f"  no row is worse on both metrics by more than "
                    f"{args.tolerance:.0%}"
                )
        if args.report is not None:
            write_report(
                args.report,
                document=document,
                comparisons=comparisons,
                problems=problems,
                runs=args.runs,
                core=args.core,
                tolerance=args.tolerance,
                baseline_known=previous is not None,
                accepted=True,
            )
        return 0

    baseline = load_document(BASELINE, "the baseline")
    if baseline.protocol.pin != document.protocol.pin and not args.quiet:
        print(
            f"bench: note: the baseline was pinned to core "
            f"{baseline.protocol.pin}, this run to {document.protocol.pin}"
        )
    comparisons, problems = compare(document, baseline, args.tolerance)
    if not args.quiet:
        print("")
        for line in table_lines(comparisons):
            print(line)
        print("")
    if args.report is not None:
        write_report(
            args.report,
            document=document,
            comparisons=comparisons,
            problems=problems,
            runs=args.runs,
            core=args.core,
            tolerance=args.tolerance,
            baseline_known=True,
        )
    if problems:
        print("")
        print_findings(problems)
        print("")
        print(verdict_line(problems, args.tolerance))
        if any(problem.rule in (RULE_ADDED, RULE_REMOVED) for problem in problems):
            print(
                "  A row that exists on one side only is a baseline change: "
                "review it, then run\n"
                "      uv run --project scripts krkr-gate bench --update"
            )
        if any(problem.rule == RULE_REGRESSED for problem in problems):
            print(
                "  A row worse on both metrics is a regression. Profile it "
                "before accepting it;\n"
                "  if it is intended, record it with `bench --update` in the "
                "same change."
            )
        return 1
    if not args.quiet:
        print(verdict_line(problems, args.tolerance))
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--runs",
        type=int,
        default=DEFAULT_RUNS,
        help=f"harness processes, one repetition each (default {DEFAULT_RUNS})",
    )
    parser.add_argument(
        "--core",
        type=int,
        default=DEFAULT_CORE,
        help=f"the CPU every repetition is pinned to with taskset "
        f"(default {DEFAULT_CORE})",
    )
    parser.add_argument(
        "--tolerance",
        type=float,
        default=DEFAULT_TOLERANCE,
        help="the fraction a row may worsen on both metrics before it fails "
        f"(default {DEFAULT_TOLERANCE})",
    )
    parser.add_argument(
        "--load-max",
        type=float,
        default=DEFAULT_LOAD_MAX,
        help="the 1-minute load average above which the run is refused; 0 "
        f"refuses every run (default {DEFAULT_LOAD_MAX})",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="measure even when the load average is above --load-max",
    )
    parser.add_argument(
        "--update",
        action="store_true",
        help="write this run as the new committed baseline (integrator-only: "
        "the check compares, it never rewrites the baseline)",
    )
    parser.add_argument(
        "--report",
        type=Path,
        default=None,
        help="write the markdown report of this run to PATH",
    )
    parser.add_argument(
        "--corpus",
        action="append",
        default=None,
        metavar="NAME",
        help="run only this corpus row (repeatable; passed to the harness)",
    )
    parser.add_argument(
        "--script",
        action="append",
        default=None,
        metavar="PATH",
        help="run only this script row (repeatable; passed to the harness)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run the comparison self-test and exit",
    )
    parser.add_argument("--quiet", action="store_true", help="only print failures")
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()
    if args.runs < 1:
        parser.error("--runs needs at least one repetition")
    if args.core < 0:
        parser.error("--core cannot be negative")
    if args.tolerance < 0:
        parser.error("--tolerance cannot be negative")
    if args.load_max < 0:
        parser.error("--load-max cannot be negative")
    try:
        return run(args)
    except BenchError as exc:
        print(f"bench: {exc}")
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
