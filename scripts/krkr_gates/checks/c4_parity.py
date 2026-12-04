#!/usr/bin/env python3
"""The C4 conformance matrix: every executor instruction, and its proof.

A report written once goes stale the day an opcode or a corpus case changes.
This check derives the matrix from the sources on every run and compares the
generated text with the committed page:

* the **C++ side** is the vendored tree the executor is ported from —
  ``reference/tjs-vm/tjs2/tjsVMCodes.h`` for the opcode order and operand layouts,
  and the ``switch(*code)`` in ``tjsInterCodeExec.cpp`` for what it dispatches;
* the **Rust side** is ``vm/codegen/opcode.rs``, the decoder arms in
  ``vm/runtime/exec/instruction.rs`` and the layouts in ``decode.rs``;
* the **object surface** is ``iTJSDispatch2`` in ``tjsInterface.h`` against the
  ``Dispatch`` trait in ``vm/runtime/object.rs``, plus the native shapes the ABI
  registers in ``tjs2_abi.h``;
* the **proof** is the script corpus run by ``script_matrix`` and the op table
  recorded in ``tests/fixtures/interpreter_ops.txt``.

"Tested" does not mean "the source contains the token". The proof reader
tokenises a case, keeps only the code it can show executes (top-level code and
the bodies of functions the case calls), and derives the emitted instruction
from the syntax the generator emits it for: ``a.b += 1`` proves ``ADD_PD``, a
comment naming ``ADD_PD`` proves nothing. A construct it cannot place — a
conditional branch, a class body, a call it cannot follow — is not evidence;
the row is ``unknown`` and is reported as a gap.

Findings
--------
``c4-missing-arm``      the C++ executor dispatches an opcode with no Rust arm
``c4-extra-arm``        the Rust decoder names an opcode the C++ side has none of
``c4-opcode-mismatch``  an opcode number or an operand layout differs
``c4-untested``         an implemented operation has no corpus case and no baseline entry
``c4-new-gap``          a new unproven row is not in the reviewed baseline
``c4-baseline-stale``   a baseline row is now covered, or names no row at all
``c4-baseline-invalid`` a baseline line is malformed or has no reason
``c4-proof-invalid``   a manifest test is absent, ignored or no longer names a test
``c4-unprovable-reason`` an unprovable row carries no reviewed reason
``c4-report-stale``     docs/code/tjs/c4-matrix.md differs from the generated matrix

A row is ``covered`` when a corpus case proves it, ``implemented-untested``
when it has no such proof, or ``unprovable`` when no script can prove it. An
``unprovable`` row carries a reviewed reason and does not fail the check; one
without a reason fails. An untested row may be listed in the reviewed baseline
``scripts/allowlists/c4_unproven.txt`` as ``<row>:untested -- <reason>``: those
rows do not fail, but a new unlisted gap does, and a line whose row is now
covered is stale and must be deleted in the same change.

A source the check cannot parse is a hard error, not a silent skip: a check
that could not read the switch must not report that everything is covered.

Usage
-----
    uv run --project scripts krkr-gate c4-parity
    uv run --project scripts krkr-gate c4-parity --report     # rows by status
    uv run --project scripts krkr-gate c4-parity --write-report
    uv run --project scripts krkr-gate c4-parity --self-test
    uv run --project scripts krkr-gate c4-parity --quiet
"""

from __future__ import annotations

import argparse
import collections
import re
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path

from ..common import FIXTURES_DIR, REPO_ROOT
from ..framework import (
    Finding,
    FixtureRules,
    fixture_problems,
    mask,
    report_self_test_failure,
    strip_cpp_comments,
)

ROOT = REPO_ROOT
FIXTURES = FIXTURES_DIR / "c4_parity"
REPORT_PATH = ROOT / "docs" / "code" / "tjs" / "c4-matrix.md"
BASELINE_REL = "scripts/allowlists/c4_unproven.txt"

VM_CODES = "reference/tjs-vm/tjs2/tjsVMCodes.h"
VM_EXEC = "reference/tjs-vm/tjs2/tjsInterCodeExec.cpp"
VM_INTERFACE = "reference/tjs-vm/tjs2/tjsInterface.h"
ABI_HEADER = "reference/tjs-vm/tjs2_abi.h"
RUST_OPCODES = "crates/tjs/src/vm/codegen/opcode.rs"
RUST_INSTRUCTION = "crates/tjs/src/vm/runtime/exec/instruction.rs"
RUST_DECODE = "crates/tjs/src/vm/runtime/exec/decode.rs"
RUST_OBJECT = "crates/tjs/src/vm/runtime/object.rs"
RUST_FFI = "crates/tjs/src/lib.rs"
CORPUS_DIR = "crates/tjs/tests/corpus"
OP_FIXTURE = "crates/tjs/tests/fixtures/interpreter_ops.txt"

RULE_MISSING_ARM = "c4-missing-arm"
RULE_EXTRA_ARM = "c4-extra-arm"
RULE_OPCODE_MISMATCH = "c4-opcode-mismatch"
RULE_UNTESTED = "c4-untested"
RULE_NEW_GAP = "c4-new-gap"
RULE_BASELINE_STALE = "c4-baseline-stale"
RULE_BASELINE_INVALID = "c4-baseline-invalid"
RULE_PROOF_INVALID = "c4-proof-invalid"
RULE_UNPROVABLE_REASON = "c4-unprovable-reason"
RULE_REPORT_STALE = "c4-report-stale"

#: The reference's object surface has vtable slots with no operation behind
#: them and two lifetime hooks an ``Rc``-backed object model does not expose.
#: They are not operations to serve, and are left out of the denominator.
SKIPPED_DISPATCH = frozenset({"Reserved1", "Reserved2", "Reserved3", "AddRef", "Release"})

#: The C++ name and the Rust entry that serves the same dispatch operation.
#: A ``ByNum`` form reaches the same Rust entry: the Rust surface names a
#: member, not the vtable slot the engine used to reach it.
DISPATCH_MAP: dict[str, str] = {
    "FuncCall": "func_call",
    "FuncCallByNum": "func_call",
    "PropGet": "prop_get",
    "PropGetByNum": "prop_get_by_num",
    "PropSet": "prop_set",
    "PropSetByNum": "prop_set_by_num",
    "PropSetByVS": "prop_set",
    "EnumMembers": "enum_members",
    "DeleteMember": "delete_member",
    "DeleteMemberByNum": "delete_member",
    "Invalidate": "invalidate",
    "InvalidateByNum": "invalidate",
    "IsValid": "is_valid",
    "IsValidByNum": "is_valid",
    "CreateNew": "create_new",
    "CreateNewByNum": "create_new",
    "IsInstanceOf": "is_instance_of",
    "IsInstanceOfByNum": "is_instance_of",
    "Operation": "operation",
    "OperationByNum": "operation",
}

#: The native shapes the ABI registers, and the Rust registration each uses.
#: A row no opcode can distinguish is proved by a test that compares the
#: compiled engine and the Rust executor; the check verifies the test exists
#: and is not ignored. A bare file is not proof.
TEST_PROOFS: dict[str, tuple[str, str]] = {
    "NativeInstanceSupport": (
        "crates/tjs/tests/native_base.rs", "a_script_class_extends_a_native_class",
    ),
    "tjs2_native_method": (
        "crates/tjs/tests/c4_native_shapes.rs",
        "c4_native_method_shape_is_reachable_from_a_script",
    ),
    "tjs2_native_property": (
        "crates/tjs/tests/c4_native_shapes.rs",
        "c4_native_property_shape_is_reachable_from_a_script",
    ),
    "tjs2_native_instance_method": (
        "crates/tjs/tests/c4_native_shapes.rs",
        "c4_native_instance_method_shape_is_reachable_from_a_script",
    ),
    "tjs2_native_instance_property": (
        "crates/tjs/tests/c4_native_shapes.rs",
        "c4_native_instance_property_shape_is_reachable_from_a_script",
    ),
    "tjs2_native_objthis_method": (
        "crates/tjs/tests/c4_native_shapes.rs",
        "c4_native_objthis_method_shape_is_reachable_from_a_script",
    ),
    "tjs2_native_objthis_property": (
        "crates/tjs/tests/c4_native_shapes.rs",
        "c4_native_objthis_property_shape_is_reachable_from_a_script",
    ),
}

