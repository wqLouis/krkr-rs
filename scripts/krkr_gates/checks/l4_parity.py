#!/usr/bin/env python3
"""The VM surface and the VM capabilities, against the reference's own modules.

``surface-lock`` locks what *we* registered; ``native-parity`` and
``plugin-parity`` diff the classes the reference's ``cpp/core`` tree registers.
Neither has an opinion about the TJS2 VM's own surface or about the capabilities
a script can rely on, so a capability that does not exist could be reported as
done and nothing failed: a ``TJS2100`` compiled storage was refused by name in
``crates/compat/src/natives/scripts.rs`` while the scripting column read
complete, and a game then failed to start.

This check is the denominator.  It derives three lists from the reference and
diffs each against ours:

* **the class surface** — every ``TJS_BEGIN_NATIVE_MEMBERS(<Class>)`` block in
  ``reference/…/cpp/core/tjs2/``, its
  ``TJS_BEGIN_NATIVE_METHOD_DECL``/``TJS_BEGIN_NATIVE_PROP_DECL``/
  ``TJS_BEGIN_NATIVE_CONSTRUCTOR_DECL``/``TJS_DECL_EMPTY_FINALIZE_METHOD``
  entries with their kind, arity, static-vs-instance flag and ``file:line``,
  and the place ``tjs.cpp`` registers each class object at (which is how
  ``Math.RandomGenerator`` is a class of its own).  Compared with the surface
  dump ``cargo test -p compat --test runtime_surface`` writes — the members the
  VM actually dispatches against.
* **the message table** — every ``TJS_MSG_DECL(<Id>, TJS_W("<text>"))`` in
  ``reference/…/cpp/core/tjs2/tjsError.h``.  Compared with the registered ids
  and their default texts in ``crates/tjs/src/vm/runtime/message.rs``.
* **the capabilities** — the facilities the reference's own modules provide,
  each named with the file and the symbol that proves it.  Compared with
  ``docs/vm/capabilities.toml``, the manifest that records for every capability
  whether this tree has it, which test proves it, and — when it does not — the
  entry point that refuses it.

The manifest is what makes a claim checkable: one row per capability, and for a
supported row one ``#[test] fn capability_<id>`` that drives the real entry and
asserts an observed value.  A row whose test is missing, or ``#[ignore]``d, is a
finding: a capability with no executed proof is a claim, not a capability.  A
row recorded unsupported is a finding too — that is the gap this check counts —
and its ``refused_by`` site must still refuse, so the annotation cannot outlive
the code it cites.

Findings
--------
``l4-class-missing``            a reference class is absent from our dump
``l4-member-missing``           a reference member is absent from our dump
``l4-message-missing``          a reference message id is not registered
``l4-message-differs``          a registered id reads a different default text
``l4-message-unreadable``       a message entry the reader cannot resolve
``l4-capability-unrecorded``    a reference capability has no manifest row
``l4-capability-unknown``       a manifest row names no reference capability
``l4-capability-incomplete``    a row is missing a field the manifest needs
``l4-capability-test-missing``  a row names a test its file does not declare
``l4-capability-test-ignored``  a row's test is ``#[ignore]``d
``l4-capability-unsupported``   a row records a capability this tree lacks
``l4-capability-refusal-stale`` a row's ``refused_by`` site no longer refuses
``l4-capability-citation``      a row's reference citation does not resolve
``l4-reference-drift``          the extraction is not the committed record

The reference's **extra** members and messages — names we have that the
reference does not — are printed in the report as information, not as findings:
this check's contract is that no reference capability is missing, and
``native-parity`` owns the invented-surface verdict where it applies.

Everything is compared against a committed record
-------------------------------------------------
``docs/vm/reference_surface.json`` is the extracted reference surface as it was
reviewed.  A reference checkout that has moved (a class or member added, a
message reworded, a proof relocated) is a ``l4-reference-drift`` finding until
``--update`` rewrites the record, so the denominator moves only deliberately.
``--update`` never touches the manifest: a capability row is a reviewed claim
about this tree, not a derived value.

Usage
-----
    uv run --project scripts krkr-gate l4-parity
    uv run --project scripts krkr-gate l4-parity --no-doc      # skip the report
    uv run --project scripts krkr-gate l4-parity --update      # refresh the record
    uv run --project scripts krkr-gate l4-parity --update-allow # refresh the allowlist
    uv run --project scripts krkr-gate l4-parity --self-test   # fixture self-test
    uv run --project scripts krkr-gate l4-parity --quiet       # only failures
"""

from __future__ import annotations

import argparse
import datetime
import json
import re
import sys
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

from ..common import ALLOWLISTS_DIR, REPO_ROOT, reference_citation, reference_root
from ..framework import (
    Finding,
    load_keyed_allowlist,
    print_stale,
    report_self_test_failure,
    stale_keys,
)

ROOT = REPO_ROOT
FIXTURES = ROOT / "scripts" / "fixtures" / "l4_parity"
RECORD_PATH = ROOT / "docs" / "vm" / "reference_surface.json"
REPORT_PATH = ROOT / "docs" / "vm" / "l4_parity.md"
MANIFEST_PATH = ROOT / "docs" / "vm" / "capabilities.toml"
MESSAGE_PATH = ROOT / "crates" / "tjs" / "src" / "vm" / "runtime" / "message.rs"
RUNTIME_DUMP = ROOT / "target" / "runtime_surface.json"
ALLOWLIST_PATH = ALLOWLISTS_DIR / "l4_parity_allow.txt"

#: The reference directory the class surface is read from, under the checkout.
TJS2_DIR = "cpp/core/tjs2"

#: The registrations ``tjs.cpp`` performs, which place a class object.
REGISTRATION_FILE = "cpp/core/tjs2/tjs.cpp"

#: The file the message table is declared in.
MESSAGE_FILE = "cpp/core/tjs2/tjsError.h"

#: The allowlist accepts a missing *class member* only, and only as a reviewed
#: divergence (D36).  A message or a capability is never allowlisted: a missing
#: one is a gap, and a gap is what this check exists to count.
ALLOWLIST_HEADER = (
    "# l4-parity allowlist: reference members this tree does not have, each a\n"
    "# reviewed divergence with its reason.  One `Class.member` per line.\n"
    "# Messages and capabilities are never allowlisted.\n"
    "# Refresh after an intentional change with:\n"
    "#   uv run --project scripts krkr-gate l4-parity --update-allow\n"
    "# A stale entry fails the check.\n"
)


# ---------------------------------------------------------------------------
# Findings
# ---------------------------------------------------------------------------

RULE_CLASS_MISSING = "l4-class-missing"
RULE_MEMBER_MISSING = "l4-member-missing"
RULE_MESSAGE_MISSING = "l4-message-missing"
RULE_MESSAGE_DIFFERS = "l4-message-differs"
RULE_MESSAGE_UNREADABLE = "l4-message-unreadable"
RULE_CAPABILITY_UNRECORDED = "l4-capability-unrecorded"
RULE_CAPABILITY_UNKNOWN = "l4-capability-unknown"
RULE_CAPABILITY_INCOMPLETE = "l4-capability-incomplete"
RULE_CAPABILITY_TEST_MISSING = "l4-capability-test-missing"
RULE_CAPABILITY_TEST_IGNORED = "l4-capability-test-ignored"
RULE_CAPABILITY_UNSUPPORTED = "l4-capability-unsupported"
RULE_CAPABILITY_REFUSAL_STALE = "l4-capability-refusal-stale"
RULE_CAPABILITY_CITATION = "l4-capability-citation"
RULE_REFERENCE_DRIFT = "l4-reference-drift"


