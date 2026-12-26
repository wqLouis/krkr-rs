#!/usr/bin/env python3
"""Native/script receiver and closure boundary guard (AGENTS §0).

The receiver and closure boundary between the engine, the compatibility layer
and script callbacks has failed in several distinct ways. This check pins the
shape of each fix in the live tree:

* `retained-closure-binding` — the runtime closure view preserves the
  retained closure's metadata: `Closure::bound` consults
  `closure_unbound()` and `closure_receiver()`, `CHandle` implements both
  members, and `CHandle::owned_handle` copies `closure_unbound`.
* `script-member-receiver` — `EngineCore::member_read_with_flags_in` binds
  native callables unconditionally through `held.binds_member_receiver()`, and
  binds a script context only when the holding object is a classless host
  object (`object.class_names().is_empty()`) and the context is not
  `ContextType::Property`.
* `window-event-action` — `Window.action_target` retains the runtime script
  receiver through `retain_receiver`, and `dispatch_action_event` writes the
  action target into `event.target` and queues `owner.action(event)` on the
  retained owner.
* `layer-event-action` — `LayerInst` stores `action_owner`,
  `construct_layer` retains the constructor's first argument there, every
  native `Layer.on*` member in `layer_class` except `onHitTest` is
  registered through `event_member`, and `dispatch_event` forwards to
  `dispatch_action_event` with that owner.
* `sound-missing-action` — `forward_action` suppresses the missing-member
  error through `is_missing_member` while still warning on other failures,
  and `is_missing_member` recognizes every absent-member spelling.
* `receiver-regression-tests` — the four Rust regression test files exist,
  carry their named non-`#[ignore]` tests, and exercise the Rust executor
  paths.

The self-test runs a clean fixture tree and applies in-memory mutations to the
fixture sources, asserting that each mutation raises its matching rule.

Usage:
    uv run --project scripts krkr-gate receiver-boundary
    uv run --project scripts krkr-gate receiver-boundary --self-test
    uv run --project scripts krkr-gate receiver-boundary --quiet
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

from ..common import FIXTURES_DIR, REPO_ROOT
from ..framework import Finding, dedupe_findings, find_block, mask, match_delimiter, scan_spans

ROOT = REPO_ROOT
FIXTURES = FIXTURES_DIR / "receiver_boundary"
GOOD_TREE = FIXTURES / "good"

RULE_CLOSURE = "retained-closure-binding"
RULE_SCRIPT_MEMBER = "script-member-receiver"
RULE_WINDOW = "window-event-action"
RULE_LAYER = "layer-event-action"
RULE_SOUND = "sound-missing-action"
RULE_TESTS = "receiver-regression-tests"

VARIANT = "crates/tjs/src/vm/runtime/variant.rs"
BRIDGE = "crates/tjs/src/vm/runtime/bridge/mod.rs"
ENGINE_CORE = "crates/tjs/src/vm/runtime/engine_core.rs"
WINDOW = "crates/compat/src/natives/visual/window.rs"
LAYER_MOD = "crates/compat/src/natives/visual/layer/mod.rs"
LAYER_EVENTS = "crates/compat/src/natives/visual/layer/events.rs"
SOUND = "crates/compat/src/natives/sound.rs"
OPTION_TEST = "crates/tjs/tests/option_callback.rs"
ACTION_TEST = "crates/compat/tests/action_complete.rs"
WINDOW_TEST = "crates/compat/tests/window_event_action.rs"
SOUND_TEST = "crates/compat/tests/sound_action_owner.rs"

TARGETS: tuple[tuple[str, str], ...] = (
    (VARIANT, RULE_CLOSURE),
    (BRIDGE, RULE_CLOSURE),
    (ENGINE_CORE, RULE_SCRIPT_MEMBER),
    (WINDOW, RULE_WINDOW),
    (LAYER_MOD, RULE_LAYER),
    (LAYER_EVENTS, RULE_LAYER),
    (SOUND, RULE_SOUND),
    (OPTION_TEST, RULE_TESTS),
    (ACTION_TEST, RULE_TESTS),
    (WINDOW_TEST, RULE_TESTS),
    (SOUND_TEST, RULE_TESTS),
)

_FN = re.compile(r"\bfn\s+([A-Za-z_]\w*)")
_FUNCTION_LINE = re.compile(
    r"^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?(?:async[ \t]+)?fn[ \t]+([A-Za-z_]\w*)"
)

WINDOW_TEST_FUNCTIONS = (
    "window_subclass_action_receives_native_window_events",
    "event_adapter_delivers_window_events_to_a_subclass_action",
    "layer_native_events_forward_action_to_the_constructor_owner",
    "event_adapter_dispatches_layer_events_to_the_window_subclass_owner",
)
OPTION_TEST_FUNCTIONS = (
    "a_callback_returned_from_eval_keeps_its_receiver_and_null_context",
)
ACTION_TEST_FUNCTIONS = (
    "a_cloned_action_complete_runs_on_its_target",
)
SOUND_TEST_FUNCTIONS = (
    "action_owner_receives_status_label_and_fade_events",
    "missing_action_member_is_not_reported",
)


def _line(text: str, pos: int) -> int:
    """The 1-based line of a byte offset."""
    return text.count("\n", 0, pos) + 1


def uncomment(text: str) -> str:
    """Blank Rust comments while keeping string literals and offsets intact."""
    out = list(text)
    for kind, start, end in scan_spans(text):
        if kind != "comment":
            continue
        for index in range(start, end):
            if out[index] != "\n":
                out[index] = " "
    return "".join(out)


def _functions(masked: str) -> dict[str, list[tuple[int, int, int]]]:
    """Map each function name to its (header, body start, body end) spans."""
    definitions: dict[str, list[tuple[int, int, int]]] = {}
    for match in _FN.finditer(masked):
        name = match.group(1)
        open_paren = masked.find("(", match.end())
        if open_paren == -1:
            continue
        close_paren = match_delimiter(masked, open_paren, "(", ")")
        if close_paren < 0:
            continue
        brace = -1
        index = close_paren + 1
        while index < len(masked):
            char = masked[index]
            if char == ";":
                break
            if char == "{":
                brace = index
                break
            index += 1
        if brace == -1:
            continue
        span = find_block(masked, brace)
        if span is None:
            continue
        definitions.setdefault(name, []).append((match.start(), span[0], span[1]))
    return definitions


def _first_function(
    definitions: dict[str, list[tuple[int, int, int]]], name: str
) -> tuple[int, int, int] | None:
    spans = definitions.get(name)
    return spans[0] if spans else None


def _function_in_range(
    definitions: dict[str, list[tuple[int, int, int]]],
    name: str,
    start: int,
    end: int,
) -> tuple[int, int, int] | None:
    return next(
        (span for span in definitions.get(name, []) if start <= span[0] < end),
        None,
    )


def _block_after(masked: str, pattern: str) -> tuple[int, int, int] | None:
    """Return (header start, body start, body end) for a matched block header."""
    match = re.search(pattern, masked)
    if match is None:
        return None
    brace = masked.find("{", match.end())
    if brace == -1:
        return None
    span = find_block(masked, brace)
    if span is None:
        return None
    return match.start(), span[0], span[1]


def _finding(rel: str, line: int, rule: str, anchor: str, message: str) -> Finding:
    return Finding(rel, line, rule, anchor, message)


def _scan_variant(rel: str, source: str) -> list[Finding]:
    masked = mask(source)
    definitions = _functions(masked)
    impl = _block_after(masked, r"\bimpl\s+Closure\b")
    findings: list[Finding] = []
    span = None
    if impl is not None:
        span = _function_in_range(definitions, "bound", impl[1], impl[2])
    if span is None:
        findings.append(
            _finding(rel, 1, RULE_CLOSURE, "Closure::bound", "Closure::bound is missing")
        )
        return findings
    body = masked[span[1] : span[2]]
    if re.search(r"\bclosure_unbound\s*\(", body) is None:
        findings.append(
            _finding(
                rel,
                _line(masked, span[0]),
                RULE_CLOSURE,
                "Closure::bound",
                "Closure::bound must consult closure_unbound()",
            )
        )
    if re.search(r"\bclosure_receiver\s*\(", body) is None:
        findings.append(
            _finding(
                rel,
                _line(masked, span[0]),
                RULE_CLOSURE,
                "Closure::bound",
                "Closure::bound must consult closure_receiver()",
            )
        )
    return findings


def _scan_bridge(rel: str, source: str) -> list[Finding]:
    masked = mask(source)
    definitions = _functions(masked)
    impl = _block_after(masked, r"\bimpl\s+Dispatch\s+for\s+CHandle\b")
    findings: list[Finding] = []
    if impl is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_CLOSURE,
                "CHandle",
                "impl Dispatch for CHandle is missing",
            )
        )
        return findings
    for name, member_pattern, message in (
        (
            "closure_receiver",
            r"self\.receiver\b",
            "CHandle::closure_receiver must answer the retained receiver",
        ),
        (
            "closure_unbound",
            r"self\.closure_unbound\b",
            "CHandle::closure_unbound must answer the retained flag",
        ),
    ):
        span = _function_in_range(definitions, name, impl[1], impl[2])
        if span is None:
            findings.append(
                _finding(
                    rel,
                    _line(masked, impl[0]),
                    RULE_CLOSURE,
                    f"CHandle::{name}",
                    f"CHandle::{name}() is missing",
                )
            )
            continue
        body = masked[span[1] : span[2]]
        if re.search(member_pattern, body) is None:
            findings.append(
                _finding(
                    rel,
                    _line(masked, span[0]),
                    RULE_CLOSURE,
                    f"CHandle::{name}",
                    message,
                )
            )
    owned = _function_in_range(definitions, "owned_handle", impl[1], impl[2])
    if owned is None:
        findings.append(
            _finding(
                rel,
                _line(masked, impl[0]),
                RULE_CLOSURE,
                "CHandle::owned_handle",
                "CHandle::owned_handle() is missing",
            )
        )
    else:
        body = masked[owned[1] : owned[2]]
        if (
            re.search(
                r"\bclosure_unbound\s*:\s*self\.closure_unbound\b", body
            )
            is None
        ):
            findings.append(
                _finding(
                    rel,
                    _line(masked, owned[0]),
                    RULE_CLOSURE,
                    "CHandle::owned_handle",
                    "CHandle::owned_handle must copy closure_unbound",
                )
            )
    return findings


def _scan_engine_core(rel: str, source: str) -> list[Finding]:
    masked = mask(source)
    definitions = _functions(masked)
    span = _first_function(definitions, "member_read_with_flags_in")
    findings: list[Finding] = []
    if span is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_SCRIPT_MEMBER,
                "member_read_with_flags_in",
                "EngineCore::member_read_with_flags_in is missing",
            )
        )
        return findings
    body = masked[span[1] : span[2]]
    compact = re.sub(r"\s+", "", body)
    line = _line(masked, span[0])
    if re.search(r"\bobjthis\s*\(\s*\)\s*\.\s*is_none\s*\(\s*\)", body) is None:
        findings.append(
            _finding(
                rel,
                line,
                RULE_SCRIPT_MEMBER,
                "member_read_with_flags_in",
                "member_read_with_flags_in must only bind a receiverless closure",
            )
        )
    if re.search(r"\.rebind\s*\(", body) is None:
        findings.append(
            _finding(
                rel,
                line,
                RULE_SCRIPT_MEMBER,
                "member_read_with_flags_in",
                "member_read_with_flags_in must rebind the receiverless callable when the guard holds",
            )
        )

    basic_ok = True
    if "held.binds_member_receiver()" not in compact:
        basic_ok = False
        findings.append(
            _finding(
                rel,
                line,
                RULE_SCRIPT_MEMBER,
                "member_read_with_flags_in",
                "member_read_with_flags_in must always bind native callables through held.binds_member_receiver()",
            )
        )
    classless = re.search(
        r"(?<![!])object\.class_names\(\)\.is_empty\(\)", compact
    )
    if classless is None or "!object.class_names().is_empty()" in compact:
        basic_ok = False
        findings.append(
            _finding(
                rel,
                line,
                RULE_SCRIPT_MEMBER,
                "member_read_with_flags_in",
                "member_read_with_flags_in may bind a script context only under object.class_names().is_empty()",
            )
        )
    if "held.context().is_some_and(" not in compact:
        basic_ok = False
        findings.append(
            _finding(
                rel,
                line,
                RULE_SCRIPT_MEMBER,
                "member_read_with_flags_in",
                "member_read_with_flags_in must bind classless host script callables through held.context().is_some_and(...)",
            )
        )
    if re.search(r"\.kind\(\)!=ContextType::Property", compact) is None:
        basic_ok = False
        findings.append(
            _finding(
                rel,
                line,
                RULE_SCRIPT_MEMBER,
                "member_read_with_flags_in",
                "member_read_with_flags_in must exclude ContextType::Property from script context binding",
            )
        )
    if basic_ok:
        native_or_host = re.search(
            r"held\.binds_member_receiver\(\)\|\|\(*object\.class_names\(\)\.is_empty\(\)&&\(*held\.context\(\)\.is_some_and\(",
            compact,
        )
        host_or_native = re.search(
            r"object\.class_names\(\)\.is_empty\(\)&&\(*held\.context\(\)\.is_some_and\([^|]*\)\|\|held\.binds_member_receiver\(\)",
            compact,
        )
        if native_or_host is None and host_or_native is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_SCRIPT_MEMBER,
                    "member_read_with_flags_in",
                    "member_read_with_flags_in must bind native callables unconditionally and restrict script contexts to classless host objects",
                )
            )
    return findings


def _scan_window(rel: str, source: str) -> list[Finding]:
    masked = mask(source)
    code = uncomment(source)
    definitions = _functions(masked)
    findings: list[Finding] = []
    target_fn = _first_function(definitions, "action_target")
    if target_fn is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_WINDOW,
                "action_target",
                "Window.action_target is missing",
            )
        )
    else:
        body = masked[target_fn[1] : target_fn[2]]
        line = _line(masked, target_fn[0])
        if re.search(r"\bretain_receiver\s*\(", body) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_WINDOW,
                    "action_target",
                    "action_target must retain the receiver through retain_receiver",
                )
            )
        if re.search(r"\bobjthis\b", body) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_WINDOW,
                    "action_target",
                    "action_target must handle the runtime script receiver objthis",
                )
            )
        if re.search(r"\bengine_id\b", body) is not None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_WINDOW,
                    "action_target",
                    "action_target must not narrow receiver retention to engine_id",
                )
            )

    dispatch_fn = _first_function(definitions, "dispatch_action_event")
    if dispatch_fn is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_WINDOW,
                "dispatch_action_event",
                "Window.dispatch_action_event is missing",
            )
        )
        return findings
    body = masked[dispatch_fn[1] : dispatch_fn[2]]
    body_code = code[dispatch_fn[1] : dispatch_fn[2]]
    line = _line(masked, dispatch_fn[0])
    if re.search(r"\bduplicate_retained\s*\(\s*target\.raw_id\(\)\s*\)", body) is None:
        findings.append(
            _finding(
                rel,
                line,
                RULE_WINDOW,
                "dispatch_action_event",
                "dispatch_action_event must put the ActionEvent target into the event",
            )
        )
    if re.search(r'\bset_member\s*\([^;]*"target"', body_code, re.S) is None:
        findings.append(
            _finding(
                rel,
                line,
                RULE_WINDOW,
                "dispatch_action_event",
                "dispatch_action_event must write the event's target member",
            )
        )
    owner_copy = re.search(
        r"\blet\s+([A-Za-z_]\w*)\s*=\s*host\s*\.\s*duplicate_retained\s*\(\s*owner\.raw_id\(\)\s*\)",
        body,
    )
    call_owner = re.search(
        r'\bcall_member\s*\(\s*([A-Za-z_]\w*)\.raw_id\(\)\s*,\s*"action"',
        body_code,
    )
    defer = re.search(r"\.defer\s*\(", body) is not None
    if owner_copy is None or call_owner is None or not defer:
        findings.append(
            _finding(
                rel,
                line,
                RULE_WINDOW,
                "dispatch_action_event",
                "dispatch_action_event must queue owner.action(event) on the retained owner",
            )
        )
    elif call_owner.group(1) != owner_copy.group(1):
        findings.append(
            _finding(
                rel,
                line,
                RULE_WINDOW,
                "dispatch_action_event",
                "dispatch_action_event must call action on the retained owner",
            )
        )
    return findings


def _layer_class_events(
    masked: str, code: str
) -> tuple[list[tuple[str, int, str]], tuple[int, str, str] | None]:
    definitions = _functions(masked)
    fn = _first_function(definitions, "layer_class")
    if fn is None:
        return [], (1, "layer_class", "Layer.layer_class is missing")
    body_start, body_end = fn[1], fn[2]
    header = re.search(
        r"\blet\s+table\b[^=]*=\s*vec!\s*\[", masked[body_start:body_end], re.S
    )
    if header is None:
        return [], (fn[0], "layer_class", "Layer.layer_class has no member table")
    open_bracket = body_start + header.end() - 1
    close_bracket = match_delimiter(masked, open_bracket, "[", "]")
    if close_bracket < 0:
        return [], (
            fn[0],
            "layer_class",
            "Layer.layer_class member table is unterminated",
        )
    segments: list[tuple[int, int]] = []
    depth = 0
    start = open_bracket + 1
    for index in range(open_bracket + 1, close_bracket):
        char = masked[index]
        if char in "([{":
            depth += 1
        elif char in ")]}":
            depth -= 1
        elif char == "," and depth == 0:
            segments.append((start, index))
            start = index + 1
    entries: list[tuple[str, int, str]] = []
    for segment_start, segment_end in segments:
        segment_masked = masked[segment_start:segment_end]
        segment_code = code[segment_start:segment_end]
        name_match = re.search(r'"((?:[^"\\]|\\.)*)"', segment_code)
        if name_match is None:
            continue
        if segment_code[: name_match.start()].strip() != "(":
            continue
        if not re.match(r"\s*,", segment_code[name_match.end() :]):
            continue
        name = name_match.group(1)
        entries.append(
            (name, segment_start + name_match.start(), segment_masked[name_match.end() :])
        )
    return entries, None


def _scan_layer_mod(rel: str, source: str) -> list[Finding]:
    masked = mask(source)
    code = uncomment(source)
    definitions = _functions(masked)
    findings: list[Finding] = []

    struct = _block_after(masked, r"\bstruct\s+LayerInst\b")
    if struct is None:
        findings.append(
            _finding(rel, 1, RULE_LAYER, "LayerInst", "struct LayerInst is missing")
        )
    else:
        struct_body = masked[struct[1] : struct[2]]
        if re.search(r"\baction_owner\s*:", struct_body) is None:
            findings.append(
                _finding(
                    rel,
                    _line(masked, struct[0]),
                    RULE_LAYER,
                    "LayerInst",
                    "LayerInst must carry an action_owner field",
                )
            )

    construct = _first_function(definitions, "construct_layer")
    if construct is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_LAYER,
                "construct_layer",
                "Layer.construct_layer is missing",
            )
        )
    else:
        body = masked[construct[1] : construct[2]]
        line = _line(masked, construct[0])
        if re.search(
            r"\blet\s+action_owner\s*=\s*match\s+arguments\.first\s*\(\s*\)",
            body,
        ) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_LAYER,
                    "construct_layer",
                    "construct_layer must retain arguments.first() as action_owner",
                )
            )
        if re.search(r"\bretain_closure\s*\(", body) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_LAYER,
                    "construct_layer",
                    "construct_layer must retain the constructor owner closure",
                )
            )
        if re.search(r"\binst\.action_owner\s*=\s*action_owner\s*;", body) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_LAYER,
                    "construct_layer",
                    "construct_layer must store the retained action_owner on the instance",
                )
            )

    entries, table_problem = _layer_class_events(masked, code)
    if table_problem is not None:
        pos, anchor, message = table_problem
        findings.append(
            _finding(rel, _line(masked, pos), RULE_LAYER, anchor, message)
        )
    for name, pos, expression in entries:
        if not name.startswith("on") or name == "onHitTest":
            continue
        if re.search(r"\bevent_member\s*\(", expression) is None:
            findings.append(
                _finding(
                    rel,
                    _line(masked, pos),
                    RULE_LAYER,
                    name,
                    f"Layer.{name} must be registered through event_member",
                )
            )
    return findings


def _scan_layer_events(rel: str, source: str) -> list[Finding]:
    masked = mask(source)
    definitions = _functions(masked)
    span = _first_function(definitions, "dispatch_event")
    findings: list[Finding] = []
    if span is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_LAYER,
                "dispatch_event",
                "Layer.dispatch_event is missing",
            )
        )
        return findings
    body = masked[span[1] : span[2]]
    line = _line(masked, span[0])
    if re.search(r"\baction_owner\b", body) is None:
        findings.append(
            _finding(
                rel,
                line,
                RULE_LAYER,
                "dispatch_event",
                "dispatch_event must read the layer action owner",
            )
        )
    if re.search(r"\bdispatch_action_event\s*\(", body) is None:
        findings.append(
            _finding(
                rel,
                line,
                RULE_LAYER,
                "dispatch_event",
                "dispatch_event must forward to dispatch_action_event",
            )
        )
    event_match = re.search(r"\bActionEvent\s*\{", body)
    passes_owner = False
    if event_match is not None:
        open_brace = span[1] + event_match.end() - 1
        close_brace = match_delimiter(masked, open_brace, "{", "}")
        if close_brace >= 0:
            literal = masked[open_brace + 1 : close_brace]
            passes_owner = (
                re.search(r"\bowner\s*(?:,|})", literal) is not None
                or re.search(r"\bowner\s*:\s*(?:&\s*)?owner\b", literal) is not None
            )
    if not passes_owner:
        findings.append(
            _finding(
                rel,
                line,
                RULE_LAYER,
                "dispatch_event",
                "dispatch_event must pass the action owner to ActionEvent",
            )
        )
    return findings


_MISSING_SPELLINGS = (
    (
        "the Member \"<name>\" does not exist message",
        r'starts_with\s*\(\s*"Member \\""\s*\)',
    ),
    (
        "the Member \"<name>\" does not exist suffix",
        r'ends_with\s*\(\s*"\\" does not exist"\s*\)',
    ),
    ("the member must exist message", r'==\s*"the member must exist"'),
    ("the member does not exist message", r'==\s*"the member does not exist"'),
)


def _scan_sound(rel: str, source: str) -> list[Finding]:
    masked = mask(source)
    code = uncomment(source)
    definitions = _functions(masked)
    findings: list[Finding] = []

    forward = _first_function(definitions, "forward_action")
    if forward is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_SOUND,
                "forward_action",
                "Sound.forward_action is missing",
            )
        )
    else:
        body = masked[forward[1] : forward[2]]
        line = _line(masked, forward[0])
        if re.search(r"\bhost\.call_member\s*\(", body) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_SOUND,
                    "forward_action",
                    "forward_action must dispatch through call_member",
                )
            )
        if re.search(r"!\s*is_missing_member\s*\(", body) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_SOUND,
                    "forward_action",
                    "forward_action must suppress a missing action member through is_missing_member",
                )
            )
        if re.search(r"\blog::warn!", body) is None:
            findings.append(
                _finding(
                    rel,
                    line,
                    RULE_SOUND,
                    "forward_action",
                    "forward_action must still warn on a remaining dispatch failure",
                )
            )

    missing = _first_function(definitions, "is_missing_member")
    if missing is None:
        findings.append(
            _finding(
                rel,
                1,
                RULE_SOUND,
                "is_missing_member",
                "Sound.is_missing_member is missing",
            )
        )
    else:
        body_code = code[missing[1] : missing[2]]
        line = _line(masked, missing[0])
        for label, pattern in _MISSING_SPELLINGS:
            if re.search(pattern, body_code) is None:
                findings.append(
                    _finding(
                        rel,
                        line,
                        RULE_SOUND,
                        "is_missing_member",
                        f"is_missing_member must recognize {label}",
                    )
                )
    return findings


def _test_functions(source: str) -> dict[str, tuple[int, bool]]:
    """Named #[test] functions and whether each carries #[ignore]."""
    tests: dict[str, tuple[int, bool]] = {}
    attributes: list[str] = []
    for number, line in enumerate(source.splitlines(), 1):
        stripped = line.strip()
        if stripped.startswith("#["):
            body = stripped[2:]
            attributes.append(body[:-1] if body.endswith("]") else body)
            continue
        if stripped.startswith("//"):
            continue
        match = _FUNCTION_LINE.match(line)
        if match is not None:
            names = {
                attribute.split("(")[0].split("=")[0].strip()
                for attribute in attributes
            }
            if "test" in names:
                ignored = any(
                    attribute.startswith("ignore")
                    or attribute.startswith("ignore =")
                    for attribute in attributes
                )
                tests[match.group(1)] = (number, ignored)
            attributes = []
            continue
        if not stripped:
            continue
        attributes = []
    return tests