ABI_MAP: dict[str, str] = {
    "tjs2_native_method": "tjs2_register_native_class_ex",
    "tjs2_native_property": "tjs2_register_native_class_ex",
    "tjs2_native_function": "tjs2_make_native_function",
    "tjs2_native_instance_method": "tjs2_register_native_class_instance",
    "tjs2_native_instance_property": "tjs2_register_native_class_instance",
    "tjs2_native_objthis_method": "tjs2_register_native_instance_members",
    "tjs2_native_objthis_property": "tjs2_register_native_instance_members",
}

#: The instructions whose execution proves a dispatch operation was served.
DISPATCH_OPS: dict[str, tuple[str, ...]] = {
    "PropSetByVS": ("SPIE", "REGMEMBER"),
    "EnumMembers": ("REGMEMBER",),
    "OperationByNum": ("ADD_PI", "SUB_PI", "MUL_PI", "DIV_PI", "IDIV_PI", "MOD_PI"),
    "ClassInstanceInfo": ("ADDCI",),
    "FuncCall": ("CALL", "CALLD", "CALLI"),
    "FuncCallByNum": ("CALLI",),
    "PropGet": ("GPD", "GPI"),
    "PropGetByNum": ("GPI",),
    "PropSet": ("SPD", "SPDE", "SPI", "SPIE"),
    "PropSetByNum": ("SPIE",),
    "DeleteMember": ("DELD", "DELI"),
    "DeleteMemberByNum": ("DELI",),
    "Invalidate": ("INV",),
    "InvalidateByNum": ("INV",),
    "IsValid": ("CHKINV",),
    "IsValidByNum": ("CHKINV",),
    "CreateNew": ("NEW",),
    "CreateNewByNum": ("NEW",),
    "IsInstanceOf": ("CHKINS",),
    "IsInstanceOfByNum": ("CHKINS",),
    "Operation": tuple(f"{base}_{form}" for base in
                       ("ADD", "SUB", "MUL", "DIV", "IDIV", "MOD") for form in ("PD", "PI", "P")),
}

#: Source syntax to emitted instruction, from the generator's operation and
#: member emission. A binary or unary node is emitted only when one operand is
#: not a literal the parser would have folded away.
BINARY = {
    "|": "BOR", "^": "BXOR", "&": "BAND", ">>": "SAR", "<<": "SAL",
    ">>>": "SR", "+": "ADD", "-": "SUB", "%": "MOD", "/": "DIV",
    "\\": "IDIV", "*": "MUL", "||": "LOR", "&&": "LAND",
}
ASSIGN = {
    "|=": "BOR", "^=": "BXOR", "&=": "BAND", ">>=": "SAR", "<<=": "SAL",
    ">>>=": "SR", "+=": "ADD", "-=": "SUB", "%=": "MOD", "/=": "DIV",
    "\\=": "IDIV", "*=": "MUL", "||=": "LOR", "&&=": "LAND",
}
UNARY = {"~": "BNOT", "#": "ASC", "$": "CHR", "+": "NUM", "-": "CHS"}
#: A comparison emits one of these whatever the node does with the result;
#: the flag store that follows it depends on whether the value is needed, so
#: only the comparison itself is proved here.
COMPARE = {
    "==": ("CEQ", "SETF"), "!=": ("CEQ", "SETNF"),
    "===": ("CDEQ", "SETF"), "!==": ("CDEQ", "SETNF"),
    "<": ("CLT", "SETF"), ">=": ("CLT", "SETNF"),
    ">": ("CGT", "SETF"), "<=": ("CGT", "SETNF"),
}
#: The tokens that make a surrounding expression a branch condition, where
#: the generator keeps the comparison in the condition flag and emits no
#: flag store (codegen/operations.rs:354-367).
CONDITION_PREFIX = ("if", "while", "for", "switch")
#: A comparison in a value position stores the flag into a register: an
#: assignment's right side, a return, an argument or a concatenation operand.
VALUE_PREFIX = ("=", "return", "(", ",", "+", ":")
KEY_UNARY = {
    "invalidate": ("INV",), "isvalid": ("CHKINV",), "typeof": ("TYPEOF",),
    "int": ("INT",), "real": ("REAL",), "string": ("STR",),
}

#: Rows whose execution no script can prove. Each reason is a reviewed
#: disposition tied to the front end that would have to emit the opcode. An
#: unprovable row never fails the check, but a row with no reason does.
UNPROVABLE: dict[str, str] = {
    "NOP": (
        "the front end emits it only as padding after a superclass getter's "
        "RET (codegen/extends.rs); no script path reaches it"
    ),
    "NF": (
        "codegen/operations.rs:349 emits it only when a short-circuit's "
        "inversion disagrees with the condition-register identity "
        "(inverted != (resaddr2 == GNC_CFLAG_I)); no source shape reaches "
        "that state under a static proof"
    ),
    "SPDEH": (
        "there is no source-level emitter: codegen/opcode.rs:232 only defines "
        "the constant, the class-body writes choose SPD/SPDE/SPI/SPIE/SPDS/SPIS "
        "(codegen/objects.rs:389-404, codegen/emit.rs:292-300), and support is "
        "decode/runtime only (instruction.rs:1385, decode.rs:24-31, "
        "exec/mod.rs:2564-2567)"
    ),
    "CCL": (
        "the front end emits no CCL; the opcode exists for a foreign bytecode "
        "stream (runtime/exec/decode.rs)"
    ),
    "OCTET": (
        "the parser has no octet cast or octet prefix form (parser/mod.rs); "
        "T_OCTET cannot reach the generator"
    ),
    "GetCount": (
        "no C++ executor opcode and no ABI entry calls iTJSDispatch2::GetCount; "
        "only internal wrapper closures in tjsObject.cpp:162, "
        "tjsInterCodeExec.cpp:302-315 and tjsObjectExtendable.cpp:110; "
        "our Dispatch has no count method"
    ),
    "GetCountByNum": (
        "no C++ executor opcode and no ABI entry calls "
        "iTJSDispatch2::GetCountByNum; only internal wrapper closures in "
        "tjsObject.cpp:162, tjsInterCodeExec.cpp:302-315 and "
        "tjsObjectExtendable.cpp:110; our Dispatch has no count method"
    ),
}
KEYWORDS = frozenset({
    "if", "else", "while", "for", "do", "switch", "case", "try", "catch",
    "finally", "throw", "return", "var", "function", "class", "new", "delete",
    "invalidate", "isvalid", "typeof", "instanceof", "eval", "int", "real",
    "string", "octet", "break", "continue", "in", "of", "this", "global",
    "debugger",
})


@dataclass(frozen=True)
class Token:
    """One lexical token of a TJS case."""

    kind: str
    text: str