# ---------------------------------------------------------------------------
# The reference capabilities
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Proof:
    """A file and the symbol in it that proves a capability exists."""

    path: str
    pattern: str


@dataclass(frozen=True)
class Capability:
    """One capability the reference's own modules provide."""

    id: str
    proofs: tuple[Proof, ...]


#: Every capability the reference's TJS2 modules provide, each proved by the
#: module that provides it.  A capability the reference offers and this table
#: misses is invisible to the check, so the table names the modules themselves —
#: the compiler, the loader, the serializers, the disassembler — rather than the
#: features this tree happens to have.  A proof that stops matching stops the
#: run instead of quietly shrinking the denominator.
REFERENCE_CAPABILITIES: tuple[Capability, ...] = (
    Capability(
        "text_script",
        (
            Proof("cpp/core/tjs2/tjsLex.cpp", "tTJSLexicalAnalyzer::tTJSLexicalAnalyzer"),
            Proof("cpp/core/tjs2/tjsScriptBlock.cpp", "tTJSScriptBlock::Compile"),
        ),
    ),
    Capability(
        "bytecode_script",
        (
            Proof("cpp/core/tjs2/tjsByteCodeLoader.cpp", "tTJSByteCodeLoader::IsTJS2ByteCode"),
            Proof("cpp/core/tjs2/tjsByteCodeLoader.cpp", "tTJSByteCodeLoader::ReadByteCode"),
        ),
    ),
    Capability(
        "eval_expression",
        (
            Proof("cpp/core/tjs2/tjs.cpp", "tTJS::EvalExpression"),
            Proof("cpp/core/tjs2/tjsScriptBlock.cpp", "bool isexpression"),
        ),
    ),
    Capability(
        "class_definition",
        (
            Proof("cpp/core/tjs2/bison/tjs.y", '"class" T_SYMBOL'),
            Proof("cpp/core/tjs2/tjsInterCodeExec.cpp", "ctClass"),
        ),
    ),
    Capability(
        "context_object",
        (
            Proof("cpp/core/tjs2/tjsInterCodeGen.cpp", "T_INCONTEXTOF"),
            Proof("cpp/core/tjs2/tjsInterCodeExec.cpp", "VM_CHGTHIS"),
        ),
    ),
    Capability(
        "exception_trace",
        (
            Proof("cpp/core/tjs2/tjsError.cpp", "eTJSScriptError::AddTrace"),
            Proof("cpp/core/tjs2/tjsException.cpp", "trace_name"),
        ),
    ),
    Capability(
        "octet_pack",
        (
            Proof("cpp/core/tjs2/tjsOctPack.cpp", "TJSOctetPack"),
            Proof("cpp/core/tjs2/tjsOctPack.cpp", "TJSOctetUnpack"),
        ),
    ),
    Capability(
        "binary_struct",
        (Proof("cpp/core/tjs2/tjsBinarySerializer.cpp", "tTJSBinarySerializer"),),
    ),
    Capability(
        "text_struct",
        (
            Proof("cpp/core/tjs2/tjsDictionary.cpp", "SaveStructuredData"),
            Proof("cpp/core/tjs2/tjsArray.cpp", "SaveStructuredData"),
        ),
    ),
    Capability(
        "regexp",
        (
            Proof("cpp/core/tjs2/tjsRegExp.cpp", "tTJSNC_RegExp::tTJSNC_RegExp"),
            Proof("cpp/core/tjs2/tjsRegExp.cpp", "tTJSNC_RegExp::GetResultArray"),
        ),
    ),
    Capability(
        "date",
        (
            Proof("cpp/core/tjs2/tjsDate.cpp", "tTJSNC_Date::tTJSNC_Date"),
            Proof("cpp/core/tjs2/tjsDateParser.cpp", "tTJSDateParser::tTJSDateParser"),
        ),
    ),
    Capability(
        "random",
        (
            Proof(
                "cpp/core/tjs2/tjsRandomGenerator.cpp",
                "tTJSNC_RandomGenerator::tTJSNC_RandomGenerator",
            ),
        ),
    ),
    Capability(
        "message_table",
        (Proof("cpp/core/tjs2/tjsMessage.cpp", "tTJSMessageMapper"),),
    ),
    Capability(
        "encodings",
        (
            Proof("cpp/core/base/TextStream.cpp", "checkTextEncoding"),
            Proof("cpp/core/base/TextStream.cpp", "raw[0] == 0xFE && raw[1] == 0xFE"),
        ),
    ),
    Capability(
        "disassemble",
        (Proof("cpp/core/tjs2/tjsDisassemble.cpp", "tTJSInterCodeContext::Disassemble"),),
    ),
)


#: The capability table the self-test's fixture reference proves.  The self-test
#: exercises the extractor and every rule over a small tree; the run itself uses
#: :data:`REFERENCE_CAPABILITIES`, whose proofs must resolve in the reference
#: checkout or the run stops.
FIXTURE_CAPABILITIES: tuple[Capability, ...] = (
    Capability(
        "text_script",
        (
            Proof("cpp/core/tjs2/tjsLex.cpp", "tTJSLexicalAnalyzer::tTJSLexicalAnalyzer"),
            Proof("cpp/core/tjs2/tjsScriptBlock.cpp", "tTJSScriptBlock::Compile"),
        ),
    ),
    Capability(
        "bytecode_script",
        (
            Proof("cpp/core/tjs2/tjsByteCodeLoader.cpp", "tTJSByteCodeLoader::IsTJS2ByteCode"),
            Proof("cpp/core/tjs2/tjsByteCodeLoader.cpp", "tTJSByteCodeLoader::ReadByteCode"),
        ),
    ),
    Capability(
        "message_table",
        (Proof("cpp/core/tjs2/tjsMessage.cpp", "tTJSMessageMapper"),),
    ),
    Capability(
        "disassemble",
        (Proof("cpp/core/tjs2/tjsDisassemble.cpp", "tTJSInterCodeContext::Disassemble"),),
    ),
)


# ---------------------------------------------------------------------------
# Result shapes
# ---------------------------------------------------------------------------


@dataclass
class Member:
    """One reference member of a native class."""

    name: str
    kind: str
    is_static: bool
    arity: int
    hidden: bool = False
    readable: bool = False
    writable: bool = False
    line: int = 0

    def record(self, file: str) -> dict[str, object]:
        """The member as the committed record stores it."""
        entry: dict[str, object] = {
            "name": self.name,
            "kind": self.kind,
            "static": self.is_static,
            "arity": self.arity,
            "file": file,
            "line": self.line,
        }
        if self.kind == "property":
            entry["readable"] = self.readable
            entry["writable"] = self.writable
        if self.hidden:
            entry["hidden"] = True
        return entry


@dataclass
class Surface:
    """The reference surface the check derives."""

    classes: dict[str, list[Member]] = field(default_factory=dict)
    class_files: dict[str, str] = field(default_factory=dict)
    messages: dict[str, str] = field(default_factory=dict)
    capabilities: dict[str, list[str]] = field(default_factory=dict)
    unrecoverable: list[str] = field(default_factory=list)

    def member_total(self) -> int:
        """The number of reference members over every class."""
        return sum(len(members) for members in self.classes.values())

    def record(self) -> dict[str, object]:
        """The surface in the form the committed record stores."""
        return {
            "classes": {
                name: [member.record(self.class_files[name]) for member in members]
                for name, members in sorted(self.classes.items())
            },
            "messages": dict(sorted(self.messages.items())),
            "capabilities": {
                name: cites for name, cites in sorted(self.capabilities.items())
            },
        }


# ---------------------------------------------------------------------------
# A C++ source reader: comments out, literals kept, offsets preserved
# ---------------------------------------------------------------------------