_TEST_SPECS: dict[str, tuple[tuple[str, ...], tuple[tuple[str, str], ...]]] = {
    OPTION_TEST: (
        OPTION_TEST_FUNCTIONS,
        ((r"\brun_with_members_options\s*\(", "run_with_members_options"),),
    ),
    ACTION_TEST: (
        ACTION_TEST_FUNCTIONS,
        ((r"\benv\s*\.\s*run\s*\(", "env.run"),),
    ),
    WINDOW_TEST: (
        WINDOW_TEST_FUNCTIONS,
        (
            (r"\brun_rust\s*\(", "run_rust"),
            (r"\beval_rust_int\s*\(", "eval_rust_int"),
        ),
    ),
    SOUND_TEST: (
        SOUND_TEST_FUNCTIONS,
        (
            (r"\brun_rust\s*\(", "run_rust"),
            (r"\beval_rust_int\s*\(", "eval_rust_int"),
        ),
    ),
}


def _scan_test(rel: str, source: str) -> list[Finding]:
    required, executors = _TEST_SPECS[rel]
    findings: list[Finding] = []
    tests = _test_functions(source)
    for name in required:
        if name not in tests:
            findings.append(
                _finding(
                    rel,
                    1,
                    RULE_TESTS,
                    name,
                    f"regression test {name} is missing",
                )
            )
        elif tests[name][1]:
            findings.append(
                _finding(
                    rel,
                    tests[name][0],
                    RULE_TESTS,
                    name,
                    f"regression test {name} is #[ignore]d",
                )
            )
    masked = mask(source)
    for pattern, label in executors:
        if re.search(pattern, masked) is None:
            findings.append(
                _finding(
                    rel,
                    1,
                    RULE_TESTS,
                    label,
                    f"{rel} does not exercise the Rust executor through {label}",
                )
            )
    return findings


