#!/usr/bin/env python3
"""Shared reader for classes built by the Rust native member-table seam.

Both ``native_parity`` and ``plugin_parity`` call this extractor: one shape
table, one set of name/kind resolvers, one fixture self-test and one proof
against the committed runtime surface.  A converter changes the Rust class
shape without changing either checker.
"""

from __future__ import annotations

import json
import re
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

from ..common import REPO_ROOT

SEAM_FIXTURES_DIR = REPO_ROOT / "scripts" / "krkr_gates" / "fixtures"
SURFACE_BASELINE_PATH = REPO_ROOT / "docs" / "surface" / "runtime_surface.json"


def _np():
    """The Rust lexical helpers live in ``native_parity``; load them lazily."""
    from . import native_parity as np

    return np


def _lex_rust(src: str):
    return _np()._lex_rust(src)


def _const_strings(code: str, strings: dict):
    return _np()._const_strings(code, strings)


# ---------------------------------------------------------------------------
# Rust seam class parsing
# ---------------------------------------------------------------------------


class SeamParseError(ValueError):
    """A member table whose class, member or implementation cannot be read."""


@dataclass(frozen=True)
class SeamKind:
    """What one ``MemberFn`` publishes: a callable or a value, and where."""

    kind: str
    static: bool
    get: "bool | None" = None
    set: "bool | None" = None


# Every MemberFn variant and its public constructor, in one table.  A new
# variant is added here with its dispatch shape instead of silently dropping
# every member that uses it out of the parity report.
_SEAM_SHAPES: dict[str, SeamKind] = {
    # Variants of the Rust enum.
    "Value": SeamKind("property", True),
    "Static": SeamKind("method", True),
    "Receiver": SeamKind("method", False),
    "Instance": SeamKind("method", False),
    "Refused": SeamKind("method", False),
    "Both": SeamKind("method", True),
    "ObjectInstance": SeamKind("method", False),
    "HiddenInstance": SeamKind("method", False),
    "InstanceProperty": SeamKind("property", False),
    "ClassProperty": SeamKind("property", True),
    "InstancePropertyWithReceiver": SeamKind("property", False),
    "ReceiverProperty": SeamKind("property", False),
    "ObjectProperty": SeamKind("property", False),
    "Finalizer": SeamKind("method", False),
    # Public constructors of those variants.
    "value": SeamKind("property", True),
    "static_member": SeamKind("method", True),
    "receiver_member": SeamKind("method", False),
    "instance": SeamKind("method", False),
    "refused_instance": SeamKind("method", False),
    "both": SeamKind("method", True),
    "object_member": SeamKind("method", False),
    "object_instance": SeamKind("method", False),
    "hidden_member": SeamKind("method", False),
    "property": SeamKind("property", False),
    "class_property": SeamKind("property", True),
    # A nested class anchored on the class object: a class-side property.
    "nested_class_property": SeamKind("property", True),
    "property_with_receiver": SeamKind("property", False),
    "receiver_property": SeamKind("property", False),
    "object_property": SeamKind("property", False),
    "finalizer": SeamKind("method", False),
    # The compat C-ABI adapters wrap one of the constructors above.
    "method": SeamKind("method", False),
    "getter": SeamKind("property", False, True, False),
}
_SEAM_VARIANT_NAMES = frozenset(
    {
        "Value",
        "Static",
        "Receiver",
        "Instance",
        "Refused",
        "Both",
        "ObjectInstance",
        "HiddenInstance",
        "InstanceProperty",
        "ClassProperty",
        "InstancePropertyWithReceiver",
        "ReceiverProperty",
        "ObjectProperty",
        "Finalizer",
    }
)
_SEAM_CALL_RE = re.compile(
    r"\b(?:(?P<prefix>[A-Za-z_]\w*)\s*::\s*)*(?P<name>[A-Za-z_]\w*)"
    r"\s*(?:::\s*<[^>]*>)?\s*(?P<bracket>[({])"
)
_SEAM_BARE_RE = re.compile(r"\bMemberFn\s*::\s*([A-Za-z_]\w*)\b")


def _trim_span(code: str, span: tuple[int, int]) -> tuple[int, int]:
    start, end = span
    while start < end and code[start].isspace():
        start += 1
    while end > start and code[end - 1].isspace():
        end -= 1
    return start, end