def mask_comments(text: str) -> str:
    """Blank C++ comments, keeping every other byte and every newline.

    A member's name is a macro argument and a message's text is a string
    literal, so a literal must survive; a commented-out declaration must not be
    read as surface.  The result has the same length as ``text``, so byte offsets
    and line numbers stay valid.
    """
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c in "\"'":
            quote = c
            j = i + 1
            while j < n:
                if text[j] == "\\":
                    j += 2
                elif text[j] == quote:
                    j += 1
                    break
                else:
                    j += 1
            out.append(text[i:j])
            i = j
        elif c == "/" and i + 1 < n and text[i + 1] == "/":
            j = text.find("\n", i)
            if j == -1:
                j = n
            out.append(" " * (j - i))
            i = j
        elif c == "/" and i + 1 < n and text[i + 1] == "*":
            j = text.find("*/", i + 2)
            j = n if j == -1 else j + 2
            out.append("\n" * text.count("\n", i, j))
            i = j
        else:
            out.append(c)
            i += 1
    return "".join(out)


def line_of(text: str, offset: int) -> int:
    """The 1-based line of ``offset`` in ``text``."""
    return text.count("\n", 0, offset) + 1


_ARITY = re.compile(r"numparams\s*(<|<=)\s*(\d+)")


def minimum_arity(body: str) -> int:
    """The fewest parameters a reference member's body accepts.

    The reference rejects a short argument list with ``numparams < N`` and
    ``numparams <= N``; the smallest such guard is the minimum the member takes,
    and a body with no guard takes none.  The maximum is not visible this way
    and is not recorded.
    """
    smallest: int | None = None
    for match in _ARITY.finditer(body):
        value = int(match.group(2)) + (1 if match.group(1) == "<=" else 0)
        smallest = value if smallest is None else min(smallest, value)
    return smallest if smallest is not None else 0


_MEMBERS_BEGIN = re.compile(
    r"TJS_BEGIN_NATIVE_MEMBERS\s*\(\s*(?:/\*[^*]*\*/\s*)?([A-Za-z_]\w*)\s*\)"
)
_METHOD_BEGIN = re.compile(
    r"TJS_BEGIN_NATIVE_METHOD_DECL\s*\(\s*(?:/\*[^*]*\*/\s*)?([A-Za-z_]\w*)\s*\)"
)
_PROP_BEGIN = re.compile(r"TJS_BEGIN_NATIVE_PROP_DECL\s*\(\s*([A-Za-z_]\w*)\s*\)")
_CTOR_BEGIN = re.compile(
    r"TJS_BEGIN_NATIVE_CONSTRUCTOR_DECL(?:_NO_INSTANCE)?\s*\(([^)]*)\)"
)
_FINALIZE = re.compile(r"TJS_DECL_EMPTY_FINALIZE_METHOD")
_MEMBERS_END = "TJS_END_NATIVE_MEMBERS"


@dataclass(frozen=True)
class Closing:
    """Where a member declaration closes, and what the closing macro says."""

    end: int
    is_static: bool
    hidden: bool
    found: bool


def declaration_end(text: str, start: int, name: str, family: str) -> Closing:
    """The end of a member declaration, from its closing macro.

    ``family`` is ``METHOD`` or ``PROP``; the closing macro is
    ``TJS_END_NATIVE_<family>_DECL(name)`` with an optional ``STATIC_`` and — for
    a method — an optional ``HIDDEN_``.  A declaration with no closing macro ends
    at the end of its class block, which is reported as unfound so the caller can
    treat the body as incomplete rather than silently reading the next member.
    """
    pattern = re.compile(
        r"TJS_END_NATIVE_(STATIC_)?(HIDDEN_)?"
        + family
        + r"_DECL(?:_INT)?\s*\(\s*(?:/\*[^*]*\*/\s*)?"
        + re.escape(name)
        + r"\s*\)"
    )
    match = pattern.search(text, start)
    if match is None:
        return Closing(len(text), False, False, False)
    return Closing(match.start(), bool(match.group(1)), bool(match.group(2)), True)


def read_class_surface(path: Path, text: str) -> tuple[dict[str, list[Member]], list[str]]:
    """Every native class block in one reference source, with its members.

    The block's own macro argument is the class's TJS name; ``tjs.cpp`` decides
    where the class object is registered, which is a separate step.
    """
    classes: dict[str, list[Member]] = {}
    unrecoverable: list[str] = []
    for begin in _MEMBERS_BEGIN.finditer(text):
        name = begin.group(1)
        start = begin.end()
        end = text.find(_MEMBERS_END, start)
        body = text[start : end if end != -1 else len(text)]
        members: list[Member] = []
        seen: set[str] = set()

        for match in _METHOD_BEGIN.finditer(body):
            member = match.group(1)
            if member in seen:
                continue
            closing = declaration_end(body, match.end(), member, "METHOD")
            if not closing.found:
                unrecoverable.append(f"{name}.{member}: no closing method macro")
                continue
            seen.add(member)
            members.append(
                Member(
                    name=member,
                    kind="method",
                    is_static=closing.is_static,
                    arity=minimum_arity(body[match.end() : closing.end]),
                    hidden=closing.hidden,
                    line=line_of(text, start + match.start()),
                )
            )

        for match in _PROP_BEGIN.finditer(body):
            member = match.group(1)
            if member in seen:
                continue
            closing = declaration_end(body, match.end(), member, "PROP")
            if not closing.found:
                unrecoverable.append(f"{name}.{member}: no closing property macro")
                continue
            seen.add(member)
            chunk = body[match.start() : closing.end]
            members.append(
                Member(
                    name=member,
                    kind="property",
                    is_static=closing.is_static,
                    arity=0,
                    readable="TJS_BEGIN_NATIVE_PROP_GETTER" in chunk,
                    writable="TJS_BEGIN_NATIVE_PROP_SETTER" in chunk,
                    line=line_of(text, start + match.start()),
                )
            )

        constructors = list(_CTOR_BEGIN.finditer(body))
        if constructors and name not in seen:
            seen.add(name)
            first = constructors[0]
            closing = declaration_end(body, first.end(), name, "CONSTRUCTOR")
            arity = minimum_arity(body[first.end() : closing.end] if closing.found else body[first.end() :])
            members.append(
                Member(
                    name=name,
                    kind="constructor",
                    is_static=closing.is_static,
                    arity=arity,
                    line=line_of(text, start + first.start()),
                )
            )

        finalize = _FINALIZE.search(body)
        if finalize is not None and "finalize" not in seen:
            seen.add("finalize")
            members.append(
                Member(
                    name="finalize",
                    kind="method",
                    is_static=False,
                    arity=0,
                    line=line_of(text, start + finalize.start()),
                )
            )

        if not members:
            unrecoverable.append(f"{name}: the block declares no member this reader sees")
        classes.setdefault(name, []).extend(members)
    return classes, unrecoverable


_CREATE = re.compile(r"\b(\w+)\s*=\s*(?:(\w+)\s*=\s*)?new\s+(tTJS\w+?)\s*\(")
_PROPSET_CLASS = re.compile(
    r"\b(\w+)\s*->\s*PropSet\s*\(\s*TJS_MEMBERENSURE\s*,\s*TJS_W\(\"([^\"]+)\"\)\s*,"
    r"\s*nullptr\s*,\s*&val\s*,\s*(\w+)\s*\)"
)


def class_from_type(name: str) -> str:
    """The TJS class name a C++ native-class type constructs.

    ``tTJSNC_Date`` is ``Date`` and ``tTJSArrayClass`` is ``Array``; both
    spellings introduce a class object in the reference's own construction.
    """
    rest = name
    if rest.startswith("tTJS"):
        rest = rest[len("tTJS") :]
    if rest.startswith("NC_"):
        rest = rest[len("NC_") :]
    if rest.endswith("Class"):
        rest = rest[: -len("Class")]
    return rest