def scan_source(rel: str, source: str) -> list[Finding]:
    """Return every receiver-boundary violation in one Rust source."""
    if rel == VARIANT:
        return _scan_variant(rel, source)
    if rel == BRIDGE:
        return _scan_bridge(rel, source)
    if rel == ENGINE_CORE:
        return _scan_engine_core(rel, source)
    if rel == WINDOW:
        return _scan_window(rel, source)
    if rel == LAYER_MOD:
        return _scan_layer_mod(rel, source)
    if rel == LAYER_EVENTS:
        return _scan_layer_events(rel, source)
    if rel == SOUND:
        return _scan_sound(rel, source)
    if rel in _TEST_SPECS:
        return _scan_test(rel, source)
    return []


def _scan_sources(sources: dict[str, str], root_label: str | None = None) -> list[Finding]:
    findings: list[Finding] = []
    for rel, rule in TARGETS:
        if rel not in sources:
            findings.append(
                _finding(rel, 1, rule, rel, f"{rel} is missing")
            )
            continue
        findings.extend(scan_source(rel, sources[rel]))
    return dedupe_findings(findings)


def scan(root: Path = ROOT) -> list[Finding]:
    """Scan the required sources under root."""
    sources: dict[str, str] = {}
    for rel, _rule in TARGETS:
        path = root / rel
        if path.is_file():
            sources[rel] = path.read_text(encoding="utf-8", errors="replace")
    return _scan_sources(sources)