def _split_arg_spans(src: str, open_paren: int) -> list[tuple[int, int]]:
    """Top-level argument spans of a call whose ``(`` is at ``open_paren``."""
    depth = 0
    pipes = 0
    spans: list[tuple[int, int]] = []
    start = open_paren + 1
    i = start
    while i < len(src):
        c = src[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if c == ")" and depth == 0 and pipes == 0:
                if i > start and not src[start:i].strip():
                    return spans
                spans.append((start, i))
                return spans
            depth -= 1
        elif c == "|" and depth == 0:
            if src[i : i + 2] == "||":
                i += 2
                continue
            pipes = 1 - pipes
        elif c == "," and depth == 0 and pipes == 0:
            spans.append((start, i))
            start = i + 1
        i += 1
    raise SeamParseError(f"unterminated argument list at offset {open_paren}")


def _match_group(src: str, open_pos: int, opening: str, closing: str) -> int:
    """Index just past the ``closing`` matching ``opening`` at ``open_pos``."""
    depth = 0
    for i in range(open_pos, len(src)):
        if src[i] == opening:
            depth += 1
        elif src[i] == closing:
            depth -= 1
            if depth == 0:
                return i + 1
    raise SeamParseError(f"unclosed {opening!r} at offset {open_pos}")


def _statement_end(code: str, start: int) -> int:
    """End of the statement whose body starts at ``start``."""
    depth = 0
    i = start
    while i < len(code):
        c = code[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if c == "}" and depth == 0:
                return i
            depth -= 1
        elif c == ";" and depth == 0:
            return i
        i += 1
    return len(code)


def _find_fn_body(
    code: str, fn: str, start: int = 0, end: "int | None" = None
) -> "tuple[int, int] | None":
    """Body span of ``fn name(..) { .. }`` inside ``[start, end)``."""
    limit = len(code) if end is None else end
    m = re.search(
        r"\bfn\s+" + re.escape(fn) + r"(?:<[^>]*>)?\s*\(", code[start:limit]
    )
    if not m:
        return None
    open_pos = code.find("{", start + m.end())
    if open_pos == -1 or open_pos >= limit:
        return None
    return open_pos, min(_match_group(code, open_pos, "{", "}"), limit)


def _setter_denies_write(
    code: str, value: str, at: int, depth: int = 0
) -> bool:
    """Whether a setter expression only raises, so the write stays denied."""
    value = value.strip()
    if not value or depth > 4:
        return False
    if re.match(r"(?:move\s+)?\|", value) or value.startswith("{"):
        return bool(re.search(r"\bErr\s*\(", value)) and not re.search(
            r"\bOk\s*\(", value
        )
    wrapper = re.fullmatch(r"(?:Rc::new|Some)\s*\((.*)\)", value, re.S)
    if wrapper:
        return _setter_denies_write(code, wrapper.group(1), at, depth + 1)
    if re.fullmatch(r"[A-Za-z_]\w*", value):
        rhs = _seam_declaration_rhs(code, "let", value, at)
        if rhs is not None:
            return _setter_denies_write(
                code, code[rhs[0] : rhs[1]], at, depth + 1
            )
        body = _find_fn_body(code, value)
        if body is not None:
            return _setter_denies_write(
                code, code[body[0] : body[1]], at, depth + 1
            )
    return False


def _struct_field_setter(code: str, start: int, end: int) -> "bool | None":
    """Whether a property struct literal has a setter."""
    m = re.search(r"\bset\s*:\s*", code[start:end])
    if not m:
        return None
    after = start + m.end()
    if re.match(r"None\b", code[after:end]):
        return False
    some = re.match(r"Some\s*\(", code[after:end])
    if some:
        open_pos = after + some.end() - 1
        close = _match_group(code, open_pos, "(", ")")
        if _setter_denies_write(code, code[open_pos + 1 : close - 1], start):
            return False
        return True
    return None


def _call_setter(
    code: str, args: list[tuple[int, int]], at: int = 0
) -> "bool | None":
    """Whether a property constructor's second argument installs a setter."""
    if len(args) < 2:
        return None
    value = code[args[1][0] : args[1][1]].strip()
    if re.match(r"None\b", value):
        return False
    if re.match(r"Some\b", value):
        # A setter that only raises denies the write the same way a property
        # with no setter does, so it does not publish a writable accessor.
        return not _setter_denies_write(code, value, at)
    return None


def _seam_kind(name: str, code: str, start: int, end: int) -> SeamKind:
    """One constructor's dispatch shape, with the setter it installs."""
    kind = _SEAM_SHAPES.get(name)
    if kind is None:
        raise SeamParseError(f"unknown MemberFn constructor {name!r}")
    if kind.kind != "property":
        return kind
    setter = (
        _struct_field_setter(code, start, end)
        if name in (
            "InstanceProperty",
            "ClassProperty",
            "InstancePropertyWithReceiver",
            "ReceiverProperty",
        )
        else _call_setter(code, _split_arg_spans(code, start), start)
    )
    return SeamKind(kind.kind, kind.static, True, setter)


def _seam_kinds_in_region(code: str, start: int, end: int) -> set[SeamKind]:
    """Constructors used by one helper body or branch expression."""
    kinds: set[SeamKind] = set()
    region = code[start:end]
    for m in _SEAM_CALL_RE.finditer(region):
        name = m.group("name")
        if name in _SEAM_SHAPES:
            call_start = start + m.start("bracket")
            close = (
                _match_group(code, call_start, "(", ")")
                if m.group("bracket") == "("
                else _match_group(code, call_start, "{", "}")
            )
            kinds.add(_seam_kind(name, code, call_start, min(close, end)))
        elif m.group("prefix") in ("seam", "native_seam", "MemberFn") and name[:1].isupper():
            raise SeamParseError(f"unknown MemberFn variant {name!r}")
    for m in _SEAM_BARE_RE.finditer(region):
        if m.group(1) not in _SEAM_VARIANT_NAMES:
            raise SeamParseError(f"unknown MemberFn variant {m.group(1)!r}")
    return kinds


def check_seam_variants(code: str) -> None:
    """Fail when the Rust ``MemberFn`` enum has a variant the table lacks."""
    m = re.search(r"\benum\s+MemberFn\s*\{", code)
    if not m:
        raise SeamParseError("no MemberFn enum found to verify the variant table")
    open_pos = code.index("{", m.start())
    close = _match_group(code, open_pos, "{", "}")
    variants = set()
    for part in re.split(r"[,|\n]", code[open_pos:close]):
        variant = re.match(r"\s*([A-Za-z_]\w*)\s*(?:\{|$|\(|\})", part)
        if variant:
            variants.add(variant.group(1))
    unknown = sorted(variants - _SEAM_VARIANT_NAMES)
    if unknown:
        raise SeamParseError(
            "MemberFn variant(s) absent from the parity constructor table: "
            + ", ".join(unknown)
        )


def _seam_helper_kinds(code: str, fn: str, stack: frozenset[str]) -> set[SeamKind]:
    """Constructor shapes a helper returning ``MemberFn`` installs."""
    if fn in stack:
        raise SeamParseError(f"recursive MemberFn helper {fn!r}")
    body = _find_fn_body(code, fn)
    if body is None:
        raise SeamParseError(f"no MemberFn helper fn {fn!r}")
    kinds = _seam_kinds_in_region(code, body[0], body[1])
    if not kinds:
        for m in _SEAM_CALL_RE.finditer(code[body[0] : body[1]]):
            if m.group("name") == fn:
                continue
            try:
                kinds |= _seam_helper_kinds(code, m.group("name"), stack | {fn})
            except SeamParseError:
                continue
    if not kinds:
        raise SeamParseError(f"fn {fn!r} installs no known MemberFn")
    return kinds


def _seam_macro_kinds(
    code: str, macro_name: str, call_start: int
) -> set[SeamKind]:
    """MemberFn kinds a macro invocation installs.

    The macro definition is read for the constructor it expands to; the
    invocation supplies the arguments, so a property whose setter argument is
    a macro parameter is resolved at the call site.
    """
    definition = re.search(
        r"\bmacro_rules!\s+" + re.escape(macro_name) + r"\s*\{", code
    )
    if definition is None:
        raise SeamParseError(f"no macro_rules! definition for {macro_name!r}")
    body_open = code.index("{", definition.start())
    body_end = _match_group(code, body_open, "{", "}")
    pattern = re.search(r"\(([^)]*)\)\s*=>\s*\{", code[body_open:body_end])
    params = (
        re.findall(r"\$([A-Za-z_]\w*)\s*:", pattern.group(1))
        if pattern is not None
        else []
    )
    args = _split_arg_spans(code, call_start)
    substitutes = {
        "$" + param: code[args[index][0] : args[index][1]].strip()
        for index, param in enumerate(params)
        if index < len(args)
    }

    def setter(call_args: list[tuple[int, int]]) -> "bool | None":
        if len(call_args) < 2:
            return None
        value = code[call_args[1][0] : call_args[1][1]].strip()
        nested = re.match(r"Some\s*\(\s*(\$[A-Za-z_]\w*)", value)
        if nested and nested.group(1) in substitutes:
            supplied = substitutes[nested.group(1)]
            if re.match(r"Some\b", supplied):
                return True
            if re.match(r"None\b", supplied):
                return False
            return None
        bare = re.fullmatch(r"\$[A-Za-z_]\w*", value)
        if bare and value in substitutes:
            supplied = substitutes[value]
            if re.match(r"Some\b", supplied):
                return True
            if re.match(r"None\b", supplied):
                return False
        return _call_setter(code, call_args, call_at)

    kinds: set[SeamKind] = set()
    for m in _SEAM_CALL_RE.finditer(code, body_open, body_end):
        name = m.group("name")
        if name not in _SEAM_SHAPES:
            continue
        call_at = m.start("bracket")
        if m.group("bracket") != "(":
            continue
        call_args = _split_arg_spans(code, call_at)
        kind = _SEAM_SHAPES[name]
        if kind.kind == "property":
            kinds.add(
                SeamKind(kind.kind, kind.static, True, setter(call_args))
            )
        else:
            kinds.add(kind)
    if not kinds:
        raise SeamParseError(
            f"cannot resolve MemberFn constructor in macro {macro_name!r}"
        )
    return kinds


def _seam_member_function(
    code: str, span: tuple[int, int], stack: frozenset[str] = frozenset()
) -> set[SeamKind]:
    """The dispatch shape of one member table value."""
    start, end = _trim_span(code, span)
    expr = code[start:end]
    head = re.match(r"\s*(?:(?:[A-Za-z_]\w*)\s*::\s*)*([A-Za-z_]\w*)", expr)
    if head and head.group(1) in _SEAM_SHAPES:
        name = head.group(1)
        bracket = start + head.end()
        if code[bracket : bracket + 3] == "::<" and bracket + 2 < end:
            depth = 0
            while bracket < end:
                if code[bracket] == "<":
                    depth += 1
                elif code[bracket] == ">":
                    depth -= 1
                    if depth == 0:
                        bracket += 1
                        break
                bracket += 1
        while bracket < end and code[bracket].isspace():
            bracket += 1
        if bracket < end and code[bracket] in "({":
            close = (
                _match_group(code, bracket, "(", ")")
                if code[bracket] == "("
                else _match_group(code, bracket, "{", "}")
            )
            return {_seam_kind(name, code, bracket, min(close, end))}
        if name in _SEAM_VARIANT_NAMES:
            return {_SEAM_SHAPES[name]}
        raise SeamParseError(f"constructor {name!r} has no arguments")
    macro_call = re.match(r"([A-Za-z_]\w*)\s*!\s*\(", expr)
    if macro_call:
        macro_at = start + expr.index("(", macro_call.end() - 1)
        return _seam_macro_kinds(code, macro_call.group(1), macro_at)
    if re.fullmatch(r"[A-Za-z_]\w*", expr):
        if head is None:
            raise SeamParseError(f"unreadable MemberFn expression {expr!r}")
        try:
            candidates = _seam_for_function_names(code, expr, start)
        except SeamParseError:
            candidates = []
        if candidates:
            kinds: set[SeamKind] = set()
            for candidate in candidates:
                kinds |= _seam_helper_kinds(code, candidate, stack)
            return kinds
        local = _seam_declaration_rhs(code, "let", expr, start)
        if local is not None:
            return _seam_member_function(code, local, stack)
        return _seam_helper_kinds(code, expr, stack)
    if re.match(r"[A-Za-z_]\w*\s*(?:::<[^>]*>)?\s*\(", expr):
        if head is None:
            raise SeamParseError(f"unreadable MemberFn expression {expr!r}")
        callee = head.group(1)
        cursor = start + head.end()
        if code[cursor : cursor + 3] == "::<" and cursor + 2 < end:
            depth = 0
            while cursor < end:
                if code[cursor] == "<":
                    depth += 1
                elif code[cursor] == ">":
                    depth -= 1
                    if depth == 0:
                        cursor += 1
                        break
                cursor += 1
        try:
            candidates = _seam_for_function_names(code, callee, start)
        except SeamParseError:
            candidates = []
        if candidates:
            kinds: set[SeamKind] = set()
            for candidate in candidates:
                kinds |= _seam_helper_kinds(code, candidate, stack)
            return kinds
        local = _seam_declaration_rhs(code, "let", callee, start)
        if local is not None:
            return _seam_member_function(code, local, stack)
        return _seam_helper_kinds(code, callee, stack)
    kinds = _seam_kinds_in_region(code, start, end)
    if kinds:
        return kinds
    raise SeamParseError(
        f"unrecognised MemberFn expression at offset {start}: {expr[:80]!r}"
    )


def _seam_declaration_rhs(
    code: str, keyword: str, name: str, limit: int
) -> "tuple[int, int] | None":
    """Value span of the last ``let/const NAME .. = ...;`` before ``limit``."""
    pattern = (
        r"\b"
        + keyword
        + r"\s+(?:mut\s+)?"
        + re.escape(name)
        + r"\b[^=]*?=\s*"
    )
    found: "tuple[int, int] | None" = None
    for m in re.finditer(pattern, code[:limit]):
        found = (m.end(), min(_statement_end(code, m.end()), limit))
    return found


def _seam_literal_names(
    code: str, strings: dict[int, tuple[int, str, int]], start: int, end: int
) -> list[str]:
    """String literals in an array or record declaration, in source order."""
    return [content for off, (_e, content, _q) in strings.items() if start <= off < end]


def _seam_enum_bodies(
    code: str, enum_name: str
) -> "tuple[tuple[int, int], tuple[int, int]]":
    enum = re.search(r"\benum\s+" + re.escape(enum_name) + r"\s*\{", code)
    if not enum:
        raise SeamParseError(f"no enum {enum_name!r} for the member table")
    enum_open = code.index("{", enum.start())
    enum_body = (enum_open, _match_group(code, enum_open, "{", "}"))
    impl = re.search(r"\bimpl\s+" + re.escape(enum_name) + r"\s*\{", code)
    if not impl:
        raise SeamParseError(f"no impl {enum_name!r} for the member table")
    impl_open = code.index("{", impl.start())
    impl_body = (impl_open, _match_group(code, impl_open, "{", "}"))
    return enum_body, impl_body


def _seam_enum_names(
    code: str, strings: dict[int, tuple[int, str, int]], enum_name: str
) -> list[str]:
    """Published member names of an enum-driven table, in declaration order."""
    enum_body, impl_body = _seam_enum_bodies(code, enum_name)
    all_rhs = _seam_declaration_rhs(code, "const", "ALL", impl_body[1])
    variants: list[str] = []
    if all_rhs and impl_body[0] <= all_rhs[0] < impl_body[1]:
        variants = re.findall(
            r"(?:Self|\w+)::([A-Za-z_]\w*)", code[all_rhs[0] : all_rhs[1]]
        )
    if not variants:
        variants = re.findall(
            r"(?m)^\s*([A-Za-z_]\w*)\s*(?:\{|$|,)",
            code[enum_body[0] : enum_body[1]],
        )
    name_fn = _find_fn_body(code, "name", impl_body[0], impl_body[1])
    if name_fn is None:
        raise SeamParseError(f"enum {enum_name!r} has no name() to read")
    body = code[name_fn[0] : name_fn[1]]
    mapping: dict[str, str] = {}
    for arm in re.finditer(
        r"(?:Self|" + re.escape(enum_name) + r")::([A-Za-z_]\w*)\s*=>\s*", body
    ):
        after = name_fn[0] + arm.start()
        arm_end = code.find(",", name_fn[0] + arm.end(), name_fn[1])
        arm_end = name_fn[1] if arm_end == -1 else arm_end
        lit = next(
            (
                content
                for off, (_e, content, _q) in strings.items()
                if after <= off < arm_end
            ),
            None,
        )
        if lit is not None:
            mapping[arm.group(1)] = lit
    if not mapping and "CLASS_MEMBERS" in body:
        rhs = _seam_declaration_rhs(code, "const", "CLASS_MEMBERS", len(code))
        if rhs is None:
            raise SeamParseError(f"no CLASS_MEMBERS table for {enum_name!r}")
        open_pos = code.find("[", rhs[0])
        close = _match_group(code, open_pos, "[", "]")
        for record in re.finditer(r"\{", code[open_pos:close]):
            rec_start = open_pos + record.start()
            rec_end = open_pos + _match_group(code, rec_start, "{", "}")
            text = code[rec_start:rec_end]
            names = _seam_literal_names(code, strings, rec_start, rec_end)
            member = re.search(r"\bmember\s*:\s*\w+::([A-Za-z_]\w*)", text)
            if member and names:
                mapping[member.group(1)] = names[0]
    unknown = [variant for variant in variants if variant not in mapping]
    if unknown:
        raise SeamParseError(
            f"enum {enum_name!r} member(s) with no readable name: {unknown}"
        )
    return [mapping[variant] for variant in variants]


def _seam_filter_names(
    code: str, enum_name: str, names: list[str], predicate: str
) -> list[str]:
    """Apply a simple ``.filter(|m| m.predicate())`` to an enum's names."""
    _enum_body, impl_body = _seam_enum_bodies(code, enum_name)
    body = _find_fn_body(code, predicate, impl_body[0], impl_body[1])
    if body is None:
        raise SeamParseError(f"no filter predicate fn {predicate!r}")
    text = code[body[0] : body[1]]
    direct = re.search(r"matches!\s*\(\s*self\s*,\s*([^)]*)\)", text)
    if direct:
        keep = set(re.findall(r"(?:Self|\w+)::([A-Za-z_]\w*)", direct.group(1)))
        return [name for name in names if name in keep]
    delegated = re.search(
        r"self\s*\.\s*([A-Za-z_]\w*)\s*\(\s*\)\s*\.\s*is_none", text
    )
    if delegated:
        source = _find_fn_body(code, delegated.group(1), impl_body[0], impl_body[1])
        if source is None:
            raise SeamParseError(f"no predicate source fn {delegated.group(1)!r}")
        arms = re.finditer(
            r"(?:Self|\w+)::([A-Za-z_]\w*)\s*=>\s*(Some|None)\b",
            code[source[0] : source[1]],
        )
        keep = {variant for variant, value in arms if value == "None"}
        all_span = _seam_declaration_rhs(code, "const", "ALL", impl_body[1])
        variants = (
            re.findall(r"(?:Self|\w+)::([A-Za-z_]\w*)", code[all_span[0] : all_span[1]])
            if all_span
            else []
        )
        if not variants or not keep:
            raise SeamParseError(f"cannot evaluate filter predicate {predicate!r}")
        return [name for name, variant in zip(names, variants) if variant in keep]
    raise SeamParseError(f"unsupported filter predicate fn {predicate!r}")


def _seam_enum_table(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    span: tuple[int, int],
    ctx: dict[str, list[str]],
) -> list[tuple[str, set[SeamKind]]]:
    """Entries of a table built from ``Enum::ALL``/``Enum::names()``."""
    start, end = _trim_span(code, span)
    expr = code[start:end]
    enum = re.search(r"\b([A-Za-z_]\w*)\s*::\s*(ALL|all|names)\b", expr)
    if not enum:
        raise SeamParseError(f"unrecognised generated member table: {expr[:80]!r}")
    enum_name = enum.group(1)
    names = _seam_enum_names(code, strings, enum_name)
    closure = re.search(r"\.map\s*\(\s*\|\s*&?\s*([A-Za-z_]\w*)", expr)
    local = dict(ctx)
    if closure:
        local[closure.group(1)] = names
    filter_fn = re.search(
        r"\.filter\s*\(\s*\|\s*([A-Za-z_]\w*)\s*\|\s*\1\s*\.\s*"
        r"([A-Za-z_]\w*)\s*\(\s*\)",
        expr,
    )
    if filter_fn:
        names = _seam_filter_names(code, enum_name, names, filter_fn.group(2))
    map_pos = expr.find(".map(")
    if map_pos == -1:
        raise SeamParseError(f"enum member table has no map(): {expr[:80]!r}")
    map_open = start + expr.find("(", map_pos)
    map_close = _match_group(code, map_open, "(", ")")
    entries: list[tuple[str, set[SeamKind]]] = []
    i = map_open + 1
    while i < min(map_close, end):
        if code[i] == "(":
            pair_end = _match_group(code, i, "(", ")")
            args = _split_arg_spans(code, i)
            if len(args) == 2:
                for name in _seam_name_expr(code, strings, args[0], local, i):
                    if name in names or closure is None:
                        entries.append((name, _seam_member_function(code, args[1])))
            i = pair_end
        elif code[i] in "[{":
            i += 1
        else:
            i += 1
    if not entries:
        raise SeamParseError(f"no member pairs in enum table at offset {start}")
    return entries


def _seam_string_array(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    name: str,
    limit: int,
) -> list[str]:
    """String names held by a const array or a local array of pairs."""
    for keyword in ("const", "let"):
        rhs = _seam_declaration_rhs(code, keyword, name, limit)
        if rhs is None:
            continue
        open_pos = code.find("[", rhs[0])
        if open_pos == -1 or open_pos >= rhs[1]:
            continue
        # The array is the value itself, not a bracket inside a call or an
        # index expression: ``let name = value_as_string(&arguments[0])``
        # declares no name array.
        if not re.fullmatch(r"[\s&]*(?:vec\s*!\s*)?", code[rhs[0] : open_pos]):
            continue
        close = _match_group(code, open_pos, "[", "]")
        return _seam_literal_names(code, strings, open_pos, min(close, rhs[1]))
    raise SeamParseError(f"no string array {name!r} in scope")


def _seam_for_names(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    ctx: dict[str, list[str]],
    name: str,
    pos: int,
) -> list[str]:
    """Values a ``for`` pattern binds to ``name`` at ``pos``."""
    candidates: list[tuple[int, list[str]]] = []
    for m in re.finditer(
        r"\bfor\s*&?\s*(?:\(([^)]*)\)|([A-Za-z_]\w*))\s+in\s+", code[:pos]
    ):
        pattern = m.group(1) if m.group(1) is not None else m.group(2)
        ids = [part.strip().lstrip("&").strip() for part in pattern.split(",")]
        if name not in ids:
            continue
        brace = code.find("{", m.end())
        if brace == -1 or brace >= pos:
            continue
        close = _match_group(code, brace, "{", "}")
        if not brace < pos < close:
            continue
        raw_iterable = code[m.end() : brace].strip()
        indexed = ".enumerate()" in raw_iterable
        iterable = re.sub(r"\.(?:iter|enumerate|copied)\s*\(\s*\)\s*", "", raw_iterable)
        iter_start = m.end() + code[m.end() : brace].find(iterable)
        values = _seam_name_expr(
            code, strings, (iter_start, iter_start + len(iterable)), ctx, pos
        )
        if indexed and ids.index(name) == 0 and len(values) > 1:
            continue
        candidates.append((m.start(), values))
    if not candidates:
        raise SeamParseError(f"no enclosing for-loop binds {name!r}")
    return max(candidates, key=lambda item: item[0])[1]


def _seam_parameter_name_values(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    var: str,
    pos: int,
) -> list[str]:
    """String arguments a function parameter receives at its call sites."""
    owner = _seam_enclosing_function(code, pos)
    if owner is None or var not in owner[1]:
        return []
    index = owner[1].index(var)
    values: list[str] = []
    for call in re.finditer(r"\b" + re.escape(owner[0]) + r"\s*\(", code):
        if code[max(0, call.start() - 3) : call.start()] == "fn ":
            continue
        args = _split_arg_spans(code, code.index("(", call.start()))
        if index >= len(args):
            continue
        names = _seam_name_expr(
            code, strings, args[index], {}, call.start()
        )
        values.extend(names)
    return values


def _seam_for_function_names(
    code: str,
    var: str,
    pos: int,
) -> list[str]:
    """Functions a ``for`` pattern binds to ``var`` at ``pos``.

    A registration loop can carry the ``MemberFn`` builder as data, e.g.
    ``for (name, make_member) in [("x", inert_member), ...]``.  The callee at
    each call site is then one of the functions named in that array.
    """
    for m in re.finditer(
        r"\bfor\s*&?\s*(?:\(([^)]*)\)|([A-Za-z_]\w*))\s+in\s+", code[:pos]
    ):
        pattern = m.group(1) if m.group(1) is not None else m.group(2)
        ids = [part.strip().lstrip("&").strip() for part in pattern.split(",")]
        if var not in ids:
            continue
        brace = code.find("{", m.end())
        if brace == -1 or brace >= pos:
            continue
        if not brace < pos < _match_group(code, brace, "{", "}"):
            continue
        iterable = code[m.end() : brace].strip()
        helper = re.match(r"([A-Za-z_]\w*)\s*\(", iterable)
        if helper and _find_fn_body(code, helper.group(1)) is not None:
            return [helper.group(1)]
        open_pos = m.end() + iterable.find("[")
        if open_pos < m.end() or open_pos >= brace:
            continue
        close = _match_group(code, open_pos, "[", "]")
        functions: list[str] = []
        i = open_pos + 1
        while i < close:
            if code[i] == "(":
                args = _split_arg_spans(code, i)
                if ids.index(var) < len(args):
                    chosen = code[args[ids.index(var)][0] : args[ids.index(var)][1]]
                    fn = re.search(r"\b([A-Za-z_]\w*)\b", chosen)
                    if fn and fn.group(1) not in ("as", "fn", "move"):
                        functions.append(fn.group(1))
                i = _match_group(code, i, "(", ")")
            else:
                i += 1
        if functions:
            return functions
    raise SeamParseError(f"no enclosing for-loop binds helper {var!r}")


def _seam_name_expr(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    span: tuple[int, int],
    ctx: dict[str, list[str]],
    pos: int = 0,
) -> list[str]:
    """Names a member-name expression can resolve to (usually one)."""
    # Literals are blanked in `code`; find them before trimming the span,
    # which would erase a span holding only a string.
    literals = [
        content
        for off, (_e, content, _q) in strings.items()
        if span[0] <= off < span[1]
    ]
    if literals:
        return literals
    start, end = _trim_span(code, span)
    expr = code[start:end]
    method = re.fullmatch(r"([A-Za-z_]\w*)\s*\.\s*name\s*\(\s*\)", expr)
    if method:
        bound = ctx.get(method.group(1))
        if bound is None:
            raise SeamParseError(f"unbound member variable {method.group(1)!r}")
        return bound
    enum = re.fullmatch(r"([A-Za-z_]\w*)\s*::\s*(ALL|all|names)\b", expr)
    if enum:
        return _seam_enum_names(code, strings, enum.group(1))
    if re.fullmatch(r"[A-Za-z_]\w*", expr):
        if expr in ctx:
            return ctx[expr]
        try:
            return _seam_string_array(code, strings, expr, pos or end)
        except SeamParseError:
            pass
        try:
            return _seam_for_names(code, strings, ctx, expr, pos or end)
        except SeamParseError:
            return _seam_parameter_name_values(
                code, strings, expr, pos or end
            ) or _seam_parameter_class_names(
                code, strings, expr, pos or end
            )
    raise SeamParseError(f"unrecognised member name expression {expr[:80]!r}")


def _seam_pairs(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    ctx: dict[str, list[str]],
    span: tuple[int, int],
    pos: int,
) -> list[tuple[str, set[SeamKind]]]:
    """Entries of a ``[(name, function), ...]`` literal or push list."""
    start, end = _trim_span(code, span)
    entries: list[tuple[str, set[SeamKind]]] = []
    i = start
    while i < end:
        if code[i] == "(":
            pair_end = _match_group(code, i, "(", ")")
            args = _split_arg_spans(code, i)
            if len(args) == 2:
                for name in _seam_name_expr(code, strings, args[0], ctx, pos):
                    entries.append((name, _seam_member_function(code, args[1])))
            i = pair_end
        elif code[i] in "[{":
            i = _match_group(code, i, code[i], "]" if code[i] == "[" else "}")
        else:
            i += 1
    return entries


def _seam_bindings(
    code: str, strings: dict[int, tuple[int, str, int]], start: int, end: int
) -> dict[str, list[str]]:
    """Enum members bound by ``for .. in Enum::ALL`` loops in a scope."""
    ctx: dict[str, list[str]] = {}
    for m in re.finditer(
        r"\bfor\s+(?:&\s*)?([A-Za-z_]\w*)\s+in\s+([A-Za-z_]\w*)::ALL",
        code[start:end],
    ):
        ctx[m.group(1)] = _seam_enum_names(code, strings, m.group(2))
    return ctx


def _seam_excluded_if_ranges(
    code: str,
    conditions: "dict[str, bool] | None",
    start: int,
    end: int,
) -> list[tuple[int, int]]:
    """Bodies of ``if FLAG { ... }`` blocks this class does not take.

    A factory can build one table for several classes, with the condition
    named by a boolean parameter.  The caller supplies the parameter values
    read at the class's construction site; an unknown parameter is reported
    instead of being counted for every class.
    """
    if not conditions:
        return []
    excluded: list[tuple[int, int]] = []
    for m in re.finditer(
        r"\bif\s+([A-Za-z_]\w*)\s*(!=|==)\s*\"([^\"]+)\"\s*\{", code[start:end]
    ):
        param, op, literal = m.groups()
        if param not in conditions:
            raise SeamParseError(
                f"cannot resolve table condition {param!r} at offset {start + m.start()}"
            )
        brace = code.find("{", start + m.end() - 1)
        if brace == -1 or brace >= end:
            continue
        equal = conditions[param] == literal
        wanted = not equal if op == "!=" else equal
        if not wanted:
            excluded.append((brace, _match_group(code, brace, "{", "}")))
    for m in re.finditer(r"\bif\s*(!?)\s*([A-Za-z_]\w*)\s*\{", code[start:end]):
        negated, param = m.group(1), m.group(2)
        if param not in conditions:
            raise SeamParseError(
                f"cannot resolve table condition {param!r} at offset {start + m.start()}"
            )
        brace = code.find("{", start + m.end() - 1)
        if brace == -1 or brace >= end:
            continue
        wanted = not conditions[param] if negated else conditions[param]
        if not wanted:
            excluded.append((brace, _match_group(code, brace, "{", "}")))
    return excluded


def _seam_table_variable(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    var: str,
    limit: int,
    depth: int = 0,
    conditions: "dict[str, bool] | None" = None,
    path: "Path | None" = None,
) -> list[tuple[str, set[SeamKind]]]:
    """Entries of a named table: a literal, or pushes into an empty vec.

    ``conditions`` are the boolean factory parameters read at one class's
    construction site; members inside a block whose flag is false are not
    installed on that class.  ``path`` names the source in an error, so a
    table shape this reader cannot follow points at the file that has it.
    """
    rhs = _seam_declaration_rhs(code, "let", var, limit)
    if rhs is None:
        rhs = _seam_declaration_rhs(code, "const", var, limit)
    if rhs is None:
        raise SeamParseError(f"no declaration for member table {var!r}")
    excluded = _seam_excluded_if_ranges(code, conditions, rhs[1], limit)

    def excluded_at(pos: int) -> bool:
        return any(start <= pos < end for start, end in excluded)

    value_ctx: dict[str, list[str]] = {
        param: [value]
        for param, value in (conditions or {}).items()
        if isinstance(value, str)
    }

    entries: list[tuple[str, set[SeamKind]]] = []
    macro_ranges: list[tuple[int, int]] = []
    for macro in re.finditer(r"\bmacro_rules!\s+[A-Za-z_]\w*\s*\{", code):
        open_brace = code.index("{", macro.start())
        macro_ranges.append((open_brace, _match_group(code, open_brace, "{", "}")))
    helper_ranges: list[tuple[int, int]] = []
    for fm in re.finditer(
        r"\bfor\s*\([^)]*\)\s+in\s+([A-Za-z_]\w*)\s*\(", code[rhs[1] : limit]
    ):
        helper = fm.group(1)
        body = _find_fn_body(code, helper)
        if body is None:
            continue
        brace = code.find("{", rhs[1] + fm.end())
        if brace == -1:
            continue
        helper_ranges.append((brace, _match_group(code, brace, "{", "}")))
        if excluded_at(rhs[1] + fm.start()):
            continue
        entries.extend(
            _seam_table_variable(
                code, strings, "table", body[1], depth + 1, conditions, path
            )
        )
    open_pos = code.find("[", rhs[0])
    if open_pos != -1 and open_pos < rhs[1]:
        close = _match_group(code, open_pos, "[", "]")
        entries = _seam_pairs(
            code, strings, {}, (open_pos + 1, min(close, rhs[1]) - 1), rhs[0]
        )
    elif re.search(r"::\s*(?:ALL|all|names)\b", code[rhs[0] : rhs[1]]):
        entries = _seam_enum_table(code, strings, rhs, {})
    elif re.fullmatch(
        r"\s*([a-z_]\w*(?:::[a-z_]\w*)*)\s*\(\s*\)\s*", code[rhs[0] : rhs[1]]
    ):
        helper = code[rhs[0] : rhs[1]].strip()[:-2].strip().split("::")[-1]
        body = _find_fn_body(code, helper)
        if body is None:
            raise SeamParseError(
                f"unrecognised member table value for {var!r}: {helper!r}"
            )
        start = body[0]
        vector = re.search(r"\bvec!\s*\[", code[start : body[1]])
        if vector is None:
            entries = _seam_table_variable(
                code, strings, "table", start, depth + 1, conditions, path
            )
        else:
            open_b = start + vector.end() - 1
            close_b = _match_group(code, open_b, "[", "]")
            entries = _seam_pairs(
                code, strings, {}, (open_b + 1, close_b - 1), start
            )
    elif "Vec::new()" not in code[rhs[0] : rhs[1]]:
        raise SeamParseError(f"unrecognised member table value for {var!r}")
    for m in re.finditer(
        r"\b" + re.escape(var) + r"\.push\s*\(", code[rhs[1] : limit]
    ):
        at = rhs[1] + m.start()
        if excluded_at(at):
            continue
        if any(start <= at < end for start, end in macro_ranges + helper_ranges):
            continue
        args = _split_arg_spans(code, rhs[1] + m.end() - 1)
        if not args:
            raise SeamParseError(f"empty push into member table {var!r}")
        binding = _seam_bindings(code, strings, rhs[0], at)
        entries.extend(_seam_pairs(code, strings, binding | value_ctx, args[0], at))
    for m in re.finditer(
        r"\b" + re.escape(var) + r"\.extend\s*\(\s*\[", code[rhs[1] : limit]
    ):
        at = rhs[1] + m.start()
        if excluded_at(at):
            continue
        bracket = code.index("[", rhs[1] + m.end() - 1)
        close = _match_group(code, bracket, "[", "]")
        entries.extend(
            _seam_pairs(code, strings, value_ctx, (bracket + 1, close - 1), at)
        )
    # A macro can be the only writer of a table: its body pushes a tuple
    # whose name is a macro parameter, and each invocation supplies the name.
    for macro in re.finditer(r"\bmacro_rules!\s+([A-Za-z_]\w*)\s*\{", code):
        body_open = code.index("{", macro.start())
        body_end = _match_group(code, body_open, "{", "}")
        push = re.search(
            r"\b" + re.escape(var) + r"\.push\s*\(\s*\(\s*\$([A-Za-z_]\w*)",
            code[body_open:body_end],
        )
        if push is None:
            continue
        push_open = code.find("(", body_open + push.start())
        pair_open = code.find("(", push_open + 1)
        args = _split_arg_spans(code, pair_open)
        if len(args) != 2:
            continue
        kinds = _seam_member_function(code, args[1])
        for call in re.finditer(r"\b" + re.escape(macro.group(1)) + r"\s*!\s*\(", code):
            if not rhs[1] <= call.start() < limit:
                continue
            if excluded_at(call.start()):
                continue
            invocation = _split_arg_spans(code, code.index("(", call.start()))
            if not invocation:
                continue
            for name in _seam_name_expr(
                code, strings, invocation[0], value_ctx, call.start()
            ):
                entries.append((name, kinds))
    if depth >= 3:
        raise SeamParseError(f"recursive member table helper {var!r}")
    entries.extend(_seam_table_extends(code, strings, var, rhs[1], limit, depth, conditions, path))
    if not entries and not excluded:
        raise SeamParseError(f"no pushes into member table {var!r}")
    return entries


def _seam_table_extends(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    var: str,
    start: int,
    limit: int,
    depth: int,
    conditions: "dict[str, bool] | None",
    path: "Path | None",
) -> list[tuple[str, set[SeamKind]]]:
    """Entries a table takes from ``.extend(<no-arg helper>())`` calls.

    A table helper is a free function with no arguments that answers one
    ``vec![ ... ]``; ``.extend(helper())`` splices that vec into the table.
    A helper called with arguments shapes its table from runtime data this
    reader cannot see, so it is an error: the standard shape is a literal
    ``vec!`` or a no-argument function.
    """
    where = str(path) if path is not None else "<source>"
    entries: list[tuple[str, set[SeamKind]]] = []
    for m in re.finditer(
        r"\b" + re.escape(var) + r"\.extend\s*\(", code[start:limit]
    ):
        open_paren = start + m.end() - 1
        args = _split_arg_spans(code, open_paren)
        if len(args) != 1:
            raise SeamParseError(
                f"{where}: member table {var!r} extends a call with "
                f"{len(args)} arguments; a table helper takes none"
            )
        arg_start, arg_end = _trim_span(code, args[0])
        value = code[arg_start:arg_end]
        call = re.fullmatch(
            r"([A-Za-z_]\w*(?:::[A-Za-z_]\w*)*)\s*\((.*)\)\s*", value, re.S
        )
        if call is None:
            continue
        if call.group(2).strip():
            raise SeamParseError(
                f"{where}: member table {var!r} extends "
                f"{call.group(1)}(..) with arguments; a table helper takes none"
            )
        helper = call.group(1).split("::")[-1]
        body = _find_fn_body(code, helper)
        if body is None:
            raise SeamParseError(
                f"{where}: no table helper fn {helper!r} for member table {var!r}"
            )
        helper_rhs = _seam_declaration_rhs(code, "let", "table", body[1])
        if helper_rhs is not None:
            entries.extend(
                _seam_table_variable(
                    code, strings, "table", body[1], depth + 1, conditions, path
                )
            )
            continue
        vector = re.search(r"\bvec!\s*\[", code[body[0] : body[1]])
        if vector is None:
            raise SeamParseError(
                f"{where}: fn {helper!r} builds no member table for {var!r}"
            )
        open_b = body[0] + vector.end() - 1
        close_b = _match_group(code, open_b, "[", "]")
        entries.extend(
            _seam_pairs(code, strings, {}, (open_b + 1, close_b - 1), body[0])
        )
    return entries


def _module_file(current: Path, module: str) -> "Path | None":
    """Source file for a Rust module path used in a ``use`` statement."""
    parts = module.split("::")
    if parts[0] == "crate":
        base = current.parent
        while not (base / "Cargo.toml").is_file():
            if base.parent == base:
                return None
            base = base.parent
        base = base / "src"
        rest = parts[1:]
    elif parts[0] in ("super", "self"):
        ups = 0
        while ups < len(parts) and parts[ups] == "super":
            ups += 1
        base = current.parent
        for _ in range(max(0, ups - 1)):
            base = base.parent
        rest = parts[ups:]
    else:
        return None
    for segment in rest:
        base = base / segment
    for candidate in (base.with_suffix(".rs"), base / "mod.rs"):
        if candidate.is_file():
            return candidate
    return None


def _imported_class_name(
    code: str, path: Path, alias: str
) -> "str | None":
    """String value of a const imported under ``alias`` from another module."""
    use = re.compile(
        r"\buse\s+([A-Za-z_]\w*(?:::[A-Za-z_]\w*)+)"
        r"(?:::\{([^}]*)\})?[^;]*;"
    )
    for m in use.finditer(code):
        module, names = m.group(1), m.group(2) or ""
        imported = re.search(
            r"\b([A-Za-z_]\w*)\s+as\s+" + re.escape(alias) + r"\b", names
        )
        if imported:
            source = _module_file(path, module)
            if source is None:
                return None
            raw = source.read_text(encoding="utf-8", errors="replace")
            return _const_strings(*_lex_rust(raw)).get(imported.group(1))
        if module.split("::")[-1] == alias:
            source = _module_file(path, "::".join(module.split("::")[:-1]))
            if source is None:
                return None
            raw = source.read_text(encoding="utf-8", errors="replace")
            return _const_strings(*_lex_rust(raw)).get(alias)
    return None


def _seam_enum_variant_name(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    enum_name: str,
    variant: str,
    method: str = "name",
) -> str:
    """The name one enum variant publishes through its ``method()`` match."""
    _enum_body, impl_body = _seam_enum_bodies(code, enum_name)
    name_fn = _find_fn_body(code, method, impl_body[0], impl_body[1])
    if name_fn is None:
        raise SeamParseError(f"enum {enum_name!r} has no {method}() to read")
    body = code[name_fn[0] : name_fn[1]]
    for arm in re.finditer(
        r"(?:Self|" + re.escape(enum_name) + r")::"
        + re.escape(variant)
        + r"\s*=>\s*",
        body,
    ):
        after = name_fn[0] + arm.start()
        arm_end = code.find(",", name_fn[0] + arm.end(), name_fn[1])
        arm_end = name_fn[1] if arm_end == -1 else arm_end
        lit = next(
            (
                content
                for off, (_e, content, _q) in strings.items()
                if after <= off < arm_end
            ),
            None,
        )
        if lit is not None:
            return lit
    raise SeamParseError(
        f"enum {enum_name!r} variant {variant!r} has no readable name"
    )


def _seam_parameter_class_names(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    local: str,
    pos: int,
) -> list[str]:
    """Class names of ``let name = parameter.name()`` at its call sites.

    A family of classes can share one member table and pass the enum variant
    that selects the published name as a function parameter.  The binding and
    every call site are read from the source; no class is named here.
    """
    rhs = _seam_declaration_rhs(code, "let", local, pos)
    if rhs is None:
        return []
    binding = re.fullmatch(
        r"([A-Za-z_]\w*)\s*\.\s*([A-Za-z_]\w*)\s*\(\s*\)",
        code[rhs[0] : rhs[1]].strip(),
    )
    if binding is None:
        return []
    parameter, method = binding.group(1), binding.group(2)
    owner: "tuple[str, list[str]] | None" = None
    for m in re.finditer(
        r"\bfn\s+([A-Za-z_]\w*)(?:<[^>]*>)?\s*\(([^)]*)\)[^{;]*\{",
        code[:pos],
    ):
        brace = code.index("{", m.start())
        if brace <= pos < _match_group(code, brace, "{", "}"):
            params = [
                part.split(":", 1)[0].strip().lstrip("&").strip()
                for part in m.group(2).split(",")
            ]
            owner = (m.group(1), params)
    if owner is None or parameter not in owner[1]:
        return []
    index = owner[1].index(parameter)
    names: list[str] = []
    for call in re.finditer(r"\b" + re.escape(owner[0]) + r"\s*\(", code):
        if code[max(0, call.start() - 3) : call.start()] == "fn ":
            continue
        args = _split_arg_spans(code, code.index("(", call.start()))
        if index >= len(args):
            continue
        arg = code[args[index][0] : args[index][1]].strip()
        variant = re.fullmatch(r"[A-Za-z_]\w*::([A-Za-z_]\w*)", arg)
        if variant is None:
            continue
        names.append(
            _seam_enum_variant_name(
                code, strings, arg.split("::")[0], variant.group(1), method
            )
        )
    return names



def _seam_string_parameter_class_names(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    local: str,
    pos: int,
) -> list[str]:
    """Class names a shared factory passes through a string parameter.

    Two classes can share one member table and one constructor, with the
    published name handed to the factory as a plain string argument.  The
    parameter and every call site are read from the source; no class is
    named here.
    """
    owner = _seam_enclosing_function(code, pos)
    if owner is None or local not in owner[1]:
        return []
    index = owner[1].index(local)
    names: list[str] = []
    for call in re.finditer(r"\b" + re.escape(owner[0]) + r"\s*\(", code):
        if code[max(0, call.start() - 3) : call.start()] == "fn ":
            continue
        args = _split_arg_spans(code, code.index("(", call.start()))
        if index >= len(args):
            continue
        literal = [
            content
            for off, (_e, content, _q) in strings.items()
            if args[index][0] <= off < args[index][1]
        ]
        if literal:
            names.append(literal[0])
    return names

def _seam_enclosing_function(
    code: str, pos: int
) -> "tuple[str, list[str]] | None":
    """Function name and parameter names of the function containing ``pos``."""
    found: "tuple[str, list[str]] | None" = None
    for m in re.finditer(
        r"\bfn\s+([A-Za-z_]\w*)(?:<[^>]*>)?\s*\(([^)]*)\)[^{;]*\{",
        code[:pos],
    ):
        brace = code.index("{", m.start())
        if brace <= pos < _match_group(code, brace, "{", "}"):
            found = (
                m.group(1),
                [
                    part.split(":", 1)[0].strip().lstrip("&").strip()
                    for part in m.group(2).split(",")
                ],
            )
    return found


def _factory_call_sources(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    path: Path,
    fn_name: str,
):
    """Sources that call a class factory defined in ``path``.

    A sibling module can import the factory and build its member table there.
    Only sources importing the factory from this module are scanned, so a
    same-named helper elsewhere is not mistaken for a call site.
    """
    yield code, strings
    module = path.stem if path.stem != "mod" else path.parent.name
    use = re.compile(
        r"\buse\s+([A-Za-z_]\w*(?:::[A-Za-z_]\w*)+)"
        r"(?:::\{([^}]*)\})?[^;]*;"
    )
    for root in (
        REPO_ROOT / "crates" / "compat" / "src",
        REPO_ROOT / "crates" / "tjs" / "src",
    ):
        for source in sorted(root.rglob("*.rs")):
            if source == path:
                continue
            raw = source.read_text(encoding="utf-8", errors="replace")
            imported = False
            for m in use.finditer(raw):
                if m.group(1).split("::")[-1] != module:
                    continue
                names = m.group(2) or m.group(0)
                if re.search(r"\b" + re.escape(fn_name) + r"\b", names):
                    imported = True
                    break
            qualified = re.search(
                r"\b" + re.escape(module) + r"\s*::\s*" + re.escape(fn_name) + r"\b", raw
            )
            if imported or qualified:
                yield _lex_rust(raw)


def _seam_factory_contexts(
    code: str,
    strings: dict[int, tuple[int, str, int]],
    call: re.Match,
    name_index: int,
    path: Path,
) -> list[tuple[str, dict[str, bool]]]:
    """Class names and boolean flags at a factory call site.

    A factory called as ``player_class(engine, class_name, table)`` does not
    name the class itself: its caller does, and that caller's boolean argument
    decides which conditional members the table installs.
    """
    call_args = _split_arg_spans(code, code.index("(", call.start()))
    if name_index >= len(call_args):
        raise SeamParseError(
            f"no class argument at factory call offset {call.start()}"
        )
    raw_name = code[call_args[name_index][0] : call_args[name_index][1]].strip()
    owner = _seam_enclosing_function(code, call.start())
    if (
        owner is None
        or not re.fullmatch(r"[A-Za-z_]\w*", raw_name)
        or raw_name not in owner[1]
    ):
        return [
            (name, {})
            for name in _seam_name_expr(
                code, strings, call_args[name_index], {}, call.start()
            )
        ]
    fn, params = owner
    index = params.index(raw_name)
    contexts: list[tuple[str, dict[str, bool]]] = []
    for outer_code, outer_strings in _factory_call_sources(code, strings, path, fn):
        for outer in re.finditer(
            r"\b" + re.escape(fn) + r"\s*\(", outer_code
        ):
            if outer_code[max(0, outer.start() - 3) : outer.start()] == "fn ":
                continue
            outer_args = _split_arg_spans(
                outer_code, outer_code.index("(", outer.start())
            )
            if index >= len(outer_args):
                continue
            names = _seam_name_expr(
                outer_code, outer_strings, outer_args[index], {}, outer.start()
            )
            conditions: dict[str, object] = {}
            for param, arg in zip(params, outer_args):
                text = outer_code[arg[0] : arg[1]].strip()
                if text in ("true", "false"):
                    conditions[param] = text == "true"
                    continue
                try:
                    values = _seam_name_expr(
                        outer_code, outer_strings, arg, {}, outer.start()
                    )
                except SeamParseError:
                    continue
                if len(values) == 1:
                    conditions[param] = values[0]
            contexts.extend((name, dict(conditions)) for name in names)
    if not contexts:
        raise SeamParseError(
            f"cannot resolve {fn!r} class and flags at offset {call.start()}"
        )
    return contexts


def parse_seam_file(
    raw: str,
    code: str,
    strings: dict[int, tuple[int, str, int]],
    path: Path,
    class_name_resolver: "Callable[[str], str] | None" = None,
) -> tuple[
    dict[str, set[str]],
    dict[str, dict[str, tuple[bool | None, bool | None]]],
    dict[str, dict[str, "bool | None"]],
]:
    """Read classes built as ``NativeClass::new(name, state, table, ..)``.

    ``class_name_resolver`` maps a bare registration name onto the name the
    caller tracks when the class is published under a namespace prefix.

    Returns the same three maps as the builder reader: members, property
    accessors and static/instance kinds.  Every table entry must resolve to a
    name and a known ``MemberFn`` constructor; an unknown shape raises rather
    than dropping the class from the parity report.
    """
    del raw
    consts = _const_strings(code, strings)
    members: dict[str, set[str]] = {}
    accessors: dict[str, dict[str, tuple[bool | None, bool | None]]] = {}
    static_kinds: dict[str, dict[str, "bool | None"]] = {}
    for m in re.finditer(r"\bNativeClass\s*::\s*new\s*\(", code):
        args = _split_arg_spans(code, code.index("(", m.start()))
        if len(args) != 4:
            raise SeamParseError(
                f"{path}: NativeClass::new at offset {m.start()} has "
                f"{len(args)} arguments"
            )
        name_expr = code[args[0][0] : args[0][1]].strip()
        table_expr = code[args[2][0] : args[2][1]].strip()
        owner = _seam_enclosing_function(code, m.start())
        if (
            owner is not None
            and re.fullmatch(r"[A-Za-z_]\w*", name_expr)
            and re.fullmatch(r"[A-Za-z_]\w*", table_expr)
            and name_expr in owner[1]
            and table_expr in owner[1]
        ):
            fn_name, params = owner
            name_index, table_index = (
                params.index(name_expr),
                params.index(table_expr),
            )
            for caller_code, caller_strings in _factory_call_sources(
                code, strings, path, fn_name
            ):
                for call in re.finditer(
                    r"\b" + re.escape(fn_name) + r"\s*\(", caller_code
                ):
                    if caller_code[max(0, call.start() - 3) : call.start()] == "fn ":
                        continue
                    call_args = _split_arg_spans(
                        caller_code, caller_code.index("(", call.start())
                    )
                    if max(name_index, table_index) >= len(call_args):
                        continue
                    contexts = _seam_factory_contexts(
                        caller_code, caller_strings, call, name_index, path
                    )
                    table_value = caller_code[
                        call_args[table_index][0] : call_args[table_index][1]
                    ].strip()
                    for cls, flags in contexts:
                        if re.fullmatch(r"[A-Za-z_]\w*", table_value):
                            factory_entries = _seam_table_variable(
                                caller_code, caller_strings, table_value,
                                call.start(), 0, flags, path,
                            )
                        elif table_value.startswith("vec![") or table_value.startswith("["):
                            open_pos = call_args[table_index][0] + caller_code[
                                call_args[table_index][0] : call_args[table_index][1]
                            ].index("[")
                            close = _match_group(caller_code, open_pos, "[", "]")
                            factory_entries = _seam_pairs(
                                caller_code,
                                caller_strings,
                                {},
                                (open_pos + 1, close - 1),
                                call.start(),
                            )
                        else:
                            raise SeamParseError(
                                f"{path}: unreadable factory table "
                                f"{table_value[:80]!r} at offset {call.start()}"
                            )
                        resolved = (
                            class_name_resolver(cls)
                            if class_name_resolver is not None
                            else cls
                        )
                        dest = members.setdefault(resolved, set())
                        props = accessors.setdefault(resolved, {})
                        kinds = static_kinds.setdefault(resolved, {})
                        for member, installed in factory_entries:
                            dest.add(member)
                            statics = {item.static for item in installed}
                            kinds[member] = statics.pop() if len(statics) == 1 else None
                            getters = {
                                item.get for item in installed if item.kind == "property"
                            }
                            setters = {
                                item.set for item in installed if item.kind == "property"
                            }
                            if getters == {True} or setters:
                                props[member] = (
                                    True if getters == {True} else None,
                                    setters.pop() if len(setters) == 1 else None,
                                )
            continue
        literal = [
            content
            for off, (_e, content, _q) in strings.items()
            if args[0][0] <= off < args[0][1]
        ]
        if literal:
            names = [literal[0]]
        elif re.fullmatch(r"[A-Za-z_]\w*", name_expr):
            known = consts.get(name_expr) or _imported_class_name(
                code, path, name_expr
            )
            resolved = None if known is not None else _seam_parameter_class_names(
                code, strings, name_expr, m.start()
            )
            if known is not None:
                names = [known]
            elif resolved:
                names = resolved
            else:
                names = _seam_string_parameter_class_names(
                    code, strings, name_expr, m.start()
                )
            if not names:
                raise SeamParseError(
                    f"{path}: unreadable class name {name_expr[:80]!r}"
                )
        else:
            raise SeamParseError(f"{path}: unreadable class name {name_expr[:80]!r}")
        if class_name_resolver is not None:
            names = [class_name_resolver(name) for name in names]
        table_expr = code[args[2][0] : args[2][1]].strip()
        if table_expr.startswith("vec![") or table_expr.startswith("["):
            open_pos = args[2][0] + code[args[2][0] : args[2][1]].index("[")
            close = _match_group(code, open_pos, "[", "]")
            entries = _seam_pairs(
                code, strings, {}, (open_pos + 1, close - 1), args[2][0]
            )
        elif re.fullmatch(r"[A-Za-z_]\w*", table_expr):
            entries = _seam_table_variable(code, strings, table_expr, m.start(), 0, None, path)
        else:
            entries = _seam_enum_table(code, strings, args[2], {})
        for cls in names:
            dest = members.setdefault(cls, set())
            props = accessors.setdefault(cls, {})
            kinds = static_kinds.setdefault(cls, {})
            for name, installed in entries:
                if name in names and name != cls:
                    continue
                dest.add(name)
                statics = {item.static for item in installed}
                kinds[name] = statics.pop() if len(statics) == 1 else None
                getters = {item.get for item in installed if item.kind == "property"}
                setters = {item.set for item in installed if item.kind == "property"}
                if getters == {True} or setters:
                    props[name] = (
                        True if getters == {True} else None,
                        setters.pop() if len(setters) == 1 else None,
                    )
    return members, accessors, static_kinds


def parse_class_member_additions(
    raw: str,
    code: str,
    strings: dict[int, tuple[int, str, int]],
    path: Path,
    class_name_resolver: "Callable[[str], str] | None" = None,
) -> dict[str, set[str]]:
    """Members added to a seam class built in another module.

    A converted plugin keeps the class it extends in the core: it calls
    ``registry::add_member(&globals, "Class", name, MemberFn)`` directly or
    through a local closure that forwards its arguments.  Both shapes are read
    with the same name and ``MemberFn`` resolvers as a class's own table, so an
    unknown constructor still raises here.
    """
    del raw
    additions: dict[str, set[str]] = {}

    def record(cls: set[str], names: set[str], function: tuple[int, int]) -> None:
        _seam_member_function(code, function)
        if class_name_resolver is not None:
            cls = {class_name_resolver(target) for target in cls}
        for target in cls:
            additions.setdefault(target, set()).update(names)

    add_re = re.compile(r"\bregistry\s*::\s*add_member\s*\(")
    closure_re = re.compile(r"\blet\s+([A-Za-z_]\w*)\s*=\s*\|([^|]*)\|")
    forwarders: list[tuple[int, int, str, list[str]]] = []
    for m in closure_re.finditer(code):
        params = [
            part.split(":", 1)[0].strip().lstrip("&").strip()
            for part in m.group(2).split(",")
        ]
        brace = code.find("{", m.end())
        if brace == -1:
            continue
        end = _match_group(code, brace, "{", "}")
        if add_re.search(code, brace, end) is None:
            continue
        forwarders.append((brace, end, m.group(1), params))

    for m in add_re.finditer(code):
        if any(start <= m.start() < end for start, end, _var, _params in forwarders):
            continue
        args = _split_arg_spans(code, code.index("(", m.start()))
        if len(args) != 4:
            raise SeamParseError(
                f"{path}: registry::add_member at offset {m.start()} has "
                f"{len(args)} arguments"
            )
        cls = _seam_name_expr(code, strings, args[1], {}, m.start())
        names = _seam_name_expr(code, strings, args[2], {}, m.start())
        record(set(cls), set(names), args[3])

    for brace, end, var, params in forwarders:
        inner = add_re.search(code, brace, end)
        if inner is None:
            continue
        inner_args = _split_arg_spans(code, code.index("(", inner.start()))
        if len(inner_args) != 4:
            continue
        sources: list[tuple[str, int | None, tuple[int, int]]] = []
        for arg in inner_args[1:]:
            ident = code[arg[0] : arg[1]].strip()
            index = params.index(ident) if ident in params else None
            sources.append(("param" if index is not None else "fixed", index, arg))
        for call in re.finditer(r"\b" + re.escape(var) + r"\s*\(", code):
            if brace <= call.start() < end:
                continue
            args = _split_arg_spans(code, code.index("(", call.start()))
            resolved: list[tuple[int, int]] = []
            valid = True
            for kind, index, fixed in sources:
                if kind == "param" and index is not None:
                    if index >= len(args):
                        valid = False
                        break
                    resolved.append(args[index])
                else:
                    resolved.append(fixed)
            if not valid:
                continue
            cls = _seam_name_expr(code, strings, resolved[0], {}, call.start())
            names = _seam_name_expr(code, strings, resolved[1], {}, call.start())
            record(set(cls), set(names), resolved[2])
    return additions


def seam_self_test() -> list[str]:
    """Fixture checks for the Rust member-table reader.

    ``native_seam_good.rs`` covers the shapes the reader claims; the expected
    JSON names every member and its kind.  ``native_seam_bad.rs`` installs a
    constructor the reader does not know and must fail loudly;
    ``native_seam_missing.rs`` has a renamed member and must fail the diff.
    """
    good = SEAM_FIXTURES_DIR / "native_seam_good.rs"
    bad = SEAM_FIXTURES_DIR / "native_seam_bad.rs"
    wrong = SEAM_FIXTURES_DIR / "native_seam_missing.rs"
    expected_path = SEAM_FIXTURES_DIR / "native_seam.expected.json"
    problems: list[str] = []
    for path in (good, bad, wrong, expected_path):
        if not path.is_file():
            return [f"seam fixture missing: {path}"]
    expected = json.loads(expected_path.read_text(encoding="utf-8"))

    raw = good.read_text(encoding="utf-8", errors="replace")
    members, accessors, static_kinds = parse_seam_file(
        raw, *_lex_rust(raw), good
    )
    added = parse_class_member_additions(raw, *_lex_rust(raw), good)
    for cls, want in expected.get("additions", {}).items():
        got = sorted(added.get(cls, set()))
        if got != sorted(want):
            problems.append(f"seam addition {cls}: members {got} != {sorted(want)}")
    for cls, want in expected.get("members-extra", {}).items():
        got = sorted(members.get(cls, set()))
        if got != sorted(want):
            problems.append(f"seam {cls}: members {got} != {sorted(want)}")
    for cls, want in expected["members"].items():
        got = sorted(members.get(cls, set()))
        if got != sorted(want):
            problems.append(f"seam {cls}: members {got} != {sorted(want)}")
        want_static = expected["static"].get(cls, {})
        got_static = {name: bool(kind) for name, kind in static_kinds.get(cls, {}).items()}
        if got_static != want_static:
            problems.append(f"seam {cls}: static kinds {got_static} != {want_static}")
        for name, want_accessors in expected["accessors"].get(cls, {}).items():
            got_accessors = list(accessors.get(cls, {}).get(name, (None, None)))
            if got_accessors != list(want_accessors):
                problems.append(
                    f"seam {cls}.{name}: accessors {got_accessors} != {want_accessors}"
                )

    bad_raw = bad.read_text(encoding="utf-8", errors="replace")
    try:
        parse_seam_file(bad_raw, *_lex_rust(bad_raw), bad)
    except SeamParseError as error:
        if expected["bad_constructor"] not in str(error):
            problems.append(f"seam bad fixture: error {error!s} does not name the constructor")
    else:
        problems.append("seam bad fixture: unknown MemberFn constructor was not flagged")

    wrong_raw = wrong.read_text(encoding="utf-8", errors="replace")
    wrong_members = parse_seam_file(
        wrong_raw, *_lex_rust(wrong_raw), wrong
    )[0].get("SeamWrong", set())
    for name, want in expected["missing_members"].items():
        if (name in wrong_members) != want:
            state = "present" if name in wrong_members else "absent"
            problems.append(f"seam wrong fixture: {name} is {state}, expected the opposite")

    unknown = "enum MemberFn { Value, BrandNewKind(Rc<()>) }"
    try:
        check_seam_variants(unknown)
    except SeamParseError as error:
        if "BrandNewKind" not in str(error):
            problems.append(f"seam variant guard: unexpected error {error!s}")
    else:
        problems.append("seam variant guard: a new MemberFn variant was not flagged")
    return problems


def seam_surface_proof(
    class_name_resolver: "Callable[[str], str] | None" = None,
) -> tuple[list[str], list[str], list[str]]:
    """Compare every parsed seam class with the committed runtime dump.

    Returns ``(matching, differing, unparsed)``.  The class-name constructor
    and the finalizer are not script-callable members in the member diff, so
    both sets drop them before comparison.  A class that cannot be read is
    returned with the reason rather than counted as a match.
    """
    baseline = json.loads(SURFACE_BASELINE_PATH.read_text(encoding="utf-8"))
    classes = baseline["classes"]
    parsed: dict[str, set[str]] = {}
    unparsed: list[str] = []
    for root in (
        REPO_ROOT / "crates" / "compat" / "src",
        REPO_ROOT / "crates" / "tjs" / "src",
    ):
        for path in sorted(root.rglob("*.rs")):
            raw = path.read_text(encoding="utf-8", errors="replace")
            if not (
                re.search(r"\bNativeClass\s*::\s*new\s*\(", raw)
                or re.search(r"\bregistry\s*::\s*add_member\s*\(", raw)
            ):
                continue
            code, strings = _lex_rust(raw)
            try:
                found = parse_seam_file(
                    raw, code, strings, path, class_name_resolver
                )[0]
                for cls, names in parse_class_member_additions(
                    raw, code, strings, path, class_name_resolver
                ).items():
                    found.setdefault(cls, set()).update(names)
            except SeamParseError as error:
                unparsed.append(f"{path.relative_to(REPO_ROOT)}: {error}")
                continue
            for cls, members in found.items():
                parsed.setdefault(cls, set()).update(members)
    matching: list[str] = []
    differing: list[str] = []
    for cls, members in sorted(parsed.items()):
        if cls not in classes:
            continue
        bare = cls.rsplit(".", 1)[-1]
        want = set(classes[cls]) - {cls, bare, "finalize"}
        got = members - {cls, bare, "finalize"}
        detail = f"{cls}: {len(got)} members"
        if want == got:
            matching.append(detail)
        else:
            missing = sorted(want - got)
            extra = sorted(got - want)
            differing.append(
                f"{cls}: {len(got)} of {len(want)} members"
                + (f", missing {missing}" if missing else "")
                + (f", extra {extra}" if extra else "")
            )
    return matching, differing, unparsed


def print_seam_proof(
    class_name_resolver: "Callable[[str], str] | None" = None,
) -> int:
    """Report the seam parser against the committed runtime surface."""
    baseline = json.loads(SURFACE_BASELINE_PATH.read_text(encoding="utf-8"))["classes"]
    matching, differing, unparsed = seam_surface_proof(class_name_resolver)
    print(
        f"seam-proof: baseline {len(baseline)} classes, "
        f"{sum(len(v) for v in baseline.values())} members; "
        f"{len(matching)} exact, {len(differing)} differing, "
        f"{len(unparsed)} unparsed file(s)"
    )
    for item in matching:
        print(f"  match {item}")
    for item in differing:
        print(f"  DIFF  {item}")
    for item in unparsed:
        print(f"  UNPARSED {item}")
    if len(matching) < 2:
        print(
            "seam-proof: at least two converted classes must match "
            "the runtime surface",
            file=sys.stderr,
        )
        return 1
    return 0