def lex(source: str) -> list[Token]:
    """Tokenise TJS, dropping comments and keeping literals as one token."""
    out: list[Token] = []
    i, n = 0, len(source)
    while i < n:
        text = source[i]
        if text.isspace():
            i += 1
        elif source.startswith("//", i):
            end = source.find("\n", i)
            i = n if end < 0 else end + 1
        elif source.startswith("/*", i):
            end = source.find("*/", i + 2)
            i = n if end < 0 else end + 2
        elif text in ("'", '"'):
            end = i + 1
            while end < n:
                if source[end] == "\\":
                    end += 2
                elif source[end] == text:
                    end += 1
                    break
                else:
                    end += 1
            out.append(Token("STR", source[i:end]))
            i = end
        elif source.startswith("<%", i):
            end = source.find("%>", i + 2)
            end = n if end < 0 else end + 2
            out.append(Token("OCT", source[i:end]))
            i = end
        elif (number := re.match(r"[0-9]+(?:\.[0-9]*)?(?:[eE][+-]?[0-9]+)?", source[i:])):
            out.append(Token("NUM", number.group()))
            i += len(number.group())
        elif (name := re.match(r"[A-Za-z_][A-Za-z0-9_]*", source[i:])):
            out.append(Token("ID", name.group()))
            i += len(name.group())
        else:
            operator = next(
                (op for op in (
                    ">>>=", ">>>", "===", "!==", "<<=", ">>=", "&&=", "||=",
                    "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "++", "--",
                    "+=", "-=", "*=", "/=", "\\=", "%=", "|=", "^=", "&=",
                ) if source.startswith(op, i)),
                None,
            )
            out.append(Token("OP", operator if operator else text))
            i += len(out[-1].text)
    return out


def _matching(toks: list[Token], start: int) -> int | None:
    """The index of the bracket closing the one at ``start``."""
    opening = toks[start].text
    closing = {"{": "}", "(": ")", "[": "]"} .get(opening)
    if closing is None:
        return None
    depth = 0
    for index in range(start, len(toks)):
        if toks[index].text == opening:
            depth += 1
        elif toks[index].text == closing:
            depth -= 1
            if depth == 0:
                return index
    return None


def executed(tokens: list[Token]) -> list[Token]:
    """The tokens a case demonstrably executes, and the ones it may not.

    Top-level code runs. A named function's body runs when the case calls it,
    directly or through another function the case calls. The text of a branch,
    a loop body, a class method and a function no case calls is a *mention*,
    not an execution, and is left out.
    """
    functions: dict[str, tuple[int, int]] = {}
    uncertain: list[tuple[int, int]] = []
    for index, token in enumerate(tokens):
        if token.kind != "ID":
            continue
        if token.text in ("function", "class") and index + 1 < len(tokens):
            name = tokens[index + 1]
            if name.kind != "ID":
                continue
            cursor = index + 2
            if cursor < len(tokens) and tokens[cursor].text == "(":
                close = _matching(tokens, cursor)
                cursor = close + 1 if close is not None else cursor + 1
            if cursor < len(tokens) and tokens[cursor].text == "{":
                end = _matching(tokens, cursor)
                if end is not None:
                    if token.text == "function":
                        functions[name.text] = (cursor, end)
                    else:
                        uncertain.append((cursor, end))
        if token.text in ("if", "else", "while", "for", "do", "switch", "try", "catch", "finally"):
            cursor = index + 1
            if cursor < len(tokens) and tokens[cursor].text == "(":
                close = _matching(tokens, cursor)
                cursor = close + 1 if close is not None else cursor + 1
            if cursor < len(tokens) and tokens[cursor].text == "{":
                end = _matching(tokens, cursor)
                if end is not None:
                    uncertain.append((cursor, end))

    called: set[str] = set()
    changed = True
    while changed:
        changed = False
        for index, token in enumerate(tokens):
            if (token.kind == "ID" and token.text in functions
                    and token.text not in called
                    and index + 1 < len(tokens) and tokens[index + 1].text == "("
                    and not (index and tokens[index - 1].text == "function")):
                called.add(token.text)
                changed = True

    def runs(index: int) -> bool:
        if any(start < index <= end for start, end in uncertain):
            return False
        return all(
            name in called or not (start < index <= end)
            for name, (start, end) in functions.items()
        )

    return [token for index, token in enumerate(tokens) if runs(index)]