def read_class_places(
    text: str,
) -> tuple[dict[str, str], list[tuple[str, str, int]], list[str]]:
    """Where the global object's construction registers each class object.

    A class registered on the global object is read by its own name; one
    registered on another class object is named ``<Owner>.<Member>``, which is
    how ``Math.RandomGenerator`` is a class of its own *and* a member of
    ``Math``.  Both the registration and the object it stores are the
    reference's own literals, so a registration this reader cannot place is
    reported rather than dropped.
    """
    events: list[tuple[int, str, tuple[str | None, ...]]] = []
    for match in _CREATE.finditer(text):
        events.append((match.start(), "create", match.groups()))
    for match in _PROPSET_CLASS.finditer(text):
        events.append((match.start(), "propset", match.groups()))
    events.sort()

    bindings: dict[str, str] = {}
    created: str | None = None
    places: dict[str, str] = {}
    nested: list[tuple[str, str, int]] = []
    unrecoverable: list[str] = []
    for offset, kind, groups in events:
        if kind == "create":
            outer, inner, type_name = (str(group) for group in groups)
            cls = class_from_type(type_name)
            created = cls
            bindings[outer] = cls
            if inner != "None":
                bindings[inner] = cls
            continue
        owner, member, _objthis = (str(group) for group in groups)
        if created is None:
            unrecoverable.append(f"{owner}.{member}: registered before any class object")
            continue
        if owner == "Global":
            place = member
        else:
            owner_class = bindings.get(owner)
            if owner_class is None:
                unrecoverable.append(f"{owner}.{member}: the owner is not a class object")
                continue
            place = f"{owner_class}.{member}"
            nested.append((owner_class, member, line_of(text, offset)))
        if place != created:
            places[created] = place
    return places, nested, unrecoverable


_MESSAGE_DECL = re.compile(
    r"TJS_MSG_DECL\(\s*(\w+)\s*,\s*TJS_W\(((?:\"(?:[^\"\\]|\\.)*\"\s*)+)\)\s*\)\s*;?",
    re.S,
)
_CPP_STRING = re.compile(r"\"((?:[^\"\\]|\\.)*)\"", re.S)


def cpp_unescape(text: str) -> str:
    """The text a C++ string literal sequence denotes."""
    out: list[str] = []
    i = 0
    while i < len(text):
        c = text[i]
        if c != "\\":
            out.append(c)
            i += 1
            continue
        i += 1
        if i >= len(text):
            break
        escape = text[i]
        i += 1
        if escape in "\"'\\?":
            out.append(escape)
        elif escape == "n":
            out.append("\n")
        elif escape == "t":
            out.append("\t")
        elif escape == "r":
            out.append("\r")
        elif escape == "0":
            out.append("\0")
        else:
            out.append("\\")
            out.append(escape)
    return "".join(out)


def read_messages(text: str) -> dict[str, str]:
    """Every ``TJS_MSG_DECL`` entry, as ``{id: text}``."""
    messages: dict[str, str] = {}
    for match in _MESSAGE_DECL.finditer(text):
        parts = _CPP_STRING.findall(match.group(2))
        if not parts:
            continue
        messages[match.group(1)] = cpp_unescape("".join(parts))
    return messages


def read_reference(
    reference: Path, capabilities: tuple[Capability, ...] = REFERENCE_CAPABILITIES
) -> Surface:
    """The whole reference surface: classes, messages and capabilities."""
    surface = Surface()
    tjs2 = reference / TJS2_DIR
    sources = sorted(tjs2.glob("*.cpp"))
    if not sources:
        raise SystemExit(
            f"l4_parity: no reference sources under {tjs2} — the checkout is "
            "incomplete; point --reference at the clone root."
        )
    for path in sources:
        text = mask_comments(path.read_text(encoding="utf-8", errors="replace"))
        classes, unrecoverable = read_class_surface(path, text)
        rel = reference_citation(path, reference)
        for name, members in classes.items():
            surface.classes.setdefault(name, []).extend(members)
            surface.class_files.setdefault(name, rel)
        surface.unrecoverable.extend(f"{rel}: {item}" for item in unrecoverable)

    registration = reference / REGISTRATION_FILE
    if registration.is_file():
        text = mask_comments(registration.read_text(encoding="utf-8", errors="replace"))
        places, nested, unrecoverable = read_class_places(text)
        rel = reference_citation(registration, reference)
        surface.unrecoverable.extend(f"{rel}: {item}" for item in unrecoverable)
        for cls, place in places.items():
            if cls in surface.classes and place not in surface.classes:
                surface.classes[place] = surface.classes.pop(cls)
                surface.class_files[place] = surface.class_files.pop(cls)
        # A class registered on another class object is a member of that class
        # object as well as a class of its own.
        for owner, member, line in nested:
            if owner in surface.classes and not any(
                entry.name == member for entry in surface.classes[owner]
            ):
                surface.classes[owner].append(
                    Member(name=member, kind="class", is_static=True, arity=0, line=line)
                )

    message_file = reference / MESSAGE_FILE
    if not message_file.is_file():
        raise SystemExit(f"l4_parity: no message table at {message_file}")
    surface.messages = read_messages(
        message_file.read_text(encoding="utf-8", errors="replace")
    )
    if not surface.messages:
        raise SystemExit(
            f"l4_parity: {reference_citation(message_file, reference)} declares no "
            "TJS_MSG_DECL entry; a scan that reads no message covers nothing"
        )

    for capability in capabilities:
        cites: list[str] = []
        for proof in capability.proofs:
            path = reference / proof.path
            if not path.is_file():
                raise SystemExit(
                    f"l4_parity: the reference capability {capability.id!r} is "
                    f"proved by {proof.path}, which does not exist under {reference}"
                )
            text = mask_comments(path.read_text(encoding="utf-8", errors="replace"))
            offset = text.find(proof.pattern)
            if offset == -1:
                raise SystemExit(
                    f"l4_parity: the reference capability {capability.id!r} is "
                    f"proved by {proof.pattern!r} in {proof.path}, which is not "
                    "there any more; the capability derivation has to move with "
                    "the reference"
                )
            cites.append(
                f"{reference_citation(path, reference)}:{line_of(text, offset)}"
            )
        surface.capabilities[capability.id] = cites
    return surface


# ---------------------------------------------------------------------------
# Our side: the runtime dump, the message table, the test files, the manifest
# ---------------------------------------------------------------------------


def read_runtime_dump(path: Path) -> dict[str, set[str]]:
    """The class/member surface the VM actually dispatches against."""
    if not path.is_file():
        raise SystemExit(
            f"l4_parity: no runtime surface dump at {path} — it is written by\n"
            "  cargo test -p compat --test runtime_surface\n"
            "(the gate runs surface-lock, which does exactly that, before this step)"
        )
    data = json.loads(path.read_text(encoding="utf-8"))
    classes = data.get("classes")
    if not isinstance(classes, dict):
        raise SystemExit(f"l4_parity: {path}: not a runtime surface dump (no 'classes')")
    surface: dict[str, set[str]] = {}
    for name, members in classes.items():
        if not isinstance(members, list):
            raise SystemExit(
                f"l4_parity: {path}: class {name!r} has a non-list member set"
            )
        surface[name] = {
            (member["name"] if isinstance(member, dict) else member) for member in members
        }
    return surface