MUTATIONS: tuple[tuple[str, str, str, str, str], ...] = (
    (
        "Closure::bound ignores closure_unbound",
        VARIANT,
        "if object.closure_unbound() {",
        "if false {",
        RULE_CLOSURE,
    ),
    (
        "Closure::bound ignores closure_receiver",
        VARIANT,
        "match object.closure_receiver() {",
        "match None {",
        RULE_CLOSURE,
    ),
    (
        "CHandle drops closure_receiver",
        BRIDGE,
        "fn closure_receiver(&self) -> Option<Rc<dyn Dispatch>> {",
        "fn closure_receiver_gone(&self) -> Option<Rc<dyn Dispatch>> {",
        RULE_CLOSURE,
    ),
    (
        "CHandle closure_unbound answers false",
        BRIDGE,
        "fn closure_unbound(&self) -> bool {\n        self.closure_unbound\n    }",
        "fn closure_unbound(&self) -> bool {\n        false\n    }",
        RULE_CLOSURE,
    ),
    (
        "CHandle::owned_handle drops closure_unbound",
        BRIDGE,
        "closure_unbound: self.closure_unbound,",
        "closure_unbound: false,",
        RULE_CLOSURE,
    ),
    (
        "member read drops binds_member_receiver guard",
        ENGINE_CORE,
        "held.binds_member_receiver()",
        "false",
        RULE_SCRIPT_MEMBER,
    ),
    (
        "member read drops the classless host guard",
        ENGINE_CORE,
        "object.class_names().is_empty()",
        "true",
        RULE_SCRIPT_MEMBER,
    ),
    (
        "member read negates the classless host guard",
        ENGINE_CORE,
        "object.class_names().is_empty()",
        "!object.class_names().is_empty()",
        RULE_SCRIPT_MEMBER,
    ),
    (
        "member read gates native binds behind the classless guard",
        ENGINE_CORE,
        """                                held.binds_member_receiver()
                                    || (object.class_names().is_empty()
                                        && held.context().is_some_and(|context| {
                                            context.kind() != ContextType::Property
                                        }))""",
        """                                object.class_names().is_empty()
                                    && (held.binds_member_receiver()
                                        || held.context().is_some_and(|context| {
                                            context.kind() != ContextType::Property
                                        }))""",
        RULE_SCRIPT_MEMBER,
    ),
    (
        "member read binds property contexts",
        ENGINE_CORE,
        "context.kind() != ContextType::Property",
        "true",
        RULE_SCRIPT_MEMBER,
    ),
    (
        "action_target filters by engine_id",
        WINDOW,
        "if let Some(object) = objthis {",
        "if let Some(object) = objthis.filter(|object| object.engine_id().is_some()) {",
        RULE_WINDOW,
    ),
    (
        "action_target bypasses retain_receiver",
        WINDOW,
        'return retain_receiver(host, globals, object, "Window");',
        "return retain_host_object(host, &object, globals);",
        RULE_WINDOW,
    ),
    (
        "dispatch_action_event targets the owner",
        WINDOW,
        "duplicate_retained(target.raw_id())",
        "duplicate_retained(owner.raw_id())",
        RULE_WINDOW,
    ),
    (
        "dispatch_action_event writes another member name",
        WINDOW,
        '"target"',
        '"source"',
        RULE_WINDOW,
    ),
    (
        "dispatch_action_event calls action on another handle",
        WINDOW,
        'host.call_member(owner_copy.raw_id(), "action"',
        'host.call_member(dictionary.raw_id(), "action"',
        RULE_WINDOW,
    ),
    (
        "LayerInst drops action_owner",
        LAYER_MOD,
        "    action_owner: Option<DetachedValue>,\n",
        "",
        RULE_LAYER,
    ),
    (
        "construct_layer reads another argument",
        LAYER_MOD,
        "let action_owner = match arguments.first() {",
        "let action_owner = match arguments.get(1) {",
        RULE_LAYER,
    ),
    (
        "construct_layer stores no owner",
        LAYER_MOD,
        "inst.action_owner = action_owner;",
        "inst.action_owner = None;",
        RULE_LAYER,
    ),
    (
        "Layer event registered as rust_member",
        LAYER_MOD,
        '("onClick", event_member(engine, events::on_click)),',
        '("onClick", rust_member(engine, events::on_click)),',
        RULE_LAYER,
    ),
    (
        "Layer dispatch_event stops forwarding",
        LAYER_EVENTS,
        "dispatch_action_event(",
        "dispatch_without_action(",
        RULE_LAYER,
    ),
    (
        "Layer dispatch_event passes target as owner",
        LAYER_EVENTS,
        "            owner,\n            target: &target,",
        "            owner: &target,\n            target: &target,",
        RULE_LAYER,
    ),
    (
        "Sound forward_action stops suppressing missing member",
        SOUND,
        "&& !is_missing_member(&error)",
        "&& true",
        RULE_SOUND,
    ),
    (
        "Sound forward_action stops warning",
        SOUND,
        "log::warn!(",
        "log::debug!(",
        RULE_SOUND,
    ),
    (
        "is_missing_member drops a spelling",
        SOUND,
        '        || error == "the member must exist"\n',
        "",
        RULE_SOUND,
    ),
    (
        "option_callback test is renamed",
        OPTION_TEST,
        "fn a_callback_returned_from_eval_keeps_its_receiver_and_null_context()",
        "fn a_callback_returned_from_eval_is_missing()",
        RULE_TESTS,
    ),
    (
        "option_callback test is ignored",
        OPTION_TEST,
        "#[test]\nfn a_callback_returned_from_eval_keeps_its_receiver_and_null_context()",
        "#[test]\n#[ignore]\nfn a_callback_returned_from_eval_keeps_its_receiver_and_null_context()",
        RULE_TESTS,
    ),
    (
        "option_callback stops using the Rust executor",
        OPTION_TEST,
        "run_with_members_options(",
        "run_without_options(",
        RULE_TESTS,
    ),
    (
        "action_complete test is renamed",
        ACTION_TEST,
        "fn a_cloned_action_complete_runs_on_its_target()",
        "fn a_cloned_action_complete_is_missing()",
        RULE_TESTS,
    ),
    (
        "action_complete test is ignored",
        ACTION_TEST,
        "#[test]\nfn a_cloned_action_complete_runs_on_its_target()",
        "#[test]\n#[ignore]\nfn a_cloned_action_complete_runs_on_its_target()",
        RULE_TESTS,
    ),
    (
        "action_complete drops env.run",
        ACTION_TEST,
        "env.run(SCRIPT);",
        "env.eval(SCRIPT);",
        RULE_TESTS,
    ),
    (
        "window_event_action test is renamed",
        WINDOW_TEST,
        "fn layer_native_events_forward_action_to_the_constructor_owner()",
        "fn layer_native_events_forward_action_is_missing()",
        RULE_TESTS,
    ),
    (
        "window_event_action test is ignored",
        WINDOW_TEST,
        "#[test]\nfn event_adapter_dispatches_layer_events_to_the_window_subclass_owner()",
        "#[test]\n#[ignore]\nfn event_adapter_dispatches_layer_events_to_the_window_subclass_owner()",
        RULE_TESTS,
    ),
    (
        "window_event_action drops run_rust",
        WINDOW_TEST,
        "env.run_rust(script);",
        "env.run(script);",
        RULE_TESTS,
    ),
    (
        "window_event_action drops eval_rust_int",
        WINDOW_TEST,
        "env.eval_rust_int(expression)",
        "env.eval_int(expression)",
        RULE_TESTS,
    ),
    (
        "sound_action_owner test is renamed",
        SOUND_TEST,
        "fn missing_action_member_is_not_reported()",
        "fn missing_action_member_is_missing()",
        RULE_TESTS,
    ),
    (
        "sound_action_owner test is ignored",
        SOUND_TEST,
        "#[test]\nfn action_owner_receives_status_label_and_fade_events()",
        "#[test]\n#[ignore]\nfn action_owner_receives_status_label_and_fade_events()",
        RULE_TESTS,
    ),
    (
        "sound_action_owner drops eval_rust_int",
        SOUND_TEST,
        'env.eval_rust_int("x");',
        'env.eval_int("x");',
        RULE_TESTS,
    ),
)