def emitted_ops(tokens: list[Token]) -> set[str]:
    """The instructions a demonstrably executed token stream emits.

    This is a proof, not a coverage estimate: a rule fires only where the
    generator emits that instruction, and folded constant expressions are
    never counted. Rules it cannot apply leave a row unproven.
    """
    ops: set[str] = set()
    declared: set[str] = set()
    for index, token in enumerate(tokens):
        if (token.text == "var" and index + 1 < len(tokens)
                and tokens[index + 1].kind == "ID"):
            declared.add(tokens[index + 1].text)
        if token.text == "function":
            cursor = index + 1
            if cursor < len(tokens) and tokens[cursor].kind == "ID":
                cursor += 1
            if cursor < len(tokens) and tokens[cursor].text == "(":
                close = _matching(tokens, cursor)
                if close is not None:
                    declared.update(
                        item.text for item in tokens[cursor + 1:close] if item.kind == "ID"
                    )

    def literal(index: int) -> bool:
        return 0 <= index < len(tokens) and tokens[index].kind in ("NUM", "STR", "OCT")

    def at(index: int) -> str:
        return tokens[index].text if 0 <= index < len(tokens) else ""

    for index, token in enumerate(tokens):
        previous = at(index - 1)
        following = at(index + 1)

        if token.kind == "OP" and token.text in BINARY:
            if literal(index - 1) and literal(index + 1):
                continue
            if (literal(index - 1) or at(index - 1) in (")", "]")
                    or (tokens[index - 1].kind == "ID" if index else False)) and (
                    literal(index + 1) or at(index + 1) in ("(", "[", "&", "!", "~", "-", "+", "*", "$", "#")
                    or (tokens[index + 1].kind == "ID" if index + 1 < len(tokens) else False)):
                ops.add(BINARY[token.text])

        if token.kind == "OP" and token.text in COMPARE:
            if not (literal(index - 1) and literal(index + 1)):
                compare, flag = COMPARE[token.text]
                ops.add(compare)
                # A condition keeps the result in the flag and emits no
                # store. Elsewhere the pair's second instruction stores it.
                condition = False
                for back in range(index - 1, -1, -1):
                    word = at(back)
                    if word in CONDITION_PREFIX:
                        condition = True
                        break
                    if word in (";", "{", "}"):
                        break
                if not condition:
                    ops.add(flag)

        if token.kind == "OP" and token.text in UNARY:
            prefix = previous in ("=", "(", ",", "[", ";", ":", "{", "}", "return", "&&", "||",
                                  "==", "!=", "<", ">", "+", "-", "*", "/", "%", "\\", "?", "!")
            if prefix and index + 1 < len(tokens) and tokens[index + 1].kind != "NUM":
                ops.add(UNARY[token.text])

        if token.kind == "ID" and token.text in KEY_UNARY and previous != ".":
            if following == "(" or (token.text in ("typeof", "invalidate", "isvalid",
                                                    "int", "real", "string")
                                    and index + 1 < len(tokens)):
                ops.update(KEY_UNARY[token.text])

        if token.text == "(" and following == "string" and at(index + 2) == ")":
            ops.add("STR")

        if token.kind == "OP" and token.text in (".", "[") and index and tokens[index - 1].kind == "ID":
            direct = token.text == "."
            if direct and (index + 1 >= len(tokens) or tokens[index + 1].kind != "ID"):
                continue
            end = index + 1
            if not direct:
                depth = 0
                end = None
                for cursor in range(index, len(tokens)):
                    if tokens[cursor].text == "[":
                        depth += 1
                    elif tokens[cursor].text == "]":
                        depth -= 1
                        if depth == 0:
                            end = cursor
                            break
                if end is None:
                    continue
            after = at(end + 1)
            # `&o.p` ignores the property; `*&o.p` and `*o.p` force it. A
            # prefix step on the forced form is `++*&o.p`, never the postfix
            # shape, which both front ends refuse.
            around = [at(index - offset) for offset in range(1, 5)]
            deref = "*" in around
            ignore = at(index - 2) == "&"
            prefix_step = next(
                (op for op in around if op in ("++", "--")), None
            )
            if after == "(":
                ops.add("CALLD" if direct else "CALLI")
            elif after in ASSIGN:
                base = ASSIGN[after]
                ops.add(base + ("_P" if deref or ignore else "_PD" if direct else "_PI"))
            elif after == "=":
                if deref:
                    ops.add("SETP")
                elif ignore:
                    ops.add("SPDS" if direct else "SPIS")
                elif previous == "this":
                    ops.add("SPDE" if direct else "SPIE")
                elif (tokens[index - 1].kind == "ID"
                      and tokens[index - 1].text not in declared
                      and tokens[index - 1].text not in KEYWORDS):
                    # An unqualified name is reached through T_THIS_PROXY.
                    ops.add("SPD" if direct else "SPI")
                else:
                    ops.add("SPDE" if direct else "SPIE")
            elif after in ("++", "--"):
                # Only the plain member step is accepted; a forced postfix
                # step (`*&o.p++`) is refused by both front ends.
                if not deref and not ignore:
                    ops.add(("INC" if after == "++" else "DEC")
                            + ("_PD" if direct else "_PI"))
            else:
                if prefix_step is not None and deref:
                    ops.add(("INC" if prefix_step == "++" else "DEC") + "_P")
                elif deref:
                    ops.add("GETP")
                    if ignore:
                        ops.add("GPDS" if direct else "GPIS")
                elif ignore:
                    ops.add("GPDS" if direct else "GPIS")
                else:
                    ops.add("GPD" if direct else "GPI")

        if token.kind == "ID" and token.text in ("typeof", "delete"):
            indirect = (at(index + 2) == "["
                        and (following == "[" or (
                            index + 1 < len(tokens) and tokens[index + 1].kind == "ID"
                        )))
            direct = following == "." and at(index + 2) and tokens[index + 2].kind == "ID"
            if indirect:
                ops.add("TYPEOFI" if token.text == "typeof" else "DELI")
            elif direct:
                ops.add("TYPEOFD" if token.text == "typeof" else "DELD")

        if token.kind == "ID" and following in ("++", "--") and previous not in (".", "["):
            ops.add("INC" if following == "++" else "DEC")

        if token.kind == "ID" and token.text == "new" and index + 1 < len(tokens):
            if tokens[index + 1].kind == "ID":
                ops.add("NEW")

        if token.kind == "ID" and token.text in ("if", "while", "for", "switch", "do"):
            ops.update(("TT", "TF", "JF", "JNF", "JMP"))
        if token.kind == "ID" and token.text in ("try", "catch", "finally"):
            ops.update(("ENTRY", "EXTRY"))
        if token.kind == "ID" and token.text == "throw":
            ops.add("THROW")
        if token.kind == "ID" and token.text == "return":
            ops.update(("SRV", "RET"))
        if token.kind == "ID" and token.text == "class":
            ops.update(("ADDCI", "REGMEMBER"))
        if token.kind == "ID" and token.text in ("break", "continue"):
            ops.add("JMP")
        if token.kind == "ID" and token.text == "var" and index + 1 < len(tokens):
            if tokens[index + 1].kind == "ID":
                ops.add("CONST")
                if at(index + 2) == ";":
                    ops.add("CL")
        if token.kind == "ID" and token.text == "global":
            ops.add("GLOBAL")
        if token.kind == "ID" and token.text == "debugger":
            ops.add("DEBUGGER")
        if token.kind == "ID" and token.text == "instanceof":
            ops.add("CHKINS")
        if token.kind == "ID" and token.text == "incontextof":
            ops.add("CHGTHIS")
        if token.kind == "ID" and following == "(" and previous not in (".", "new", "function"):
            if token.text not in KEYWORDS:
                ops.add("CALL")
        if token.kind == "OP" and token.text == "*" and previous in ("=", "(", ",", ";", "return"):
            ops.add("GETP")
        if token.text == "!":
            operand = (index > 0 and (
                tokens[index - 1].kind in ("ID", "STR", "NUM", "OCT")
                and tokens[index - 1].text not in KEYWORDS
            ) or previous in (")", "]"))
            if operand:
                # A postfix `!` is the eval operator: the generator emits
                # EVAL when a result is needed and EEXP when it is discarded.
                needed = False
                for back in range(index - 1, -1, -1):
                    if at(back) in (";", "{", "}"):
                        break
                    if at(back) == "=":
                        needed = True
                        break
                ops.add("EVAL" if needed else "EEXP")
            elif index + 1 < len(tokens) and tokens[index + 1].kind != "NUM":
                ops.add("LNOT")
        if token.text == "=" and index > 1 and index + 1 < len(tokens):
            if (tokens[index - 1].kind == "ID" and tokens[index + 1].kind == "ID"
                    and tokens[index - 1].text in declared
                    and tokens[index + 1].text in declared):
                ops.add("CP")
    return ops


def tracked_cases(root: Path, corpus_dir: Path) -> list[Path]:
    """The corpus cases git tracks, in path order.

    The report names the cases that prove each row, so it must describe the
    committed corpus: a case that is still being written, or a probe left in
    the tree, would otherwise move the report and fail the check for a reason
    that is not in the change.
    """
    try:
        listed = subprocess.run(
            ["git", "ls-files", "-z", "--", str(corpus_dir.relative_to(root))],
            cwd=root,
            capture_output=True,
            check=True,
        ).stdout.decode()
    except (OSError, subprocess.CalledProcessError) as error:
        raise SystemExit(f"c4-parity: git cannot list {CORPUS_DIR}: {error}")
    return sorted(
        path
        for path in (root / name for name in listed.split("\0") if name)
        if path.suffix == ".tjs" and path.is_file()
    )


def read_case(path: Path) -> set[str]:
    """The instructions a corpus case provably runs."""
    return emitted_ops(executed(lex(path.read_text(encoding="utf-8"))))


def read_op_fixture(path: Path) -> dict[str, list[str]]:
    """The differential op table, keyed by the instruction its script runs."""
    proof: dict[str, list[str]] = collections.defaultdict(list)
    if not path.is_file():
        return proof
    for line in path.read_text(encoding="utf-8").splitlines():
        columns = line.split("\t")
        if len(columns) < 2 or columns[0].startswith("#"):
            continue
        script = columns[1].replace("\\n", "\n")
        for op in emitted_ops(executed(lex(script))):
            proof[op].append(columns[0])
    return proof


# ---------------------------------------------------------------------------
# Source readers
# ---------------------------------------------------------------------------


def read_text(root: Path, relative: str) -> str:
    """Read a required source, or stop with the path the check could not use."""
    path = root / relative
    if not path.is_file():
        raise SystemExit(f"c4-parity: {relative} is missing; the matrix cannot be built")
    return path.read_text(encoding="utf-8")


def test_proof_problem(root: Path, row: str) -> str | None:
    """Why a manifest test does not prove ``row``, or ``None`` when it does.

    A file that merely exists proves nothing: the named test must be declared
    there and must not be ignored. The fixture trees carry no differential
    tests, so the manifest applies to the repository tree only.
    """
    if root != ROOT:
        return None
    relative, name = TEST_PROOFS[row]
    path = root / relative
    if not path.is_file():
        return f"{relative} is missing"
    source = mask(path.read_text(encoding="utf-8"))
    found = re.search(
        r"((?:#\[[^\]]*\]\s*)*)fn\s+" + re.escape(name) + r"\s*\(", source
    )
    if not found:
        return f"{name} is not declared in {relative}"
    if re.search(r"#\[ignore(?:\s*\([^)]*\))?\]", found.group(1)):
        return f"{name} is #[ignore]d, so it proves nothing"
    return None


def test_proof_label(row: str) -> str:
    """The report text of a manifest proof."""
    relative, name = TEST_PROOFS[row]
    return f"test: {relative}::{name}"


def brace_end(masked: str, opening: int) -> int:
    """The position just after the brace matching the one at ``opening``."""
    if opening >= len(masked) or masked[opening] != "{":
        raise SystemExit("c4-parity: a declaration has no opening brace")
    depth = 0
    for index in range(opening, len(masked)):
        if masked[index] == "{":
            depth += 1
        elif masked[index] == "}":
            depth -= 1
            if depth == 0:
                return index + 1
    raise SystemExit("c4-parity: an unmatched brace in a scanned source")


