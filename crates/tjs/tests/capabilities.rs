//! One executed test per VM capability row of `docs/vm/capabilities.toml`.
//!
//! The manifest is the claim and the check `krkr-gate l4-parity` is the
//! denominator: it derives the reference's capability list from the reference's
//! own modules and fails when a row is missing, when a row names a test that is
//! not in this file, or when a row names a test that is `#[ignore]`d. This file
//! is the other half of that contract: every row has one `#[test]
//! fn capability_<id>` that drives the real entry point and asserts a concrete
//! observed value — an answer, a byte string, a raised text — never only that a
//! call returned `Ok`.
//!
//! The rule the two halves share is that a claim needs proof. A capability the
//! tree does not have is a manifest row with `supported = false`, an ignored
//! test that states what the missing entry is, and a check finding — never a
//! green test that asserts less than the capability means.
//!
//! # The entry points
//!
//! * Script text, an expression, a class, `incontextof`, `try`/`catch`, the
//!   `Array` pack, `RegExp`, `Date`, `Math.RandomGenerator` and the message
//!   table run through [`tjs::vm::runtime::engine`], the Rust executor the
//!   compatibility surface executes a game's scripts with.
//! * The structured save forms run through the serializers their script
//!   members call.
//! * The text encodings run through `Array.load` over the installed file host
//!   — the `FE FE` container and the byte-order mark are decoded there.
//! * The disassembler runs through the engine's console output: an uncaught
//!   failure prints the failing block's instructions before it is reported.

use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

use tjs::vm::runtime::array::ArrayObject;
use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::dictionary::{
    BINARY_HEADER, ClassNames, read_structure, structure_binary, structure_text,
};
use tjs::vm::runtime::engine::{
    EngineError, ScriptOptions, eval, run, run_loaded_with_members_options,
};
use tjs::vm::runtime::exec::bytecode;
use tjs::vm::runtime::exec::throw::{Unwind, message_of};
use tjs::vm::runtime::message::{TJS_DIVIDE_BY_ZERO, default_text};
use tjs::vm::runtime::object::{Dispatch, MemberFlags};
use tjs::vm::runtime::stream::{self, FileStreams};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;
use tjs::{CompileOptions, LOG_DEBUG, Tjs2Engine};

/// The C++ TJS2 VM keeps process-global state; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn engine() -> Rc<Tjs2Engine> {
    Rc::new(Tjs2Engine::new().expect("the engine starts"))
}

/// The text of a script answer.
fn text(value: &Variant) -> String {
    match value.to_string() {
        Ok(text) => text.to_string(),
        Err(error) => panic!("the answer has no text form: {error:?}"),
    }
}

/// Runs one script in the Rust executor and answers the text of its answer.
fn answer(script: &str) -> String {
    match run(engine(), script, "capability") {
        Ok(value) => text(&value),
        Err(error) => panic!("the script failed: {error:?}\n{script}"),
    }
}

/// Evaluates one expression in the Rust executor and answers its text.
fn answer_expression(expression: &str) -> String {
    match eval(engine(), expression, "capability") {
        Ok(value) => text(&value),
        Err(error) => panic!("the expression failed: {error:?}\n{expression}"),
    }
}

/// The raise a script made, so a case can read what a handler would.
fn raise(script: &str) -> Unwind {
    match run(engine(), script, "capability") {
        Ok(value) => panic!(
            "the script answered {:?} instead of raising\n{script}",
            text(&value)
        ),
        Err(EngineError::Run(unwind)) => unwind,
        Err(error) => panic!("the script failed before it raised: {error:?}\n{script}"),
    }
}

/// A directory of the test's own under `std::env::temp_dir()`.
fn temp_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "krkr-rs-capability-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("the test's temporary directory is created");
    dir
}