_RUST_CONST = re.compile(
    r'pub(?:\s*\([^)]*\))?\s+const (\w+): &str = "((?:[^"\\]|\\.)*)";'
)
_RUST_VALUE = r'(?:"(?:[^"\\]|\\.)*"|[A-Za-z_]\w*)'
_RUST_MESSAGE = re.compile(
    r"Message\s*\{\s*id:\s*(" + _RUST_VALUE + r")\s*,\s*text:\s*(" + _RUST_VALUE + r")\s*,"
)
_RUST_LITERAL = re.compile(r'^"((?:[^"\\]|\\.)*)"$', re.S)


def rust_unescape(text: str) -> str:
    """The text a Rust string literal denotes."""
    simple = {
        "n": "\n",
        "t": "\t",
        "r": "\r",
        "\\": "\\",
        '"': '"',
        "0": "\0",
        "'": "'",
    }
    out: list[str] = []
    i = 0
    while i < len(text):
        c = text[i]
        if c != "\\":
            out.append(c)
            i += 1
            continue
        i += 1
        if i >= len(text):
            break
        escape = text[i]
        i += 1
        if escape in simple:
            out.append(simple[escape])
        elif escape == "u" and i < len(text) and text[i] == "{":
            close = text.find("}", i)
            if close == -1:
                out.append("\\u{")
                continue
            digits = text[i + 1 : close].replace("_", "")
            i = close + 1
            try:
                out.append(chr(int(digits, 16)))
            except ValueError:
                out.append("\\u{" + digits + "}")
        else:
            out.append("\\")
            out.append(escape)
    return "".join(out)


def read_our_messages(path: Path) -> tuple[dict[str, str], list[str]]:
    """The message ids our table registers, and the texts they default to.

    The table's entries name some ids and texts through constants — the id
    constants beside the table and a text constant in the value layer — so both
    are resolved here.  An entry that cannot be resolved is reported, never
    dropped: a dropped entry would shrink the compared table.
    """
    if not path.is_file():
        raise SystemExit(f"l4_parity: no message table at {path}")
    text = path.read_text(encoding="utf-8")
    constants: dict[str, str] = {}
    for const in _RUST_CONST.finditer(text):
        constants[const.group(1)] = rust_unescape(const.group(2))
    # A text the table names may live in a sibling module of the value layer.
    for sibling in sorted(path.parent.glob("*.rs")):
        if sibling == path:
            continue
        sibling_text = sibling.read_text(encoding="utf-8", errors="replace")
        for const in _RUST_CONST.finditer(sibling_text):
            constants.setdefault(const.group(1), rust_unescape(const.group(2)))

    def resolve(expression: str) -> str | None:
        literal = _RUST_LITERAL.match(expression.strip())
        if literal is not None:
            return rust_unescape(literal.group(1))
        return constants.get(expression.strip())

    ours: dict[str, str] = {}
    unreadable: list[str] = []
    for match in _RUST_MESSAGE.finditer(text):
        identifier = resolve(match.group(1))
        body = resolve(match.group(2))
        if identifier is None or body is None:
            unreadable.append(f"{match.group(1).strip()}: {match.group(2).strip()}")
            continue
        ours[identifier] = body
    if not ours:
        raise SystemExit(
            f"l4_parity: {path} declares no message entry this reader resolves; "
            "a scan that reads no message proves nothing"
        )
    return ours, unreadable


_FUNCTION = re.compile(r"^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?(?:async[ \t]+)?fn[ \t]+([A-Za-z_]\w*)")


def read_tests(path: Path) -> dict[str, bool]:
    """Every test function in a Rust file, with whether it is ``#[ignore]``d.

    The attributes are the run of ``#[…]`` lines directly above the ``fn``; a
    doc comment does not break that run, because a doc comment may sit between
    the attribute and the function it documents.
    """
    if not path.is_file():
        return {}
    tests: dict[str, bool] = {}
    attributes: list[str] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if stripped.startswith("#["):
            body = stripped[2:]
            attributes.append(body[:-1] if body.endswith("]") else body)
            continue
        if stripped.startswith("///") or stripped.startswith("//!") or stripped.startswith("//"):
            continue
        match = _FUNCTION.match(line)
        if match is not None:
            names = {attribute.split("(")[0].split("=")[0].strip() for attribute in attributes}
            if "test" in names:
                tests[match.group(1)] = any(
                    attribute.startswith("ignore") or attribute.startswith('ignore =')
                    for attribute in attributes
                )
            attributes = []
            continue
        if not stripped:
            continue
        attributes = []
    return tests


def read_manifest(path: Path) -> tuple[list[dict[str, object]], str]:
    """The manifest's rows, and its text (for a row's line)."""
    if not path.is_file():
        raise SystemExit(
            f"l4_parity: no capability manifest at {path} — every capability the "
            "reference provides needs a row recording whether this tree has it"
        )
    text = path.read_text(encoding="utf-8")
    data = tomllib.loads(text)
    rows = data.get("capability")
    if not isinstance(rows, list):
        raise SystemExit(f"l4_parity: {path}: no [[capability]] table")
    return rows, text


def row_lines(text: str) -> list[int]:
    """The line each ``[[capability]]`` table starts at, in order."""
    return [
        line_of(text, match.start())
        for match in re.finditer(r"^\s*\[\[capability\]\]", text, re.M)
    ]


# ---------------------------------------------------------------------------
# The scan
# ---------------------------------------------------------------------------


def _relative(path: Path, root: Path) -> str:
    """A path as the report cites it: relative to ``root`` when it is inside."""
    try:
        return path.relative_to(root).as_posix()
    except ValueError:
        return path.as_posix()


def _inside(root: Path, absolute: Path) -> Path:
    """``absolute`` re-rooted under ``root`` for a fixture tree."""
    return root / absolute.relative_to(ROOT)


def message_line(path: Path, name: str) -> int:
    """The line a message is declared at."""
    text = path.read_text(encoding="utf-8", errors="replace")
    match = re.search(r"TJS_MSG_DECL\(\s*" + re.escape(name) + r"\b", text)
    return line_of(text, match.start()) if match else 1


def scan(
    root: Path,
    reference: Path,
    reference_surface: Surface | None = None,
    runtime_path: Path | None = None,
) -> list[Finding]:
    """Every finding between the reference's surface and this tree's."""
    surface = reference_surface if reference_surface is not None else read_reference(reference)
    findings: list[Finding] = []

    dump = runtime_path if runtime_path is not None else _inside(root, RUNTIME_DUMP)
    runtime = read_runtime_dump(dump)
    for cls, members in sorted(surface.classes.items()):
        rel = surface.class_files[cls]
        ours = runtime.get(cls)
        if ours is None:
            findings.append(
                Finding(
                    rel,
                    members[0].line if members else 1,
                    RULE_CLASS_MISSING,
                    cls,
                    f"the reference class {cls} is absent from the runtime surface dump",
                )
            )
            continue
        for member in members:
            if member.name in ours:
                continue
            findings.append(
                Finding(
                    rel,
                    member.line,
                    RULE_MEMBER_MISSING,
                    f"{cls}.{member.name}",
                    f"{cls}.{member.name} ({member.kind}) is absent from the "
                    "runtime surface dump",
                )
            )

    message_path = _inside(root, MESSAGE_PATH)
    ours_messages, unreadable = read_our_messages(message_path)
    message_rel = _relative(message_path, root)
    for entry in unreadable:
        findings.append(
            Finding(message_rel, 1, RULE_MESSAGE_UNREADABLE, entry, f"cannot read {entry}")
        )
    reference_messages = reference / MESSAGE_FILE
    for name, body in sorted(surface.messages.items()):
        if name not in ours_messages:
            findings.append(
                Finding(
                    _relative(reference_messages, root),
                    message_line(reference_messages, name),
                    RULE_MESSAGE_MISSING,
                    name,
                    f"the reference message {name} is not registered",
                )
            )
        elif ours_messages[name] != body:
            findings.append(
                Finding(
                    message_rel,
                    1,
                    RULE_MESSAGE_DIFFERS,
                    name,
                    f"{name} reads {ours_messages[name]!r}, the reference reads {body!r}",
                )
            )

    manifest_path = _inside(root, MANIFEST_PATH)
    rows, manifest_text = read_manifest(manifest_path)
    findings.extend(
        manifest_findings(
            root, reference, surface, rows, manifest_text, _relative(manifest_path, root)
        )
    )
    return findings