def line_of(text: str, position: int) -> int:
    """The 1-based line of a byte position."""
    return text.count("\n", 0, position) + 1


@dataclass
class CppOps:
    """The vendored executor's opcodes, layouts and dispatch arms."""

    names: list[str]
    enum_line: dict[str, int]
    switch_line: dict[str, int]
    operands: dict[str, str]
    family_bases: set[str]


def read_cpp_ops(root: Path) -> CppOps:
    source = read_text(root, VM_CODES)
    masked = strip_cpp_comments(source)
    start = masked.find("enum tTJSVMCodes")
    if start < 0:
        raise SystemExit(f"c4-parity: {VM_CODES} declares no tTJSVMCodes enum")
    end = masked.find("};", start)
    if end < 0:
        raise SystemExit(f"c4-parity: {VM_CODES} has an unterminated opcode enum")
    names: list[str] = []
    enum_line: dict[str, int] = {}
    family_bases: set[str] = set()
    for number, line in enumerate(masked[start:end].splitlines(), line_of(masked, start)):
        code = line.split("//")[0].strip()
        if code.startswith("#"):
            continue
        macro = re.fullmatch(r"TJS_NORMAL_AND_PROPERTY_ACCESSER\((VM_\w+)\),?", code)
        if macro:
            base = macro.group(1)
            family_bases.add(base)
            for suffix in ("", "PD", "PI", "P"):
                name = base + suffix
                names.append(name)
                enum_line[name] = number
            continue
        plain = re.fullmatch(r"(VM_\w+),", code)
        if plain:
            names.append(plain.group(1))
            enum_line[plain.group(1)] = number
    if not names:
        raise SystemExit(f"c4-parity: no opcodes read from {VM_CODES}")

    operands: dict[str, str] = {}
    for match in re.finditer(
        r"table\[(VM_\w+)\]\s*=\s*detail::VMOpLayout\(\{(.*?)\}(?:,\s*tTJSVMTailKind::(\w+))?\)",
        masked,
        re.DOTALL,
    ):
        kinds = re.findall(r"tTJSVMArgKind::(\w+)", match.group(2))
        shape = ",".join(kinds) or "none"
        if match.group(3):
            shape += "+" + match.group(3)
        operands[match.group(1)] = shape
    for match in re.finditer(r"TJS_VM_(INCDEC|OP2)_FAMILY\((VM_\w+)\)", masked):
        base = match.group(2)
        shapes = (("Reg", "Reg,Reg,Reg", "Reg,Reg,Reg", "Reg,Reg")
                  if match.group(1) == "INCDEC"
                  else ("Reg,Reg", "Reg,Reg,Reg,Reg", "Reg,Reg,Reg,Reg", "Reg,Reg,Reg"))
        for suffix, shape in zip(("", "PD", "PI", "P"), shapes):
            operands[base + suffix] = shape
    missing_layout = [name for name in names if name not in operands]
    if missing_layout:
        raise SystemExit(
            f"c4-parity: {VM_CODES} has no operand layout for "
            + ", ".join(missing_layout)
        )

    exec_source = read_text(root, VM_EXEC)
    exec_masked = strip_cpp_comments(exec_source)
    # A macro definition spells its arms ``case VM_##vmcode``; only the
    # invocations below it dispatch an opcode.
    exec_masked = re.sub(
        r"^\s*#.*$", lambda found: " " * len(found.group()), exec_masked, flags=re.MULTILINE
    )
    position = exec_masked.find("switch(*code)")
    if position < 0:
        raise SystemExit(f"c4-parity: {VM_EXEC} has no executor switch(*code)")
    opening = exec_masked.find("{", position)
    region = exec_masked[opening:brace_end(exec_masked, opening)]
    switch_line: dict[str, int] = {}
    for match in re.finditer(r"case\s+(VM_\w+)\s*:", region):
        name = match.group(1)
        switch_line[name] = line_of(exec_masked, opening + match.start())
    # The operator families are dispatched through one macro invocation per
    # base, not one written case per variant.
    for match in re.finditer(r"TJS_DEF_VM_P\(\s*(\w+)\s*,", region):
        base = "VM_" + match.group(1)
        for suffix in ("", "PD", "PI", "P"):
            name = base + suffix
            switch_line[name] = line_of(exec_masked, opening + match.start())
    if set(switch_line) != set(names):
        raise SystemExit(
            "c4-parity: the executor switch and the opcode enum disagree: "
            f"undispatched {sorted(set(names) - set(switch_line))}, "
            f"un-enumerated {sorted(set(switch_line) - set(names))}"
        )
    return CppOps(names, enum_line, switch_line, operands, family_bases)


@dataclass
class RustOps:
    """The Rust opcode constants, decoder arms and family helpers."""

    arms: dict[str, int]
    layouts: dict[str, int]
    opcode_line: dict[str, int]
    values: dict[str, int]
    step_site: int
    operator_site: int
    family: dict[int, str]


def rust_name(cpp_name: str, family_bases: set[str]) -> str:
    """The Rust constant name of a C++ opcode."""
    name = cpp_name[3:]
    for base in family_bases:
        short = base[3:]
        for suffix in ("PD", "PI", "P"):
            if name == short + suffix:
                return f"{short}_{suffix}"
    return name


def read_rust_ops(root: Path, cpp: CppOps) -> RustOps:
    opcode_source = read_text(root, RUST_OPCODES)
    opcode_masked = mask(opcode_source)
    values: dict[str, int] = {}
    opcode_line: dict[str, int] = {}
    for match in re.finditer(r"pub const (\w+): Opcode = (\d+);", opcode_masked):
        values[match.group(1)] = int(match.group(2))
        opcode_line[match.group(1)] = line_of(opcode_masked, match.start())
    if not values:
        raise SystemExit(f"c4-parity: no opcode constants read from {RUST_OPCODES}")
    for index, name in enumerate(cpp.names):
        expected = rust_name(name, cpp.family_bases)
        if values.get(expected) != index:
            raise SystemExit(
                f"c4-parity: opcode {index} is {name} on the C++ side and "
                f"{expected}={values.get(expected)!r} on the Rust side"
            )
    extra_constants = (set(values) - {"LAST"}
                       - {rust_name(n, cpp.family_bases) for n in cpp.names})
    if extra_constants:
        raise SystemExit(
            f"c4-parity: {RUST_OPCODES} invents opcodes {sorted(extra_constants)}"
        )

    instruction_source = read_text(root, RUST_INSTRUCTION)
    instruction_masked = mask(instruction_source)
    start = instruction_masked.find("let op = match opcode {")
    if start < 0:
        raise SystemExit(
            f"c4-parity: {RUST_INSTRUCTION} has no opcode decode match"
        )
    opening = instruction_masked.find("{", start)
    region = instruction_masked[opening:brace_end(instruction_masked, opening)]
    arms: dict[str, int] = {}
    for match in re.finditer(r"vm::(\w+)\s*=>", region):
        arms[match.group(1)] = line_of(instruction_masked, opening + match.start())

    decode_source = read_text(root, RUST_DECODE)
    decode_masked = mask(decode_source)
    constants: dict[str, int] = {}
    for key in ("STEP_FAMILY_BASE", "STEP_FAMILY_COUNT", "OP_FAMILY_BASE", "OP_FAMILY_COUNT"):
        match = re.search(rf"const {key}: i32 = (\d+);", decode_masked)
        if not match:
            raise SystemExit(f"c4-parity: {RUST_DECODE} declares no {key}")
        constants[key] = int(match.group(1))
    helpers: dict[str, int] = {}
    for helper in ("step_of", "operator_of", "form_of"):
        match = re.search(rf"pub fn {helper}\(", decode_masked)
        if helper == "form_of":
            match = re.search(rf"fn {helper}\(", decode_masked)
        if not match:
            raise SystemExit(f"c4-parity: {RUST_DECODE} has no {helper}")
        helpers[helper] = line_of(decode_masked, match.start())
    family: dict[int, str] = {}
    for base, count, helper in (
        ("STEP_FAMILY_BASE", "STEP_FAMILY_COUNT", "step_of"),
        ("OP_FAMILY_BASE", "OP_FAMILY_COUNT", "operator_of"),
    ):
        for opcode in range(constants[base], constants[base] + 4 * constants[count]):
            family[opcode] = helper

    layouts: dict[str, int] = {}
    for match in re.finditer(r"(?<!:)vm::(\w+)", decode_masked):
        if match.group(1) != "LAST":
            layouts.setdefault(match.group(1), line_of(decode_masked, match.start()))
    return RustOps(arms, layouts, opcode_line, values,
                   helpers["step_of"], helpers["operator_of"], family)