// ---------------------------------------------------------------------------
// 1. A text script compiles and runs.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsLex.cpp:992 — the lexical analyser turns the
// script text into tokens; reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:594
// — the block compiles the text, and a compiled block runs its top-level code.
#[test]
fn capability_text_script() {
    let _vm_lock = vm_lock();
    assert_eq!(
        answer(
            "var total = 0;\n\
             for (var i = 1; i <= 6; i = i + 1) { total = total + i; }\n\
             return total;"
        ),
        "21"
    );
}

// ---------------------------------------------------------------------------
// 2. A compiled `TJS2100` container loads and runs.
// ---------------------------------------------------------------------------

/// Runs a compiled container through the loader and the executor.
///
/// The reference recognises the container by its tag and reads it back as the
/// block its writer exported
/// (`reference/krkr2/cpp/core/tjs2/tjsByteCodeLoader.cpp:18` recognises the
/// tag, `:30` reads the block), and the block then runs through the executor a
/// compiled text block runs through. The storage path the game uses reaches
/// that loader (`crates/compat/src/natives/scripts.rs`, `execute_bytecode`).
///
/// The loader reads the container back into the block its writer exported
/// (`crates/tjs/src/vm/runtime/exec/bytecode.rs`), and that block runs through
/// the same entry a compiled text block runs through.
fn run_compiled(engine: &Rc<Tjs2Engine>, container: &[u8]) -> Result<String, String> {
    let block = bytecode::load(container).map_err(|error| format!("{error}"))?;
    run_loaded_with_members_options(
        Rc::clone(engine),
        block,
        global_members(),
        "capability",
        ScriptOptions::default(),
    )
    .map(|value| text(&value))
    .map_err(|error| format!("{error:?}"))
}