def manifest_findings(
    root: Path,
    reference: Path,
    surface: Surface,
    rows: list[dict[str, object]],
    manifest_text: str,
    manifest_rel: str,
) -> list[Finding]:
    """The findings between the manifest and the reference's capabilities."""
    findings: list[Finding] = []
    known = set(surface.capabilities)
    recorded: dict[str, dict[str, object]] = {}
    starts = row_lines(manifest_text)

    for index, row in enumerate(rows):
        identifier = row.get("id")
        if not isinstance(identifier, str) or not identifier:
            findings.append(
                Finding(manifest_rel, 1, RULE_CAPABILITY_INCOMPLETE, "", "a row names no id")
            )
            continue
        recorded[identifier] = row
        line = starts[index] if index < len(starts) else 1
        if identifier not in known:
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_UNKNOWN,
                    identifier,
                    f"the row {identifier} names no capability the reference provides",
                )
            )
            continue

        missing = [
            name
            for name in ("supported", "entry", "test", "file", "evidence", "reference")
            if name not in row
        ]
        if missing:
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_INCOMPLETE,
                    identifier,
                    f"the row {identifier} is missing {', '.join(missing)}",
                )
            )
            continue
        supported = row.get("supported")
        if not isinstance(supported, bool):
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_INCOMPLETE,
                    identifier,
                    f"the row {identifier}: supported is not a boolean",
                )
            )
            continue
        test = row.get("test")
        file = row.get("file")
        if not isinstance(test, str) or not isinstance(file, str):
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_INCOMPLETE,
                    identifier,
                    f"the row {identifier}: test and file must be strings",
                )
            )
            continue

        citations = row.get("reference")
        if not isinstance(citations, list) or not all(
            isinstance(citation, str) for citation in citations
        ):
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_INCOMPLETE,
                    identifier,
                    f"the row {identifier}: reference must be a list of citations",
                )
            )
        else:
            for citation in citations:
                problem = citation_problem(root, reference, citation)
                if problem is not None:
                    findings.append(
                        Finding(
                            manifest_rel,
                            line,
                            RULE_CAPABILITY_CITATION,
                            f"{identifier}: {citation}",
                            problem,
                        )
                    )

        tests = read_tests(root / file)
        if test not in tests:
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_TEST_MISSING,
                    identifier,
                    f"the row {identifier} names {test}, which {file} does not declare",
                )
            )
        elif tests[test]:
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_TEST_IGNORED,
                    identifier,
                    f"the row {identifier}: {test} is #[ignore]d, so nothing proves "
                    "the capability",
                )
            )

        if supported:
            if "refused_by" in row or "refusal" in row:
                findings.append(
                    Finding(
                        manifest_rel,
                        line,
                        RULE_CAPABILITY_INCOMPLETE,
                        identifier,
                        f"the row {identifier} is supported and still records a "
                        "refusal site; delete its refused_by and refusal",
                    )
                )
            continue

        # An unsupported row is the gap this check counts, and it must name what
        # refuses the capability, so the annotation clears when the entry is
        # fixed instead of outliving the reason it was written.
        refused_by = row.get("refused_by")
        refusal = row.get("refusal")
        if not isinstance(refused_by, str) or not isinstance(refusal, str):
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_INCOMPLETE,
                    identifier,
                    f"the row {identifier} is unsupported and does not record "
                    "refused_by and refusal; the gap must name its refusing entry",
                )
            )
            continue
        problem = refusal_problem(root, refused_by, refusal)
        if problem is not None:
            findings.append(
                Finding(
                    manifest_rel,
                    line,
                    RULE_CAPABILITY_REFUSAL_STALE,
                    identifier,
                    problem,
                )
            )
            continue
        findings.append(
            Finding(
                manifest_rel,
                line,
                RULE_CAPABILITY_UNSUPPORTED,
                identifier,
                f"{identifier} is not implemented: {refused_by} refuses it "
                f"({refusal!r}); the reference provides it at "
                f"{', '.join(surface.capabilities[identifier])}",
            )
        )

    for identifier in sorted(known - set(recorded)):
        findings.append(
            Finding(
                manifest_rel,
                1,
                RULE_CAPABILITY_UNRECORDED,
                identifier,
                f"the reference provides {identifier} "
                f"({', '.join(surface.capabilities[identifier])}) and {manifest_rel} "
                "records no row",
            )
        )
    return findings


def citation_problem(root: Path, reference: Path, citation: str) -> str | None:
    """Why a manifest citation does not resolve, or ``None`` when it does.

    A citation into the reference is written the way the design record writes
    it — ``reference/cpp/…`` — while the checkout this run reads may sit
    deeper (a clone kept at ``reference/krkr2``), so the reference prefix is
    resolved against the checkout itself.
    """
    match = re.match(r"^(.+?):(\d+)(?:-\d+)?$", citation.strip())
    if match is None:
        return f"the citation {citation!r} is not `path:line`"
    path_name, line = match.group(1), int(match.group(2))
    candidates = [root / path_name]
    if path_name.startswith("reference/"):
        candidates.append(reference / path_name[len("reference/") :])
    path = next((candidate for candidate in candidates if candidate.is_file()), None)
    if path is None:
        return f"the citation {citation!r}: no such file"
    lines = len(path.read_text(encoding="utf-8", errors="replace").splitlines())
    if line < 1 or line > lines:
        return f"the citation {citation!r} names line {line} of {lines}"
    return None


def refusal_problem(root: Path, refused_by: str, refusal: str) -> str | None:
    """Why a ``refused_by`` site no longer refuses, or ``None`` when it does."""
    match = re.match(r"^(.+?):(\d+)(?:-(\d+))?$", refused_by.strip())
    if match is None:
        return f"refused_by {refused_by!r} is not `path:line[-line]`"
    path_name, first, last = match.group(1), int(match.group(2)), match.group(3)
    path = root / path_name
    if not path.is_file():
        return f"refused_by {refused_by!r}: no such file"
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    end = int(last) if last is not None else first
    if first < 1 or end < first or end > len(lines):
        return f"refused_by {refused_by!r} is outside {path_name} ({len(lines)} lines)"
    window = "\n".join(lines[first - 1 : end])
    if refusal not in window:
        return (
            f"refused_by {refused_by!r} no longer contains {refusal!r}: the entry "
            "point no longer refuses it, so the row's supported state has to be "
            "reviewed and the row updated"
        )
    return None


# ---------------------------------------------------------------------------
# Reporting helpers
# ---------------------------------------------------------------------------


def by_rule(findings: list[Finding]) -> dict[str, list[Finding]]:
    """Group findings by their rule, in a stable order."""
    grouped: dict[str, list[Finding]] = {}
    for finding in findings:
        grouped.setdefault(finding.rule, []).append(finding)
    return grouped


# ---------------------------------------------------------------------------
# The committed record
# ---------------------------------------------------------------------------