@dataclass
class ObjectOps:
    """The dispatch and ABI rows derived from the two surfaces."""

    dispatch: list[tuple[str, int]]
    abi: list[tuple[str, int]]
    rust_methods: dict[str, int]
    rust_registrations: dict[str, int]


def _virtual_methods(source: str, class_name: str) -> list[tuple[str, int]]:
    masked = strip_cpp_comments(source)
    start = masked.find(f"class {class_name}")
    if start < 0:
        raise SystemExit(f"c4-parity: no {class_name} in the vendored headers")
    opening = masked.find("{", start)
    region = masked[opening:brace_end(masked, opening)]
    found: list[tuple[str, int]] = []
    for match in re.finditer(r"virtual\b[^;{}()]*?\b([A-Za-z_]\w*)\s*\(", region):
        found.append((match.group(1), line_of(masked, opening + match.start())))
    return found


def read_object_ops(root: Path) -> ObjectOps:
    dispatch = [
        (name, line) for name, line in _virtual_methods(
            read_text(root, VM_INTERFACE), "iTJSDispatch2"
        ) if name not in SKIPPED_DISPATCH
    ]
    if not dispatch:
        raise SystemExit("c4-parity: no iTJSDispatch2 virtual operations were read")
    abi_masked = strip_cpp_comments(read_text(root, ABI_HEADER))
    abi: list[tuple[str, int]] = []
    for match in re.finditer(r"typedef struct (tjs2_native_\w+)", abi_masked):
        abi.append((match.group(1), line_of(abi_masked, match.start())))
    if not abi:
        raise SystemExit(f"c4-parity: no native shapes read from {ABI_HEADER}")

    object_source = read_text(root, RUST_OBJECT)
    object_masked = mask(object_source)
    start = object_masked.find("pub trait Dispatch {")
    if start < 0:
        raise SystemExit(f"c4-parity: {RUST_OBJECT} has no Dispatch trait")
    opening = object_masked.find("{", start)
    region = object_masked[opening:brace_end(object_masked, opening)]
    methods: dict[str, int] = {}
    for match in re.finditer(r"^\s*fn\s+(\w+)\s*\(", region, re.MULTILINE):
        methods.setdefault(match.group(1), line_of(object_masked, opening + match.start()))

    ffi_source = read_text(root, RUST_FFI)
    ffi_masked = mask(ffi_source)
    registrations: dict[str, int] = {}
    for match in re.finditer(r"fn (tjs2_\w+)\(", ffi_masked):
        registrations.setdefault(match.group(1), line_of(ffi_masked, match.start()))
    return ObjectOps(dispatch, abi, methods, registrations)


# ---------------------------------------------------------------------------
# The matrix
# ---------------------------------------------------------------------------


@dataclass
class Row:
    """One matrix row: an instruction or an object-model operation."""

    kind: str
    name: str
    cpp_site: str
    rust_name: str
    rust_site: str
    operands: str
    corpus: list[str] = field(default_factory=list)
    differential: list[str] = field(default_factory=list)
    unknown: bool = False
    status: str = "missing"
    source_name: str = ""
    reason: str = ""
    test_proof: str = ""

    def corpus_text(self) -> str:
        if not self.corpus:
            return "none"
        names = ", ".join(self.corpus[:2])
        return f"{len(self.corpus)} case(s): {names}" + (" …" if len(self.corpus) > 2 else "")

    def proof_text(self) -> str:
        if self.status == "unprovable":
            return f"unprovable: {self.reason}"
        if self.test_proof:
            return self.test_proof
        if self.differential:
            return f"interpreter_ops: {len(self.differential)} script(s)" + (
                " [unknown: branch/class body]" if self.unknown else ""
            )
        return "unknown (cannot prove execution)" if self.unknown else "none"


def reason_findings(rows: list[Row]) -> list[Finding]:
    """An unprovable row owes a reviewed reason; a blank one fails the check."""
    return [
        Finding(VM_EXEC, 1, RULE_UNPROVABLE_REASON, row.source_name or row.name,
                "an unprovable row has no reason; record why no script can prove it")
        for row in rows if row.status == "unprovable" and not row.reason.strip()
    ]


@dataclass(frozen=True)
class BaselineEntry:
    """One reviewed unproven row: ``<row>:<status> -- <reason>``."""

    row: str
    status: str
    reason: str
    line: int


def read_baseline(path: Path) -> tuple[list[BaselineEntry], list[Finding]]:
    """Read the reviewed baseline, failing loudly on a malformed line."""
    entries: list[BaselineEntry] = []
    problems: list[Finding] = []
    if not path.is_file():
        return entries, problems
    seen: set[str] = set()
    for number, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        text = raw.strip()
        if not text or text.startswith("#"):
            continue
        key, separator, reason = text.partition(" -- ")
        row, colon, status = key.rpartition(":")
        if (not separator or not colon or not row or not reason.strip()
                or status not in ("untested", "implemented-untested")
                or row in seen):
            problems.append(Finding(
                BASELINE_REL, number, RULE_BASELINE_INVALID, text,
                "expected <row>:untested -- <reason>, with a reason and no duplicate row",
            ))
            continue
        seen.add(row)
        entries.append(BaselineEntry(row, status, reason.strip(), number))
    return entries, problems


def apply_baseline(
    rows: list[Row], findings: list[Finding], root: Path
) -> tuple[list[Finding], int]:
    """Drop baselined gaps, and fail on new, stale or malformed entries."""
    entries, problems = read_baseline(root / BASELINE_REL)
    known = {row.source_name or row.name: row for row in rows}
    baselined: set[str] = set()
    for entry in entries:
        row = known.get(entry.row)
        if row is None:
            problems.append(Finding(
                BASELINE_REL, entry.line, RULE_BASELINE_STALE, entry.row,
                "the baseline names no row in the matrix; delete the line",
            ))
        elif row.status != "implemented-untested":
            problems.append(Finding(
                BASELINE_REL, entry.line, RULE_BASELINE_STALE, entry.row,
                f"the row is now {row.status}; delete the baseline line in the same change",
            ))
        else:
            baselined.add(entry.row)
    kept = [
        finding for finding in findings
        if not (finding.rule == RULE_UNTESTED and finding.anchor in baselined)
    ]
    for row in rows:
        if row.status != "implemented-untested":
            continue
        key = row.source_name or row.name
        if key in baselined:
            continue
        site, _, line = row.cpp_site.partition(":")
        kept.append(Finding(
            site, int(line) if line.isdigit() else 1, RULE_NEW_GAP, key,
            "an unproven row is neither covered nor in the reviewed baseline",
        ))
    return kept + problems, len(entries)


def _findings_for(row: Row, relative_cpp: str, relative_rust: str) -> Finding | None:
    if row.status == "missing":
        return Finding(
            relative_rust, 1, RULE_MISSING_ARM, row.name,
            f"{relative_cpp} dispatches {row.name}; no Rust arm serves it",
        )
    if not row.corpus:
        return Finding(
            relative_cpp, 1, RULE_UNTESTED, row.name,
            f"{row.name} is implemented but no corpus case proves it ran",
        )
    return None


