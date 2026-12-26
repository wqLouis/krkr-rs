"""Command-line entry point for the krkr-rs gate checks.

Usage::

    uv run --project scripts krkr-gate <check> [check options]

``<check>`` is one of ``stateless``, ``error-handling``, ``house-style``,
``layering``, ``host-facts``, ``android-target``, ``ci``, ``surface-lock``,
``bench``, ``l4-parity``, ``c4-parity``, ``native-parity``, ``plugin-parity``,
``callback-objthis``, ``native-arity``, ``void-getter``,
``native-instance-lookup``, ``receiver-boundary``, or the ``extract-xp3`` helper.
``gate`` runs the full ordered sequence; its ``cargo`` steps are for the main
agent.  ``bench`` is a check but never a ``gate`` step: it builds the harness
and measures the machine, so it runs on its own.
"""

from __future__ import annotations

import contextlib
import io
import os
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path

from .checks import (
    android_target,
    apk_surface,
    bench,
    c4_parity,
    callback_objthis,
    ci,
    doc_lists,
    error_handling,
    extract_xp3,
    host_facts,
    house_style,
    l4_parity,
    layering,
    log_format,
    lifecycle_order,
    native_arity,
    native_construction,
    native_instance_lookup,
    native_parity,
    plugin_parity,
    receiver_boundary,
    stateless,
    storage_boundary,
    storage_media,
    surface_lock,
    void_getter,
)
from .common import REFERENCE_ENV, REFERENCE_FLAG, REPO_ROOT

# Check subcommands that run without a compiler. ``android-target`` shells out
# to ``cargo tree`` (not a build); the rest are pure file scans.
CHECKS: dict[str, Callable[[list[str]], int]] = {
    "stateless": stateless.main,
    "error-handling": error_handling.main,
    "house-style": house_style.main,
    "log-format": log_format.main,
    "layering": layering.main,
    "storage-boundary": storage_boundary.main,
    "native-construction": native_construction.main,
    "lifecycle-order": lifecycle_order.main,
    "storage-media": storage_media.main,
    "callback-objthis": callback_objthis.main,
    "native-arity": native_arity.main,
    "void-getter": void_getter.main,
    "native-instance-lookup": native_instance_lookup.main,
    "receiver-boundary": receiver_boundary.main,
    "c4-parity": c4_parity.main,
    "host-facts": host_facts.main,
    "android-target": android_target.main,
    "apk-surface": apk_surface.main,
    "ci": ci.main,
    "surface-lock": surface_lock.main,
    "bench": bench.main,
    "l4-parity": l4_parity.main,
    "native-parity": native_parity.main,
    "plugin-parity": plugin_parity.main,
    "doc-lists": doc_lists.main,
}