def drift_findings(root: Path, surface: Surface) -> list[Finding]:
    """The findings between the recorded reference surface and the checkout."""
    record_path = _inside(root, RECORD_PATH)
    record_rel = _relative(record_path, root)
    if not record_path.is_file():
        return [
            Finding(
                record_rel,
                1,
                RULE_REFERENCE_DRIFT,
                "the record",
                f"no committed record at {record_rel}; create it with --update",
            )
        ]
    recorded = json.loads(record_path.read_text(encoding="utf-8"))
    current = surface.record()
    findings: list[Finding] = []

    old_classes = recorded.get("classes", {})
    new_classes = current["classes"]
    for name in sorted(set(old_classes) | set(new_classes)):
        before = {entry["name"]: entry for entry in old_classes.get(name, [])}
        after = {entry["name"]: entry for entry in new_classes.get(name, [])}
        if set(before) != set(after):
            findings.append(
                Finding(
                    record_rel,
                    1,
                    RULE_REFERENCE_DRIFT,
                    f"{name} members",
                    f"the reference's {name} members changed: "
                    f"added {sorted(set(after) - set(before))}, "
                    f"removed {sorted(set(before) - set(after))}",
                )
            )
            continue
        for member in sorted(before):
            if before[member] != after[member]:
                findings.append(
                    Finding(
                        record_rel,
                        1,
                        RULE_REFERENCE_DRIFT,
                        f"{name}.{member}",
                        f"{name}.{member} changed: recorded {before[member]}, "
                        f"extracted {after[member]}",
                    )
                )

    old_messages = recorded.get("messages", {})
    new_messages = current["messages"]
    if old_messages != new_messages:
        old_ids, new_ids = set(old_messages), set(new_messages)
        reworded = sorted(
            identifier
            for identifier in old_ids & new_ids
            if old_messages[identifier] != new_messages[identifier]
        )
        findings.append(
            Finding(
                record_rel,
                1,
                RULE_REFERENCE_DRIFT,
                "messages",
                "the reference's message table changed: "
                f"added {sorted(new_ids - old_ids)}, removed {sorted(old_ids - new_ids)}, "
                f"reworded {reworded}",
            )
        )

    old_capabilities = recorded.get("capabilities", {})
    new_capabilities = current["capabilities"]
    if old_capabilities != new_capabilities:
        old_ids, new_ids = set(old_capabilities), set(new_capabilities)
        moved = sorted(
            identifier
            for identifier in old_ids & new_ids
            if old_capabilities[identifier] != new_capabilities[identifier]
        )
        findings.append(
            Finding(
                record_rel,
                1,
                RULE_REFERENCE_DRIFT,
                "capabilities",
                "the reference's capability proofs changed: "
                f"added {sorted(new_ids - old_ids)}, removed {sorted(old_ids - new_ids)}, "
                f"moved {moved}",
            )
        )
    return findings


# ---------------------------------------------------------------------------
# The report
# ---------------------------------------------------------------------------


def write_report(
    surface: Surface,
    findings: list[Finding],
    runtime: dict[str, set[str]],
    ours_messages: dict[str, str],
    rows: list[dict[str, object]],
) -> None:
    """Write ``docs/vm/l4_parity.md``: the denominator, the manifest and the gap."""
    REPORT_PATH.parent.mkdir(parents=True, exist_ok=True)
    grouped = by_rule(findings)
    lines: list[str] = []
    lines.append("# The VM surface and the VM capabilities — the reference denominator")
    lines.append("")
    lines.append(
        "Generated by `uv run --project scripts krkr-gate l4-parity`; do not edit. "
        "The check that writes this page is the one that fails on it: a class, a "
        "member, a message or a capability the reference provides and this tree "
        "does not is a finding, and so is a capability row with no executed test. "
        "A member listed in `scripts/allowlists/l4_parity_allow.txt` is reported "
        "here as a divergence and accepted by the check."
    )
    lines.append("")
    lines.append(
        f"Generated at {datetime.datetime.now().isoformat(timespec='seconds')}."
    )
    lines.append("")
    lines.append("## The denominator")
    lines.append("")
    lines.append("| what | reference | ours | findings |")
    lines.append("|---|---|---|---|")
    missing_classes = len(grouped.get(RULE_CLASS_MISSING, ()))
    missing_members = len(grouped.get(RULE_MEMBER_MISSING, ()))
    lines.append(
        f"| classes | {len(surface.classes)} | "
        f"{sum(1 for name in surface.classes if name in runtime)} | "
        f"{missing_classes} |"
    )
    lines.append(
        f"| members | {surface.member_total()} | "
        f"{sum(len(runtime.get(name, ())) for name in surface.classes)} | "
        f"{missing_members} |"
    )
    lines.append(
        f"| messages | {len(surface.messages)} | {len(ours_messages)} | "
        f"{len(grouped.get(RULE_MESSAGE_MISSING, ())) + len(grouped.get(RULE_MESSAGE_DIFFERS, ()))} |"
    )
    supported = sum(1 for row in rows if row.get("supported") is True)
    lines.append(
        f"| capabilities | {len(surface.capabilities)} | {supported} supported | "
        f"{len(grouped.get(RULE_CAPABILITY_UNSUPPORTED, ()))} unsupported |"
    )
    lines.append("")
    lines.append("## The capabilities")
    lines.append("")
    lines.append("| capability | proven by |")
    lines.append("|---|---|")
    for identifier, cites in sorted(surface.capabilities.items()):
        lines.append(f"| `{identifier}` | {', '.join(f'`{cite}`' for cite in cites)} |")
    lines.append("")
    lines.append("## The manifest")
    lines.append("")
    lines.append("| capability | recorded | command |")
    lines.append("|---|---|---|")
    for row in rows:
        identifier = str(row.get("id", ""))
        state = "supported" if row.get("supported") is True else "**unsupported**"
        lines.append(f"| `{identifier}` | {state} | `{row.get('entry', '')}` |")
    lines.append("")
    lines.append("## Findings")
    lines.append("")
    if not findings:
        lines.append(
            "None: the reference surface is present and every capability has a proof."
        )
    for rule in sorted(grouped):
        lines.append(f"### `{rule}`")
        lines.append("")
        for finding in grouped[rule]:
            detail = f" — {finding.message}" if finding.message else ""
            lines.append(f"* `{finding.anchor}` at `{finding.location}`{detail}")
        lines.append("")
    lines.append("## Extra surface this tree carries")
    lines.append("")
    lines.append(
        "Reported, not findings: a name we register that the reference does not is "
        "invented surface, and `native-parity` owns that verdict where it applies."
    )
    lines.append("")
    extra_any = False
    for cls, members in sorted(surface.classes.items()):
        ours = runtime.get(cls)
        if ours is None:
            continue
        extra = sorted(ours - {member.name for member in members})
        if extra:
            extra_any = True
            lines.append(f"* `{cls}`: {', '.join(f'`{member}`' for member in extra)}")
    extra_messages = sorted(set(ours_messages) - set(surface.messages))
    if extra_messages:
        extra_any = True
        lines.append(f"* messages: {', '.join(f'`{name}`' for name in extra_messages)}")
    if not extra_any:
        lines.append("* none")
    lines.append("")
    REPORT_PATH.write_text("\n".join(lines), encoding="utf-8")


# ---------------------------------------------------------------------------
# Self-test
# ---------------------------------------------------------------------------


def fixture_scan(tree: Path) -> list[Finding]:
    """The full scan of one fixture tree, drift included."""
    reference = tree / "reference"
    surface = read_reference(reference, FIXTURE_CAPABILITIES)
    return scan(tree, reference, surface) + drift_findings(tree, surface)