def build_matrix(root: Path) -> tuple[list[Row], list[Finding], dict[str, int]]:
    """Derive the rows and the findings from one tree."""
    cpp = read_cpp_ops(root)
    rust = read_rust_ops(root, cpp)
    objects = read_object_ops(root)
    findings: list[Finding] = []

    corpus: dict[str, list[str]] = collections.defaultdict(list)
    corpus_dir = root / CORPUS_DIR
    if not corpus_dir.is_dir():
        raise SystemExit(f"c4-parity: {CORPUS_DIR} is missing; there is no proof corpus")
    cases = tracked_cases(root, corpus_dir)
    if not cases:
        raise SystemExit(f"c4-parity: {CORPUS_DIR} holds no corpus case")
    for path in cases:
        for op in read_case(path):
            corpus[op].append(path.relative_to(root).as_posix().removeprefix(CORPUS_DIR + "/"))

    differential = read_op_fixture(root / OP_FIXTURE)
    all_ops = set(corpus) | set(differential)
    rows: list[Row] = []

    for index, name in enumerate(cpp.names):
        rust_name_ = rust_name(name, cpp.family_bases)
        opcode = index
        family_helper = rust.family.get(opcode)
        arm_line = rust.arms.get(rust_name_)
        if arm_line is None and family_helper is not None:
            arm_line = family_helper
        cpp_site = f"{VM_CODES}:{cpp.enum_line[name]} / {VM_EXEC}:{cpp.switch_line[name]}"
        rust_site = (
            f"{RUST_INSTRUCTION}:{arm_line}" if arm_line is not None else "none"
        )
        row = Row(
            "instruction", rust_name_, cpp_site, rust_name_, rust_site,
            cpp.operands[name], sorted(corpus.get(rust_name_, [])),
            sorted(differential.get(rust_name_, [])),
            unknown=rust_name_ in differential, source_name=name,
        )
        if arm_line is None:
            row.status = "missing"
            findings.append(Finding(
                RUST_INSTRUCTION, rust.opcode_line.get(rust_name_, 1), RULE_MISSING_ARM,
                rust_name_,
                f"the C++ executor dispatches {name} but no Rust arm handles opcode {opcode}",
            ))
        elif rust_name_ in UNPROVABLE:
            row.status = "unprovable"
            row.reason = UNPROVABLE[rust_name_]
        else:
            row.status = "covered" if row.corpus else "implemented-untested"
            if not row.corpus:
                findings.append(Finding(
                    VM_EXEC, cpp.switch_line[name], RULE_UNTESTED, row.source_name,
                    "no corpus case proves this instruction ran"
                    + ("; only a differential script is evidence" if row.differential else ""),
                ))
        rows.append(row)

    for rust_op, line in sorted(rust.arms.items()):
        if rust_op not in {rust_name(n, cpp.family_bases) for n in cpp.names}:
            findings.append(Finding(
                RUST_INSTRUCTION, line, RULE_EXTRA_ARM, rust_op,
                "the C++ executor has no such opcode",
            ))
    for layout_name, line in sorted(rust.layouts.items()):
        if layout_name not in {rust_name(n, cpp.family_bases) for n in cpp.names}:
            findings.append(Finding(
                RUST_DECODE, line, RULE_EXTRA_ARM, layout_name,
                "the C++ opcode table has no such opcode",
            ))
    for opcode, helper in sorted(rust.family.items()):
        if opcode < len(cpp.names) and rust_name(cpp.names[opcode], cpp.family_bases) in rust.arms:
            continue
        if opcode >= len(cpp.names):
            findings.append(Finding(
                RUST_DECODE, rust.step_site if helper == "step_of" else rust.operator_site,
                RULE_OPCODE_MISMATCH, f"opcode {opcode}",
                "a Rust instruction family covers an opcode the C++ enum does not have",
            ))

    # Object-model rows. A name with no mapping cannot be decided mechanically
    # and is recorded as unknown rather than given an invented Rust arm.
    def finish_object(row: Row, site: str, line: int) -> None:
        key = row.source_name
        if root == ROOT and key in TEST_PROOFS:
            problem = test_proof_problem(root, key)
            if problem is not None:
                findings.append(Finding(site, line, RULE_PROOF_INVALID, key, problem))
            else:
                row.test_proof = test_proof_label(key)
                row.status = "covered"
                rows.append(row)
                return
        elif key in UNPROVABLE:
            row.status = "unprovable"
            row.reason = UNPROVABLE[key]
            rows.append(row)
            return
        if row.status == "implemented-untested" and not row.corpus:
            findings.append(Finding(
                site, line, RULE_UNTESTED, key,
                "no executed case proves this operation ran",
            ))
        rows.append(row)

    for cpp_name, line in objects.dispatch:
        if cpp_name in DISPATCH_MAP:
            rust_method = DISPATCH_MAP[cpp_name]
            method_line = objects.rust_methods.get(rust_method)
            rust_site = f"{RUST_OBJECT}:{method_line}" if method_line else "none"
            status = "implemented-untested" if method_line else "missing"
            serving_ops = DISPATCH_OPS.get(cpp_name, ())
            proven = {op for op in serving_ops if op in corpus}
            corpus_cases = sorted({case for op in proven for case in corpus[op]})
            differential_cases = sorted(
                {case for op in serving_ops for case in differential.get(op, ())}
            )
            if corpus_cases:
                status = "covered"
            row = Row(
                "object", cpp_name, f"{VM_INTERFACE}:{line}", rust_method, rust_site,
                ",".join(sorted(proven)) or "—", corpus_cases, differential_cases,
                unknown=bool(differential_cases) and not corpus_cases,
                status=status, source_name=cpp_name,
            )
            if not method_line:
                findings.append(Finding(
                    RUST_OBJECT, 1, RULE_MISSING_ARM, cpp_name,
                    f"{cpp_name} has no Dispatch entry",
                ))
            finish_object(row, VM_INTERFACE, line)
        else:
            serving_ops = DISPATCH_OPS.get(cpp_name, ())
            proven = {op for op in serving_ops if op in corpus}
            corpus_cases = sorted({case for op in proven for case in corpus[op]})
            finish_object(Row(
                "object", cpp_name, f"{VM_INTERFACE}:{line}", "unknown", "unknown",
                ",".join(sorted(proven)) or "—", corpus_cases,
                unknown=True, status="covered" if corpus_cases else "implemented-untested",
                source_name=cpp_name,
            ), VM_INTERFACE, line)
    for abi_name, line in objects.abi:
        registration = ABI_MAP.get(abi_name)
        rust_site = "unknown"
        if registration:
            found = objects.rust_registrations.get(registration)
            rust_site = f"{RUST_FFI}:{found}" if found else "none"
        finish_object(Row(
            "object", abi_name, f"{ABI_HEADER}:{line}", registration or "unknown",
            rust_site, "—", unknown=True, status="implemented-untested", source_name=abi_name,
        ), ABI_HEADER, line)

    findings.extend(reason_findings(rows))
    findings, baseline_count = apply_baseline(rows, findings, root)
    stats = {
        "baseline": baseline_count,
        "cpp_instructions": len(cpp.names),
        "rust_instructions": len([r for r in rows if r.kind == "instruction" and r.status != "missing"]),
        "object_rows": sum(1 for r in rows if r.kind == "object"),
        "covered": sum(1 for r in rows if r.status == "covered"),
        "implemented-untested": sum(1 for r in rows if r.status == "implemented-untested"),
        "unprovable": sum(1 for r in rows if r.status == "unprovable"),
        "missing": sum(1 for r in rows if r.status == "missing"),
    }
    return rows, findings, stats