# The gate sequence in the AGENTS §0 order. Each step is
# ``(label, kind, name, argv)`` where ``kind`` is ``"cargo"`` or ``"check"``.
#
# ``bench`` is a check but deliberately not a step here: it builds the harness
# and runs it in release, and its numbers only mean something on a quiet
# machine, so it runs on its own (``krkr-gate bench``) and never inside the
# gate, whose result must not depend on what else the host was doing.
#
# The sequence **compares**; it never rewrites the tree.  ``surface-lock``
# reads the live dump and compares it with the committed baseline, and the
# parity checks read the reference.  The two steps that would write into the
# repository — ``surface-lock --update`` (the committed baseline) and the
# parity reports under ``docs/`` — are the integrator's explicit actions, run
# on their own and reviewed as a diff; a gate that rewrote the baseline before
# comparing it could not fail on a surface change (D29), and a gate that
# rewrote a report while checking it made the tree depend on the run.
GATE_SEQUENCE: list[tuple[str, str, str, list[str]]] = [
    ("cargo fmt", "cargo", "cargo", ["cargo", "fmt", "--all", "--", "--check"]),
    ("stateless", "check", "stateless", []),
    ("error-handling", "check", "error-handling", []),
    ("house-style", "check", "house-style", []),
    ("log-format", "check", "log-format", []),
    ("layering", "check", "layering", []),
    ("storage-boundary", "check", "storage-boundary", []),
    ("native-construction", "check", "native-construction", []),
    ("lifecycle-order", "check", "lifecycle-order", []),
    ("storage-media", "check", "storage-media", []),
    ("callback-objthis", "check", "callback-objthis", []),
    ("native-arity", "check", "native-arity", []),
    ("void-getter", "check", "void-getter", []),
    ("native-instance-lookup", "check", "native-instance-lookup", []),
    ("receiver-boundary", "check", "receiver-boundary", []),
    ("c4-parity", "check", "c4-parity", []),
    (
        "cargo clippy",
        "cargo",
        "cargo",
        ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"],
    ),
    (
        "cargo clippy platform-android",
        "cargo",
        "cargo",
        [
            "cargo",
            "clippy",
            "-p",
            "platform",
            "--features",
            "platform-android",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    ),
    ("android-target", "check", "android-target", []),
    ("apk-surface", "check", "apk-surface", []),
    ("surface-lock", "check", "surface-lock", []),
    ("l4-parity", "check", "l4-parity", ["--no-doc"]),
    ("native-parity", "check", "native-parity", ["--no-doc"]),
    ("plugin-parity", "check", "plugin-parity", ["--no-doc"]),
    ("host-facts", "check", "host-facts", []),
    ("ci", "check", "ci", []),
    ("doc-lists", "check", "doc-lists", []),
]

# The workspace and per-target test suites. These are deliberately **not** part
# of ``GATE_SEQUENCE``: the guard script is a fast static check, and the test
# suites are run separately with ``krkr-gate test``.
TEST_SEQUENCE: list[tuple[str, list[str]]] = [
    ("cargo test", ["cargo", "test", "--workspace", "--no-fail-fast"]),
    (
        "cargo test platform-linux",
        ["cargo", "test", "-p", "platform", "--features", "platform-linux"],
    ),
    (
        "cargo test platform-android",
        ["cargo", "test", "-p", "platform", "--features", "platform-android"],
    ),
]

USAGE = """krkr-gate <check> [options]

Checks:
  stateless        process-global state in the bottom-core crates
  error-handling   silent fallbacks and dropped errors (AGENTS §4)
  house-style      bean accessors, parameter shapes, comments (AGENTS §5/§6)
  log-format       every log record names its subsystem (docs/rules/logging.md)
  layering         layer vocabulary and unsafe placement (AGENTS §2/§5)
  storage-boundary script storage names that reach L2 or the host unstripped
  native-construction native instances left unconstructed at create time
  lifecycle-order  a native teardown must not take another script object's record
  storage-media    reference storage-media domains neither served nor documented
  callback-objthis  callback-invoking native members registered without objthis
  native-arity     reference zero-argument native methods rejected by a Rust guard
  void-getter      native getters returning a raw void where the reference returns an object
  native-instance-lookup invalidated native instances resolve by class; dispatch stays guarded
  receiver-boundary native/script receiver and closure boundary invariants
  c4-parity        the C4 matrix: every C++ instruction and object operation has a Rust
                   arm and a corpus case that proves it ran
  host-facts       host seams with no production installer
  android-target   per-target backend-feature resolution
  ci               the release workflow: v* -> gate -> Linux + Android -> one release
  surface-lock     VM dispatch surface vs the committed baseline
  bench            the script benchmark vs the committed baseline (never in gate)
  l4-parity        the VM surface and the VM capabilities vs the reference
  native-parity    native class surface vs the reference
  plugin-parity    plugin surface vs the reference
  doc-lists        the doc pages list the gate's steps as the gate runs them
  extract-xp3      extract a file from an XP3 archive
  gate             the ordered static gate (fmt, guards, clippy)
                   --no-cargo   run only the compiler-free checks
                   --keep-going do not stop at the first failing step
  test             the workspace and platform test suites

`bench` runs on its own and never inside `gate`: it builds the harness, runs
it pinned and refuses a busy machine, and `--update` rewrites the committed
baseline (integrator-only, like `surface-lock --update`).

Global options:
  --quiet          only print failing checks
  --verbose        print all check output (default)
  --reference PATH the reference checkout the parity checks read (default:
                   <repo>/reference, or $KRKR_REFERENCE)
"""


def _run_callable(
    func: Callable[[list[str]], int], argv: list[str]
) -> tuple[int, str]:
    """Run an in-process check, capturing its stdout and stderr."""
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        try:
            code = func(list(argv))
        except SystemExit as exc:
            code = exc.code if isinstance(exc.code, int) else 1
            if isinstance(exc.code, str):
                print(exc.code, file=sys.stderr)
    return code, out.getvalue() + err.getvalue()


def _emit(output: str) -> None:
    if output:
        sys.stdout.write(output)
        if not output.endswith("\n"):
            sys.stdout.write("\n")


def run_one(name: str, argv: list[str], quiet: bool) -> int:
    """Run one check subcommand and print its status line."""
    code, output = _run_callable(CHECKS[name], argv)
    if code != 0:
        _emit(output)
        print(f"krkr-gate: FAIL {name}")
        return code
    if not quiet:
        _emit(output)
        print(f"krkr-gate: PASS {name}")
    return 0


def _run_cargo(argv: list[str], quiet: bool) -> int:
    if quiet:
        result = subprocess.run(argv, cwd=REPO_ROOT, capture_output=True, text=True)
        if result.returncode != 0:
            sys.stdout.write(result.stdout)
            sys.stderr.write(result.stderr)
        return result.returncode
    return subprocess.run(argv, cwd=REPO_ROOT).returncode


def _split_reference(args: list[str]) -> tuple[Path | None, list[str]]:
    """Pull ``--reference PATH`` out of ``argv`` and publish it for the checks.

    Every check runs in this process, so the resolved checkout reaches them
    through ``KRKR_REFERENCE``: one option covers ``gate``, a single check,
    and the checks the gate dispatches.
    """
    rest: list[str] = []
    reference: Path | None = None
    index = 0
    while index < len(args):
        arg = args[index]
        if arg == REFERENCE_FLAG:
            if index + 1 == len(args):
                raise SystemExit(f"krkr-gate: {REFERENCE_FLAG} needs a path")
            reference = Path(args[index + 1])
            index += 2
            continue
        if arg.startswith(f"{REFERENCE_FLAG}="):
            reference = Path(arg.split("=", 1)[1])
            index += 1
            continue
        rest.append(arg)
        index += 1
    return reference, rest


def run_gate(
    argv: list[str], quiet: bool, verbose: bool
) -> int:
    no_cargo = "--no-cargo" in argv
    keep_going = "--keep-going" in argv
    failures: list[str] = []
    for label, kind, name, step_argv in GATE_SEQUENCE:
        if no_cargo and kind == "cargo":
            continue
        effective = list(step_argv)
        if no_cargo and name == "surface-lock":
            effective = ["--no-regen"]
        if kind == "cargo":
            code = _run_cargo(effective, quiet)
        else:
            code, output = _run_callable(CHECKS[name], effective)
            if code != 0 or not quiet:
                _emit(output)
        if code != 0:
            failures.append(label)
            print(f"krkr-gate: FAIL {label}")
            if not keep_going:
                break
        elif not quiet:
            print(f"krkr-gate: PASS {label}")
    if failures:
        print(f"krkr-gate: gate FAILED ({', '.join(failures)})")
        return 1
    if not quiet:
        print("krkr-gate: gate clean")
    return 0


def run_tests(quiet: bool) -> int:
    failures: list[str] = []
    for label, step_argv in TEST_SEQUENCE:
        code = _run_cargo(step_argv, quiet)
        if code != 0:
            failures.append(label)
            print(f"krkr-gate: FAIL {label}")
        elif not quiet:
            print(f"krkr-gate: PASS {label}")
    if failures:
        print(f"krkr-gate: tests FAILED ({', '.join(failures)})")
        return 1
    if not quiet:
        print("krkr-gate: tests clean")
    return 0


def main(argv: list[str] | None = None) -> int:
    args = list(argv if argv is not None else sys.argv[1:])
    quiet = "--quiet" in args
    verbose = "--verbose" in args
    args = [a for a in args if a not in ("--quiet", "--verbose")]
    reference, args = _split_reference(args)
    if reference is not None:
        os.environ[REFERENCE_ENV] = str(reference)

    if not args or args[0] in ("-h", "--help", "help"):
        print(USAGE)
        return 0
    if args[0] in ("-V", "--version"):
        from . import __version__

        print(f"krkr-gate {__version__}")
        return 0
    if args[0] == "list":
        for name in CHECKS:
            print(name)
        return 0

    command, rest = args[0], args[1:]
    if command == "gate":
        return run_gate(rest, quiet=quiet, verbose=verbose)
    if command == "test":
        return run_tests(quiet=quiet)
    if command == "extract-xp3":
        return extract_xp3.main(rest)
    if command in CHECKS:
        return run_one(command, rest, quiet=quiet)

    print(f"krkr-gate: unknown check {command!r}", file=sys.stderr)
    print(USAGE, file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