def self_test(verbose: bool = True) -> int:
    """Run the extractor and the rules over the fixture trees.

    ``good`` is a reference and a tree that agree in every way the rules can
    see; ``bad`` is the same shape with one violation per rule.  A regex that
    silently stops matching, or a rule that stops firing, fails here instead of
    shrinking the checked surface.
    """
    good = FIXTURES / "good"
    bad = FIXTURES / "bad"
    problems: list[str] = []
    for tree in (good, bad):
        if not (tree / "reference").is_dir():
            print(f"l4_parity: self-test fixture missing: {tree / 'reference'}")
            return 1
    expected_path = FIXTURES / "expected.json"
    if not expected_path.is_file():
        print(f"l4_parity: self-test fixture missing: {expected_path}")
        return 1
    expected = json.loads(expected_path.read_text(encoding="utf-8"))

    surface = read_reference(good / "reference", FIXTURE_CAPABILITIES)
    if len(surface.classes) != expected["classes"]:
        problems.append(f"classes: got {len(surface.classes)} want {expected['classes']}")
    if surface.member_total() != expected["members"]:
        problems.append(f"members: got {surface.member_total()} want {expected['members']}")
    if len(surface.messages) != expected["messages"]:
        problems.append(f"messages: got {len(surface.messages)} want {expected['messages']}")
    if sorted(surface.capabilities) != sorted(expected["capabilities"]):
        problems.append(
            f"capabilities: got {sorted(surface.capabilities)} "
            f"want {sorted(expected['capabilities'])}"
        )
    if expected["nested_class"] not in surface.classes:
        problems.append(
            f"nested class: {expected['nested_class']} was not named for its place"
        )
    if surface.unrecoverable:
        problems.append(f"unrecoverable sites: {surface.unrecoverable}")

    good_findings = fixture_scan(good)
    for finding in good_findings:
        problems.append(
            f"good: unexpected `{finding.rule}` at {finding.location}: "
            f"{finding.anchor} {finding.message}"
        )
    bad_findings = fixture_scan(bad)
    got_rules = {finding.rule for finding in bad_findings}
    want_rules = set(expected["bad_rules"])
    for rule in sorted(want_rules - got_rules):
        problems.append(f"bad: expected a `{rule}` finding, matched none")
    for rule in sorted(got_rules - want_rules):
        problems.append(f"bad: unexpected `{rule}` finding")

    if problems:
        report_self_test_failure("l4_parity: self-test FAILED", problems)
        return 1
    if verbose:
        print(
            "l4_parity: self-test ok "
            f"({len(surface.classes)} classes, {surface.member_total()} members, "
            f"{len(surface.messages)} messages, {len(surface.capabilities)} capabilities, "
            f"{len(want_rules)} rules fired)"
        )
    return 0


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def print_findings(findings: list[Finding]) -> None:
    """Print every finding, grouped by rule."""
    grouped = by_rule(findings)
    for rule in sorted(grouped):
        print(f"\n  {rule}:")
        for finding in grouped[rule]:
            detail = f" — {finding.message}" if finding.message else ""
            print(f"    {finding.anchor}  {finding.location}{detail}")


def write_allowlist(keys: list[str], reasons: dict[str, str]) -> None:
    """Write the member allowlist, keeping the reasons already recorded."""
    lines = [
        f"{key} -- {reasons[key]}" if reasons.get(key) else key for key in sorted(keys)
    ]
    body = "\n".join(lines)
    ALLOWLIST_PATH.write_text(
        ALLOWLIST_HEADER + body + ("\n" if body else ""), encoding="utf-8"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--update",
        action="store_true",
        help="rewrite docs/vm/reference_surface.json from the reference checkout "
        "(integrator-only: the gate compares, it never rewrites the record)",
    )
    parser.add_argument(
        "--update-allow",
        action="store_true",
        help="rewrite scripts/allowlists/l4_parity_allow.txt with the missing members",
    )
    parser.add_argument("--no-doc", action="store_true", help="skip docs/vm/l4_parity.md")
    parser.add_argument(
        "--self-test", action="store_true", help="run the fixture self-test and exit"
    )
    parser.add_argument("--quiet", action="store_true", help="only print failures")
    parser.add_argument(
        "--runtime",
        type=Path,
        default=None,
        help="the runtime surface dump to compare (default: target/runtime_surface.json)",
    )
    args = parser.parse_args(argv)

    selftest = self_test(verbose=not args.quiet)
    if args.self_test:
        return selftest
    if selftest != 0:
        return 1

    reference = reference_root()
    surface = read_reference(reference)

    if args.update:
        RECORD_PATH.parent.mkdir(parents=True, exist_ok=True)
        RECORD_PATH.write_text(
            json.dumps(surface.record(), indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
        print(
            f"l4_parity: record updated — {len(surface.classes)} classes, "
            f"{surface.member_total()} members, {len(surface.messages)} messages, "
            f"{len(surface.capabilities)} capabilities -> "
            f"{RECORD_PATH.relative_to(ROOT)}"
        )
        return 0

    runtime_path = args.runtime if args.runtime is not None else RUNTIME_DUMP
    runtime = read_runtime_dump(runtime_path)

    findings = scan(ROOT, reference, surface, runtime_path) + drift_findings(ROOT, surface)

    allowed = load_keyed_allowlist(ALLOWLIST_PATH)
    member_missing = [finding for finding in findings if finding.rule == RULE_MEMBER_MISSING]
    unallowed = [finding for finding in member_missing if finding.anchor not in allowed]
    used = {finding.anchor for finding in member_missing}
    stale = stale_keys(sorted(allowed), [key in used for key in sorted(allowed)], str)
    findings = [finding for finding in findings if finding.rule != RULE_MEMBER_MISSING]
    findings.extend(unallowed)

    if args.update_allow:
        keys = sorted({finding.anchor for finding in unallowed} | set(allowed))
        write_allowlist(keys, {key: allowed.get(key, "") for key in keys})
        print(
            f"l4_parity: allowlist updated — {len(keys)} entr(y/ies) -> "
            f"{ALLOWLIST_PATH.relative_to(ROOT)}"
        )
        return 0

    if not args.no_doc:
        ours_messages, _unreadable = read_our_messages(MESSAGE_PATH)
        rows_for_report, _text = read_manifest(MANIFEST_PATH)
        write_report(surface, findings, runtime, ours_messages, rows_for_report)

    if not args.quiet:
        print(
            f"l4_parity: {len(surface.classes)} reference classes, "
            f"{surface.member_total()} members, {len(surface.messages)} messages, "
            f"{len(surface.capabilities)} capabilities; {len(findings)} finding(s)"
        )
        if surface.unrecoverable:
            print("  the extractor could not place:")
            for item in surface.unrecoverable:
                print(f"    {item}")

    if findings or stale:
        if findings:
            print_findings(findings)
        print_stale(stale, "  note: allowlist entries that no longer match (stale):")
        rules = {finding.rule for finding in findings}
        if RULE_CAPABILITY_UNSUPPORTED in rules:
            print(
                "\n  A capability recorded unsupported is the gap this check counts: "
                "port the\n  entry point, un-ignore the row's test and flip the row "
                "to supported = true."
            )
        if RULE_CAPABILITY_TEST_IGNORED in rules:
            print(
                "\n  An #[ignore]d capability test proves nothing: implement the "
                "capability and\n  run its test, or record the row as supported = "
                "false with the entry that refuses it."
            )
        if RULE_REFERENCE_DRIFT in rules:
            print(
                "\n  The reference extraction is not the committed record. Review the "
                "change and,\n  if it is the checkout that moved, refresh the record "
                "with\n      uv run --project scripts krkr-gate l4-parity --update"
            )
        return 1

    if not args.quiet:
        print("l4_parity: clean — the reference's VM surface and capabilities are present")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