def _mutate(source: str, old: str, new: str) -> str | None:
    if old not in source:
        return None
    return source.replace(old, new, 1)


def self_test() -> tuple[int, int]:
    """Run the good fixture and mutations covering every rule; return (code, count)."""
    if not GOOD_TREE.is_dir():
        print(f"ERROR: receiver-boundary self-test fixtures missing at {GOOD_TREE}")
        return 1, 0
    good: dict[str, str] = {}
    for rel, _rule in TARGETS:
        path = GOOD_TREE / rel
        if not path.is_file():
            print(f"ERROR: receiver-boundary self-test fixture missing: {rel}")
            return 1, 0
        good[rel] = path.read_text(encoding="utf-8")

    clean = _scan_sources(good)
    if clean:
        first = clean[0]
        print(
            "ERROR: receiver-boundary self-test: the good fixture "
            f"unexpectedly matched [{first.rule}] {first.location}: {first.message}"
        )
        return 1, 0

    for label, rel, old, new, rule in MUTATIONS:
        mutated_source = _mutate(good[rel], old, new)
        if mutated_source is None:
            print(
                "ERROR: receiver-boundary self-test: mutation fixture text "
                f"not found ({label})"
            )
            return 1, 0
        mutated = dict(good)
        mutated[rel] = mutated_source
        findings = _scan_sources(mutated)
        if not any(finding.rule == rule for finding in findings):
            print(
                "ERROR: receiver-boundary self-test: mutation "
                f"{label!r} did not raise {rule}"
            )
            return 1, 0
    return 0, len(MUTATIONS)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--self-test", action="store_true", help="run the mutation self-test and exit"
    )
    parser.add_argument("--quiet", action="store_true", help="only print failures")
    args = parser.parse_args(argv)

    code, mutations = self_test()
    if code:
        return code
    if args.self_test:
        print(
            "receiver-boundary self-test: "
            f"{mutations} mutation(s) flagged, good fixture clean"
        )
        return 0

    findings = scan(ROOT)
    for finding in findings:
        print(
            f"ERROR: receiver-boundary violation [{finding.rule}] "
            f"{finding.location}: {finding.message}"
        )
    if findings:
        print("")
        print(f"ERROR: {len(findings)} receiver-boundary violation(s).")
        print("  The closure/receiver boundary, action dispatch and regression")
        print("  tests must keep their pinned shapes.")
        return 1

    if not args.quiet:
        print(
            "receiver-boundary guard: clean "
            f"({len(TARGETS)} source(s), {mutations} mutation(s) covered)"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