// reference/krkr2/cpp/core/tjs2/tjsByteCodeLoader.cpp:18-30 — a compiled
// container is recognised by its tag and read back as the block the writer
// exported; reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:537-546 — the
// writer exports the block the compiler produced.
#[test]
fn capability_bytecode_script() {
    let _vm_lock = vm_lock();
    const SOURCE: &str = "return 6 * 7;";
    let dir = temp_dir("bytecode");
    let path = dir.join("answer.tjsb");
    let engine = engine();
    engine
        .compile_script(
            SOURCE,
            path.to_str().expect("the temporary path is UTF-8"),
            CompileOptions {
                isresult: true,
                outputdebug: false,
                isexpression: false,
                name: "answer.tjs",
                lineofs: 0,
            },
        )
        .expect("the engine compiles the text");
    let container = fs::read(&path).expect("the compiled container is written");

    // reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:522-525 — the writer's
    // eight-byte file tag is `TJS2100`; :563-566 writes it before the size.
    assert_eq!(
        &container[..8],
        b"TJS2100\0",
        "the container is the engine's own compiled form"
    );

    let text_answer = match run(Rc::clone(&engine), SOURCE, "answer.tjs") {
        Ok(value) => text(&value),
        Err(error) => panic!("the text source failed: {error:?}"),
    };
    assert_eq!(text_answer, "42");
    let compiled_answer = run_compiled(&engine, &container)
        .unwrap_or_else(|error| panic!("the container does not run: {error}"));
    assert_eq!(
        compiled_answer, text_answer,
        "the compiled container answers what its text source answers"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 3. Expression mode.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjs.cpp:464 — `tTJS::EvalExpression` is its own
// entry; reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:594-627 compiles the
// text as an expression with its result required, and a statement script's
// falling end stores no value.
#[test]
fn capability_eval_expression() {
    let _vm_lock = vm_lock();
    // The expression entry answers the expression's value ...
    assert_eq!(answer_expression("1 + 2 * 3"), "7");
    // ... while the same text as a statement script answers no value at all,
    // which is what makes the two entries different entries.
    assert_eq!(answer("1 + 2 * 3;"), "");
}

// ---------------------------------------------------------------------------
// 4. A class definition, instantiated and called.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/bison/tjs.y:457-463 — a `class` definition
// pushes a class context and its body is that context's code;
// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2916-2931 — a construction
// runs the class's code in a new object and then its constructor there.
#[test]
fn capability_class_definition() {
    let _vm_lock = vm_lock();
    assert_eq!(
        answer(
            "class Counter {\n\
                 function Counter(start) { this.value = start; }\n\
                 function bump(step) { this.value = this.value + step; return this.value; }\n\
             }\n\
             var counter = new Counter(40);\n\
             var first = counter.bump(1);\n\
             return first + \"|\" + counter.bump(1);"
        ),
        "41|42"
    );
}

// ---------------------------------------------------------------------------
// 5. `incontextof`, and a member written on that context surviving the call.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:1178-1200 — `incontextof`
// changes a closure's `this`;
// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1272-1278 — `VM_CHGTHIS`
// installs that object as the call's receiver. The member the call writes is
// the context's, so it outlives the call.
#[test]
fn capability_context_object() {
    let _vm_lock = vm_lock();
    assert_eq!(
        answer(
            "function stamp() { this.written = 42; return 0; }\n\
             var context = new Dictionary();\n\
             (stamp incontextof context)();\n\
             return \"\" + context.written;"
        ),
        "42"
    );
}

// ---------------------------------------------------------------------------
// 6. Exceptions: a caught `e.message`, and the trace an uncaught one reports.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsException.cpp:22-52 — the first construction
// argument is `message` and the second is `trace`, and a raise fills both from
// the failure it delivers; reference/krkr2/cpp/core/tjs2/tjsError.cpp:95-128 —
// every frame the failure passes appends its line to the trace. The raise
// itself is an integer division by zero, which is the division the reference
// makes raise (`tjsVariant.cpp:1022-1028`); `/` is a real division and answers
// an infinity (`:1017-1022`).
#[test]
fn capability_exception_trace() {
    let _vm_lock = vm_lock();

    // The handler reads the message the raise names and the trace the unwinding
    // built, so both members are live on the caught object.
    assert_eq!(
        answer(
            "function divide() { var zero = 0; return 1 \\ zero; }\n\
             function guard() {\n\
                 try { divide(); } catch (e) {\n\
                     return e.message + \"|\" + (((\"\" + e.trace) == \"\") ? \"empty\" : \"traced\");\n\
                 }\n\
                 return \"no raise\";\n\
             }\n\
             return guard();"
        ),
        "Division by zero|traced"
    );

    // An uncaught failure carries the frames it passed, innermost first, so a
    // host that reports it names every block the failure crossed.
    let unwind = raise(
        "function inner() { var zero = 0; return 1 \\ zero; }\n\
         function outer() { return inner(); }\n\
         return outer();",
    );
    assert_eq!(message_of(&unwind), "Division by zero");
    assert!(
        unwind.trace().len() >= 2,
        "the trace names the frames the failure crossed: {:?}",
        unwind.trace()
    );
}

// ---------------------------------------------------------------------------
// 7. The octet pack.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:980 — `Array.pack` calls
// `TJSOctetPack`; reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2588 — a
// byte string's `unpack` calls `TJSOctetUnpack`; `tjsOctPack.cpp:1002` and
// `:1024` are the two entries, and `c` is a signed one-byte number in the
// template the pack parses.
#[test]
fn capability_octet_pack() {
    let _vm_lock = vm_lock();
    assert_eq!(
        answer(
            "var packed = [1, 2].pack(\"cc\");\n\
             var unpacked = packed.unpack(\"cc\");\n\
             return typeof packed + \"|\" + (\"\" + unpacked[0]) + \"|\" + (\"\" + unpacked[1]);"
        ),
        "Octet|1|2"
    );
}

// ---------------------------------------------------------------------------
// 8. The structured binary form.
// ---------------------------------------------------------------------------

/// The one-item array whose save is the case's file.
fn frame(member: Variant) -> Rc<ArrayObject> {
    let array = Rc::new(ArrayObject::new());
    array.append(member).expect("the element is appended");
    array
}

/// The upper-case hex of bytes, the form the recorded rows are written in.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

// reference/krkr2/cpp/core/tjs2/tjsBinarySerializer.cpp:17-21 — the file's
// signature is `KBAD100\0`; reference/krkr2/cpp/core/tjs2/tjsBinarySerializer.h:118-128
// — a small integer is one tag byte; `:354-360` — a one-item array is
// `TYPE_FIX_ARRAY_MIN + count`. The bytes below are the recorded row of the same
// shape in `tests/fixtures/binary_form.txt`.
#[test]
fn capability_binary_struct() {
    let bytes = structure_binary(&*frame(Variant::from(7))).expect("the frame saves");
    assert_eq!(hex(&bytes), "4B424144313030009107");
    // The recorded body reads back as the value that wrote it.
    let value = read_structure(&bytes[BINARY_HEADER.len()..]).expect("the saved bytes read back");
    let Variant::Object(closure) = &value else {
        panic!("the saved frame reads back as an object: {value:?}");
    };
    let array = closure.object().expect("the frame is an object");
    let saved = array
        .prop_get(&TjsString::from("0"), MemberFlags::NONE, None)
        .expect("the frame holds its element");
    assert_eq!(text(&saved), "7");
}

// ---------------------------------------------------------------------------
// 9. The structured text form.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:417-447 — the text form of a
// save opens with `(const) [` and writes one indented member per line;
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1114-1198 — the array's own text
// writer. The string below is the recorded text column of the same row in
// `tests/fixtures/binary_form.txt`.
#[test]
fn capability_text_struct() {
    let object: Rc<dyn Dispatch> = frame(Variant::from(7));
    let text = structure_text(&*object, &ClassNames).expect("the frame has a text form");
    let saved = String::from_utf16(text.as_utf16()).expect("the save text is valid UTF-16");
    assert_eq!(saved, "(const) [\r\n 7\r\n]");
}

// ---------------------------------------------------------------------------
// 10. `RegExp`.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsRegExp.cpp:225 — the class's constructor
// builds the pattern; `:323-349` — `test` compiles the pattern and answers
// whether it matched; `:350-381` — `match` answers an array of the matching
// parts, the whole match first and then each group.
#[test]
fn capability_regexp() {
    let _vm_lock = vm_lock();
    assert_eq!(
        answer(
            "var pattern = new RegExp(\"a(b+)c\");\n\
             var matched = pattern.match(\"xxabbbcyy\");\n\
             return (pattern.test(\"abc\") ? \"1\" : \"0\") + \"|\" + matched[0] + \"|\" + matched[1];"
        ),
        "1|abbbc|bbb"
    );
}

// ---------------------------------------------------------------------------
// 11. `Date`.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsDate.cpp:45-93 — a numeric construction
// names the year, the month, the day and the time of day; `:28-32` and `:62` —
// a text is read by the date grammar, a named zone deciding the instant;
// `:300-309` — `getTime` answers the instant in milliseconds since the epoch.
#[test]
fn capability_date() {
    let _vm_lock = vm_lock();
    assert_eq!(
        answer(
            "var date = new Date(2020, 5, 15, 12, 30, 45);\n\
             var epoch = new Date(\"1 Jan 1970 09:00:00 JST\");\n\
             return date.getYear() + \"-\" + date.getMonth() + \"-\" + date.getDate()\n\
                 + \"|\" + epoch.getTime();"
        ),
        "2020-5-15|0"
    );
}

// ---------------------------------------------------------------------------
// 12. The seeded random generator.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsRandomGenerator.cpp:244-352 — the class's
// constructor and members; `:262-285` — an integer first parameter is the seed;
// `:196-235` — `random32` answers the next 32-bit word from the MT19937
// generator (`tjsMT19937ar-cok.cpp`). Seed 1's first word is the engine's
// recorded answer, so the value is checked against the reference and not only
// against this implementation.
#[test]
fn capability_random() {
    let _vm_lock = vm_lock();
    assert_eq!(
        answer(
            "var first = new Math.RandomGenerator(1);\n\
             var again = new Math.RandomGenerator(1);\n\
             var other = new Math.RandomGenerator(2);\n\
             var word = first.random32();\n\
             return \"\" + word + \"|\" + ((word == again.random32()) ? \"same\" : \"differs\")\n\
                 + \"|\" + ((word == other.random32()) ? \"same\" : \"differs\");"
        ),
        "577090037|same|differs"
    );
}

// ---------------------------------------------------------------------------
// 13. The message table.
// ---------------------------------------------------------------------------

// reference/krkr2/cpp/core/tjs2/tjsMessage.cpp:39-46 — `AssignMessage` replaces
// a registered id's text and answers whether the id is registered;
// reference/krkr2/cpp/core/tjs2/tjsError.h:241-266 — `TJSDivideByZero` is a
// registered id, and a raise reads the text when it happens.
#[test]
fn capability_message_table() {
    let _vm_lock = vm_lock();
    let engine = engine();
    let default = default_text(TJS_DIVIDE_BY_ZERO)
        .expect("the divide-by-zero id is registered")
        .to_string();
    assert_eq!(default, "Division by zero");

    assert!(
        engine
            .assign_message(TJS_DIVIDE_BY_ZERO, "assigned: division by zero")
            .expect("the assignment is answered"),
        "a registered id is assignable"
    );
    // The raise reads the text when it happens, so a call after the assignment
    // prints the assigned text ...
    assert_eq!(
        message_of(&raise("var zero = 0; return 1 \\ zero;")),
        "assigned: division by zero"
    );
    // ... and so does every later one.
    assert_eq!(
        message_of(&raise("var zero = 0; return 2 \\ zero;")),
        "assigned: division by zero"
    );
    // An id the table does not hold is not assignable.
    assert!(
        !engine
            .assign_message("TJSNoSuchMessageId", "x")
            .expect("the assignment is answered"),
        "an unregistered id is not assignable"
    );
    assert!(
        engine
            .assign_message(TJS_DIVIDE_BY_ZERO, &default)
            .expect("the assignment is answered"),
        "the default text is restored"
    );
}

// ---------------------------------------------------------------------------
// 14. The text encodings a script storage is decoded from.
// ---------------------------------------------------------------------------

/// The `FE FE` cipher, mode 0, over UTF-16 code units.
///
/// reference/krkr2/cpp/core/base/TextStream.cpp:83-105 — the payload is the
/// UTF-16LE code units after the five-byte header `FE FE <mode> FF FE`, and
/// mode 0 XORs each unit that is at least `0x20` with `((ch & 0xfe) << 8) ^ 1`.
/// The transform is its own inverse, so the same code writes the container.
fn cipher(codes: &[u16]) -> Vec<u8> {
    let mut out = vec![0xFE, 0xFE, 0x00, 0xFF, 0xFE];
    for code in codes {
        let coded = if *code >= 0x20 {
            *code ^ (((*code & 0xfe) << 8) ^ 1)
        } else {
            *code
        };
        out.extend_from_slice(&coded.to_le_bytes());
    }
    out
}

// reference/krkr2/cpp/core/base/TextStream.cpp:19-56 — a byte-order mark
// selects the encoding, `FF FE` being UTF-16LE; `:83-137` — the `FE FE`
// container's header and its cipher payload. Both reach a script through
// `Array.load` (`tjsArray.cpp:246-262` opens the text stream), so the answer is
// the same two lines whichever form the storage takes.
#[test]
fn capability_encodings() {
    let _vm_lock = vm_lock();
    let dir = temp_dir("encodings");
    let lines = "first\r\nsecond";
    let codes: Vec<u16> = lines.encode_utf16().collect();

    let mut bom = vec![0xFF, 0xFE];
    for code in &codes {
        bom.extend_from_slice(&code.to_le_bytes());
    }
    fs::write(dir.join("bom.tjs"), &bom).expect("the BOM storage is written");
    fs::write(dir.join("container.tjs"), cipher(&codes)).expect("the container storage is written");

    let engine = engine();
    engine
        .set_data_dir(dir.to_str().expect("the temporary path is UTF-8"))
        .expect("the data directory is accepted");
    // The Rust executor reaches a storage through the stream host the
    // composition root installs; this check is that root for a bare engine.
    let previous = stream::install(Arc::new(FileStreams::local(dir.clone())));
    let answer_of = |name: &str| {
        let script = format!(
            "var lines = new Array();\n\
             lines.load(\"{name}\");\n\
             return (\"\" + lines.count) + \"|\" + lines[0] + \"|\" + lines[1];"
        );
        match run(Rc::clone(&engine), &script, "capability_encodings") {
            Ok(value) => text(&value),
            Err(error) => panic!("{name} did not load: {error:?}"),
        }
    };
    assert_eq!(answer_of("bom.tjs"), "2|first|second");
    assert_eq!(answer_of("container.tjs"), "2|first|second");

    stream::uninstall();
    if let Some(previous) = previous {
        stream::install(previous);
    }
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 15. The disassembler.
// ---------------------------------------------------------------------------

thread_local! {
    /// The records the console-output callback received.
    static DISASSEMBLY: RefCell<Vec<(c_int, String)>> = const { RefCell::new(Vec::new()) };
}

/// Records one console-output line, so `dump` can be read back.
extern "C" fn record_disassembly(level: c_int, message: *const c_char, _user: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: the VM hands a NUL-terminated UTF-8 string valid for the call.
    let line = unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .into_owned();
    DISASSEMBLY.with(|records| records.borrow_mut().push((level, line)));
}

// reference/krkr2/cpp/core/tjs2/tjsDisassemble.cpp:30-38 — `Disassemble` walks
// the block's code and prints one line per instruction as `<address>
// <mnemonic>`; reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1309-1332 —
// an uncaught failure prints the failing block's disassembly through the
// console output before it is reported.
#[test]
fn capability_disassemble() {
    let _vm_lock = vm_lock();
    let engine = engine();
    // SAFETY: the callback is a plain `extern "C" fn` that keeps no pointer
    // past the call, and the engine outlives it.
    unsafe { engine.set_log_cb(Some(record_disassembly), std::ptr::null_mut()) };
    DISASSEMBLY.with(|records| records.borrow_mut().clear());
    let error = engine
        .exec_script_cpp(
            "var zero = 0;\n\
             var numerator = 1;\n\
             var quotient = numerator \\ zero;\n\
             quotient;",
            "disassembly_target",
        )
        .expect_err("an uncaught integer division by zero is reported");
    assert!(
        error.to_string().contains("Division by zero"),
        "the failure names the division it could not perform: {error}"
    );

    let records = DISASSEMBLY.with(|records| records.borrow().clone());
    let instructions: Vec<&str> = records
        .iter()
        .filter(|(level, _)| *level == LOG_DEBUG)
        .map(|(_, line)| line.as_str())
        .filter(|line| {
            let mut fields = line.split(' ');
            let addressed = matches!(
                fields.next(),
                Some(address) if !address.is_empty() && address.chars().all(|c| c.is_ascii_digit())
            );
            let mnemonic = fields.next().unwrap_or("");
            addressed && !mnemonic.is_empty() && mnemonic.chars().all(|c| c.is_ascii_lowercase())
        })
        .collect();
    assert!(
        records
            .iter()
            .any(|(_, line)| line == "-- Disassembled VM code --"),
        "the failure prints the disassembly heading: {records:?}"
    );
    assert!(
        !instructions.is_empty(),
        "the dump prints the block's instructions: {records:?}"
    );
    // SAFETY: the callback is removed through the same entry it was set with,
    // so no record reaches it after this test returns.
    unsafe { engine.set_log_cb(None, std::ptr::null_mut()) };
}