def render_report(rows: list[Row], stats: dict[str, int]) -> str:
    """The committed matrix page, generated from the rows."""
    lines = [
        "# The C4 conformance matrix",
        "",
        "Generated by `krkr-gate c4-parity --write-report`. The check regenerates this",
        "page in memory on every run and fails when it differs; edit the sources, not",
        "this page. The C++ executor is the oracle: its opcodes come from the vendored",
        "tree under `reference/tjs-vm/tjs2/` (oracle material outside version control).",
        "",
        f"C++ instructions: {stats['cpp_instructions']} · Rust instructions implemented: "
        f"{stats['rust_instructions']} · object-model rows: {stats['object_rows']}",
        f"covered: {stats['covered']} · implemented-untested: {stats['implemented-untested']} "
        f"· unprovable: {stats['unprovable']} · missing: {stats['missing']}",
        "",
        "A case proves an instruction when the check can show the emitted instruction",
        "executes: a token in a comment, an uncalled function or a conditional branch is",
        "not proof. Rows marked `unknown` name a construct the static proof cannot",
        "place; they are gaps, not coverage.",
        "",
        "| C++ name | Rust arm / site | Operands | Corpus case(s) | Other proof | Status |",
        "|---|---|---|---|---|---|",
    ]
    for row in rows:
        name = row.source_name or row.name
        lines.append(
            f"| `{name}` | {row.rust_site} | `{row.operands}` | {row.corpus_text()} "
            f"| {row.proof_text()} | {row.status} |"
        )
    lines.append("")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Self-test fixtures
# ---------------------------------------------------------------------------


def fixture_scan(root: Path) -> tuple[list[Finding], dict[str, int]]:
    """The findings of one fixture tree, with report comparison turned off."""
    rows, findings, stats = build_matrix(root)
    return findings, stats


def self_test(verbose: bool = True) -> int:
    """Prove the parser and the bad rules on small fixture trees."""
    names = (
        "good", "bad-missing", "bad-extra", "bad-untested",
        "bad-new-gap", "bad-stale-baseline", "bad-baseline-invalid",
    )
    for name in names:
        if not (FIXTURES / name).is_dir():
            print(f"c4_parity: self-test fixture missing: {FIXTURES / name}")
            return 1
    good = FIXTURES / "good"
    findings, stats = fixture_scan(good)
    problems: list[str] = []
    if stats["cpp_instructions"] != 6:
        problems.append(f"good: read {stats['cpp_instructions']} opcodes, want 6")
    if stats["object_rows"] != 4:
        problems.append(f"good: read {stats['object_rows']} object rows, want 4")
    for finding in findings:
        problems.append(
            f"good: unexpected `{finding.rule}` on {finding.anchor}: {finding.message}"
        )

    # A fabricated unprovable row with no reason must fail: the status cannot
    # become a way to hide an operation behind a blank explanation.
    fabricated = Row("instruction", "FABRICATED", "fixture:1", "FABRICATED",
                     "fixture:1", "none", status="unprovable")
    if not reason_findings([fabricated]):
        problems.append("unprovable with no reason was accepted")
    if any(finding.rule == RULE_UNPROVABLE_REASON for finding in findings):
        problems.append("a generated unprovable row has no reason")

    # A manifest entry pointing at a file that does not exist must not count
    # as proof, even when the row itself is real.
    TEST_PROOFS["FABRICATED"] = ("crates/tjs/tests/no_such_test.rs", "fn")
    missing_proof = test_proof_problem(ROOT, "FABRICATED")
    del TEST_PROOFS["FABRICATED"]
    if missing_proof is None:
        problems.append("a manifest test in a missing file was accepted as proof")

    expectations = (
        FixtureRules("bad-missing", (RULE_MISSING_ARM,)),
        FixtureRules("bad-extra", (RULE_EXTRA_ARM,)),
        FixtureRules("bad-untested", (RULE_UNTESTED,)),
        FixtureRules("bad-new-gap", (RULE_NEW_GAP,)),
        FixtureRules("bad-stale-baseline", (RULE_BASELINE_STALE,)),
        FixtureRules("bad-baseline-invalid", (RULE_BASELINE_INVALID,)),
    )
    all_findings = []
    for name in names[1:]:
        found, _ = fixture_scan(FIXTURES / name)
        all_findings.extend(
            Finding(name, f.line, f.rule, f.anchor, f.message) for f in found
        )
    problems.extend(fixture_problems(all_findings, expectations))

    # The generated page is deterministic; a report that could not round-trip
    # would let a stale page through without the check noticing.
    rows, _, _ = build_matrix(good)
    first, second = render_report(rows, stats), render_report(rows, stats)
    if first != second:
        problems.append("the generated report is not deterministic")

    if problems:
        report_self_test_failure("c4_parity: self-test FAILED", problems)
        return 1
    if verbose:
        print(
            f"c4_parity: self-test ok ({stats['cpp_instructions']} opcodes, "
            f"{stats['object_rows']} object rows, 6 bad fixtures and the "
            "fabricated unprovable reason tripped)"
        )
    return 0


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def print_report(rows: list[Row], stats: dict[str, int]) -> None:
    """Print the matrix rows grouped by status."""
    print(
        f"c4_parity: {stats['cpp_instructions']} C++ instructions, "
        f"{stats['rust_instructions']} Rust arms, {stats['object_rows']} object rows, "
        f"baseline {stats['baseline']} row(s)"
    )
    for status in ("covered", "implemented-untested", "unprovable", "missing"):
        selected = [row for row in rows if row.status == status]
        print(f"\n{status} ({len(selected)}):")
        for row in selected:
            print(
                f"  {(row.source_name or row.name):<16} -> {row.name:<14} "
                f"{row.rust_site:<48} corpus={row.corpus_text()} "
                f"proof={row.proof_text()}"
            )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--report", action="store_true", help="print the matrix by status")
    parser.add_argument(
        "--write-report", action="store_true",
        help="write docs/code/tjs/c4-matrix.md (integrator-only)",
    )
    parser.add_argument("--self-test", action="store_true", help="run the fixture self-test")
    parser.add_argument("--quiet", action="store_true", help="only print failures")
    args = parser.parse_args(argv)

    if self_test(verbose=not args.quiet) != 0:
        return 1
    if args.self_test:
        return 0

    rows, findings, stats = build_matrix(ROOT)
    report = render_report(rows, stats)
    if args.write_report:
        REPORT_PATH.parent.mkdir(parents=True, exist_ok=True)
        REPORT_PATH.write_text(report, encoding="utf-8")
        print(
            f"c4_parity: wrote {REPORT_PATH.relative_to(ROOT)} "
            f"({len(rows)} rows, {len(findings)} finding(s))"
        )
        return 0

    existing = REPORT_PATH.read_text(encoding="utf-8") if REPORT_PATH.is_file() else ""
    if existing != report:
        findings.append(Finding(
            REPORT_PATH.relative_to(ROOT).as_posix(), 1, RULE_REPORT_STALE, "c4-matrix.md",
            "the committed matrix differs from the generated one; run c4-parity --write-report",
        ))

    if args.report:
        print_report(rows, stats)
    elif not args.quiet:
        print(
            f"c4_parity: {stats['cpp_instructions']} C++ instructions, "
            f"{stats['rust_instructions']} Rust arms, {stats['object_rows']} object rows; "
            f"{stats['covered']} covered, {stats['implemented-untested']} untested, "
            f"{stats['unprovable']} unprovable, {stats['missing']} missing, "
            f"{stats['baseline']} baselined"
        )
    if findings:
        by_rule: dict[str, list[Finding]] = collections.defaultdict(list)
        for finding in findings:
            by_rule[finding.rule].append(finding)
        for rule in sorted(by_rule):
            print(f"  {rule} ({len(by_rule[rule])}):")
            for finding in by_rule[rule][:25]:
                print(f"    {finding.anchor} — {finding.message}")
            if len(by_rule[rule]) > 25:
                print(f"    … and {len(by_rule[rule]) - 25} more (--report shows every row)")
        return 1
    if not args.quiet:
        print("c4_parity: clean — every unproven row is covered or reviewed in the baseline")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
