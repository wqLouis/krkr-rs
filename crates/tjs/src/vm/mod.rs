//! The Rust VM: the script columns that replace the vendored ones.
//!
//! The script language is the TJS2 dialect the games are written in. This
//! module holds its front end in Rust: the lexical analyser that turns
//! script text into tokens, the parser that turns the tokens into an
//! expression tree, and the code generator that turns the tree into the
//! intermediate code the VM executes.
//!
//! These columns replace the vendored tree beside them, in
//! `crates/tjs/cpp/tjs2/`: the analyser, the grammar and the
//! generator there are what this module is written against. The C
//! interface the vendored tree calls during the replacement is the
//! compile entry at the root of this module; the image it hands back
//! has its shape in `codegen::ffi`.
//!
//! The root of this module is the front end's own door: the compile entry,
//! the shipped seam the vendored VM calls to turn script text into the image
//! of a script block. The entry belongs here because it is where one enters
//! the front end — it drives the analyser, the parser and the generator, and
//! it is what the other side of the seam calls.
//!
//! The handle the entry returns is returned **even when the script does not
//! compile**: the error path needs the message, the position and the count
//! after the front end has failed.
//!
//! The conditional-compilation values go in and come back out, because they
//! outlive a script: a value one script sets is visible in the next one.
//!
//! # The unsafe code
//!
//! This module allows `unsafe` because the compile entry is the seam, and
//! the seam is where the raw pointers live. Every other module of the front
//! end denies it; the image module allows it for the one C string it cuts.

#![allow(unsafe_code)]

pub mod codegen;
pub mod commands;
pub mod lexer;
pub mod parser;
mod regexp_engine;
pub mod runtime;
mod stats;

pub use codegen::Generator;
pub use lexer::{LexError, Lexer, PpValues, Token, TokenKind, ValueRef};
pub use parser::{Commands, ParseError, Parsed, Parser};
pub use stats::{CompileStats, compile_stats, compile_stats_enabled, set_compile_stats_enabled};

// ---------------------------------------------------------------------------
// The compile entry: the script text in, the image of the script block out
// ---------------------------------------------------------------------------

use std::cell::RefCell;
use std::ffi::{CString, c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::vm::codegen::ffi::{
    Image, c_string, panic_message, tjs2_codegen_block, tjs2_pp_value, tjs2_pp_values,
};
use crate::vm::runtime::natives::date::DateError;
use crate::vm::runtime::natives::date_parse;
use crate::vm::runtime::number;

thread_local! {
    /// The conditional-compilation values one VM carries from script to
    /// script.
    ///
    /// The analyser takes them when a compile starts and returns them when it
    /// ends, so there is one set at a time and a compile never resets it. The
    /// C entry keeps its own explicit set, which the caller owns across its
    /// compiles.
    static PP_VALUES: RefCell<PpValues> = RefCell::new(PpValues::new());
}

/// Takes the current VM's conditional-compilation values for one compile.
pub(crate) fn take_pp_values() -> PpValues {
    PP_VALUES.with(|values| std::mem::take(&mut *values.borrow_mut()))
}

/// Returns one compile's conditional-compilation values to the current VM.
pub(crate) fn store_pp_values(values: PpValues) {
    PP_VALUES.with(|slot| *slot.borrow_mut() = values);
}

/// The compile succeeded.
pub const TJS2_SCRIPT_OK: c_int = 0;
/// The script does not parse.
pub const TJS2_SCRIPT_ERROR_SYNTAX: c_int = -1;
/// The front end panicked.
pub const TJS2_SCRIPT_ERROR_PANIC: c_int = -2;
/// A value is out of range.
pub const TJS2_SCRIPT_ERROR_RANGE: c_int = -3;
/// The handle is in a wrong state.
pub const TJS2_SCRIPT_ERROR_STATE: c_int = -4;

/// A compiled script block: the handle owns the image.
///
/// The name is the C name the header uses, so the two agree.
#[allow(non_camel_case_types)]
pub struct tjs2_script {
    /// The image of the script block.
    image: Box<Image>,
    /// The status of the compile.
    status: c_int,
    /// The message of the first failure.
    message: Option<CString>,
    /// The position of the first failure.
    position: c_int,
    /// The number of failures.
    count: c_int,
    /// Whether the script used a conditional-compilation statement.
    using_preprocessor: c_int,
    /// The conditional-compilation values the compile left behind.
    values: Vec<tjs2_pp_value>,
    /// The names the values point at.
    names: Vec<Vec<u16>>,
    /// The values, in the interface's shape.
    pp_values: tjs2_pp_values,
}

impl Drop for tjs2_script {
    fn drop(&mut self) {
        // the values' names point into the name buffers, so the names go
        // first
        self.names.clear();
        self.values.clear();
    }
}

/// Runs the given work, and turns a panic into the failure it carries.
fn guard<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(value) => Ok(value),
        Err(payload) => Err(panic_message(payload)),
    }
}

/// The handle of a front end that panicked.
///
/// The panic happened before the handle could be made, so this one is
/// made here: it carries the failure, and the caller reads the panic's
/// text with `tjs2_script_error_message` instead of losing it.
fn failed(message: &str) -> *mut tjs2_script {
    Box::into_raw(Box::new(tjs2_script {
        image: Box::new(Image::default()),
        status: TJS2_SCRIPT_ERROR_PANIC,
        message: Some(c_string(message)),
        position: -1,
        count: 0,
        using_preprocessor: 0,
        values: Vec::new(),
        names: Vec::new(),
        pp_values: tjs2_pp_values {
            values: std::ptr::null(),
            count: 0,
        },
    }))
}

/// Widens UTF-8 script text into UTF-16 code units, using an ASCII fast path.
fn script_to_utf16(script: &str) -> (Vec<u16>, bool, bool) {
    let bytes = script.as_bytes();
    let has_cr = bytes.contains(&b'\r');
    let has_nul = bytes.contains(&0);
    if script.is_ascii() {
        let mut units = Vec::with_capacity(bytes.len());
        units.extend(bytes.iter().map(|&byte| u16::from(byte)));
        (units, has_cr, has_nul)
    } else {
        let mut units = Vec::with_capacity(script.len());
        units.extend(script.encode_utf16());
        (units, has_cr, has_nul)
    }
}

/// Compiles a script into the image of its block, with the compile's mode.
///
/// The text is the script's own, and every source position and every string
/// constant in the image is counted in UTF-16 code units. `name` labels the
/// block: it becomes the top-level context's name, which is the label a raised
/// value's trace carries. `expression` compiles the text as one expression;
/// `result_needed` says whether the caller needs that expression's value.
///
/// # Errors
///
/// The first failure the front end reported, with its position. A panic in the
/// image builder is reported as [`ParseError::Generator`] with the panic's
/// text.
pub fn compile_with_mode(
    script: &str,
    name: &str,
    expression: bool,
    result_needed: bool,
) -> Result<Image, ParseError> {
    let (units, has_cr, has_nul) = script_to_utf16(script);
    let compiled = guard(|| {
        compile_units_owned(
            units,
            has_cr,
            has_nul,
            expression,
            result_needed,
            None,
            Some(name),
        )
    })
    .map_err(|message| ParseError::Generator { message })?;
    compiled.into_image()
}

/// Compiles a statement script into the image of its block.
///
/// This is the statement-and-discarded-result mode of
/// [`compile_with_mode`].
pub fn compile(script: &str, name: &str) -> Result<Image, ParseError> {
    compile_with_mode(script, name, false, false)
}

/// Compiles an expression, saying whether the caller needs its value.
///
/// This is the expression mode of [`compile_with_mode`].
pub(crate) fn compile_expression_result(
    expression: &str,
    name: &str,
    result_needed: bool,
) -> Result<Image, ParseError> {
    compile_with_mode(expression, name, true, result_needed)
}

/// The outcome of one compile of the front end.
struct Compiled {
    /// The image of the script block.
    image: Box<Image>,
    /// The first failure the parser reported.
    failure: Option<ParseError>,
    /// The panic the image builder reported, when no parse failure came first.
    builder: Option<String>,
    /// The number of failures the parser recovered from.
    count: usize,
    /// Whether the script used a conditional-compilation statement.
    using_preprocessor: bool,
    /// The conditional-compilation values the compile left behind.
    values: Vec<tjs2_pp_value>,
    /// The names the values point at.
    names: Vec<Vec<u16>>,
}

impl Compiled {
    /// The image, or the typed failure that kept it from being built.
    fn into_image(self) -> Result<Image, ParseError> {
        let Self {
            image,
            failure,
            builder,
            ..
        } = self;
        match (failure, builder) {
            (Some(error), _) => Err(error),
            (None, Some(message)) => Err(ParseError::Generator { message }),
            (None, None) => Ok(*image),
        }
    }

    /// The C handle of this compile.
    fn into_handle(self) -> *mut tjs2_script {
        let Self {
            image,
            failure,
            builder,
            count,
            using_preprocessor,
            values,
            names,
        } = self;
        let (status, message, position) = match (&failure, &builder) {
            (Some(error), _) => (
                TJS2_SCRIPT_ERROR_SYNTAX,
                Some(c_string(error.message())),
                error.position(),
            ),
            (None, Some(panic)) => (TJS2_SCRIPT_ERROR_PANIC, Some(c_string(panic)), -1),
            (None, None) => (TJS2_SCRIPT_OK, None, -1),
        };
        let handle = Box::new(tjs2_script {
            image,
            status,
            message,
            position,
            count: count as c_int,
            using_preprocessor: c_int::from(using_preprocessor),
            values,
            names,
            pp_values: tjs2_pp_values {
                values: std::ptr::null(),
                count: 0,
            },
        });
        let handle = Box::into_raw(handle);
        // SAFETY: the handle is live, and the values' buffer does not move.
        let handle = unsafe { &mut *handle };
        let base = handle.names.len() - handle.values.len();
        for (index, value) in handle.values.iter_mut().enumerate() {
            value.name = handle.names[base + index].as_ptr();
        }
        handle.pp_values = tjs2_pp_values {
            values: handle.values.as_ptr(),
            count: handle.values.len() as c_int,
        };
        handle as *mut tjs2_script
    }
}

/// Compiles one script's code units, for the C entry and for [`compile`].
///
/// The C entry and the Rust entry share this one compile path: the flags, the
/// conditional-compilation values and the name are the only inputs that
/// differ.
fn compile_units(
    units: &[u16],
    expression: bool,
    result_needed: bool,
    initial: Option<PpValues>,
    name: Option<&str>,
) -> Compiled {
    // The front end's own measurement: it is off by default, and a compile
    // that is not measured keeps no clock.
    let measurement = stats::Measurement::start();

    let lexer = match (expression, initial) {
        (false, Some(values)) => Lexer::with_values(units, values),
        (true, Some(values)) => Lexer::expression_with_values(units, result_needed, values),
        (false, None) => Lexer::new(units),
        (true, None) => Lexer::expression(units, result_needed),
    };

    finish_compile(measurement, lexer, Some(units), name)
}

fn compile_units_owned(
    units: Vec<u16>,
    has_cr: bool,
    has_nul: bool,
    expression: bool,
    result_needed: bool,
    initial: Option<PpValues>,
    name: Option<&str>,
) -> Compiled {
    let measurement = stats::Measurement::start();
    // If CR or NUL is present, prebuild `line_table` source because the lexer
    // modifies `\r\n` and truncates at NUL; otherwise `lexer.source_units()` holds
    // the unmodified units without duplicating the buffer.
    let orig_lines_buf = (has_cr || has_nul).then(|| units.clone());
    let lexer = Lexer::from_owned(units, has_cr, expression, result_needed, initial);
    finish_compile(measurement, lexer, orig_lines_buf.as_deref(), name)
}

fn finish_compile(
    measurement: stats::Measurement,
    mut lexer: Lexer,
    original_units: Option<&[u16]>,
    name: Option<&str>,
) -> Compiled {
    let mut generator = Generator::new();
    // The parse window holds the lexer, the parser and the generator: the two
    // timed columns write their own times into the totals, and what is left of
    // the window is the parser's own time. The generator's work is measured at
    // the seam the parser drives it through.
    let (parsed, parse_ns) =
        measurement.timed(|| Parser::new(&mut lexer, stats::Timed::new(&mut generator)).parse());

    // The block's name is the top-level context's name, which is the label a
    // trace and a diagnostic carry. The C entry supplies none, so its
    // top-level context keeps the grammar's name.
    if let Some(name) = name
        && !name.is_empty()
    {
        generator.current_mut().name = Some(name.to_string());
    }

    // The image of the script block, and the block's line table.
    let mut image = Box::new(Image::default());
    image.generator = generator;
    let source_units = original_units.unwrap_or_else(|| lexer.source_units());
    let code_units_len = source_units.len() as u64;
    let (built, image_ns) = measurement.timed(|| {
        image.lines = crate::vm::codegen::ffi::line_table(source_units);
        crate::vm::codegen::ffi::build_image(&mut image)
    });

    // The conditional-compilation values the script left behind.
    let mut names: Vec<Vec<u16>> = Vec::new();
    let mut values: Vec<tjs2_pp_value> = Vec::new();
    for (name, value) in lexer.conditional_values().iter() {
        let units: Vec<u16> = name.encode_utf16().collect();
        let length = units.len() as c_int;
        names.push(units);
        values.push(tjs2_pp_value {
            name: std::ptr::null(),
            name_length: length,
            integer: value as i64,
        });
    }

    // The whole compile's time, and the phases it holds.
    let total_ns = measurement.elapsed_ns();
    measurement.finish(total_ns, parse_ns, image_ns, code_units_len);

    Compiled {
        image,
        failure: parsed.first_error,
        builder: built.err(),
        count: parsed.error_count,
        using_preprocessor: lexer.using_preprocessor(),
        values,
        names,
    }
}

/// The conditional-compilation values one C compile is given, read from the C
/// record.
///
/// # Safety
///
/// `values.values` must be readable for `values.count` records when it is not
/// null, and every record's `name` must be readable for its `name_length` code
/// units when it is not null.
unsafe fn given_values(values: &tjs2_pp_values) -> Vec<(String, i32)> {
    if values.values.is_null() {
        return Vec::new();
    }
    // SAFETY: the caller promises the values are readable.
    let records = unsafe { std::slice::from_raw_parts(values.values, values.count as usize) };
    let mut given = Vec::with_capacity(records.len());
    for record in records {
        if record.name.is_null() {
            continue;
        }
        // SAFETY: the caller promises the name is readable.
        let units = unsafe { std::slice::from_raw_parts(record.name, record.name_length as usize) };
        given.push((String::from_utf16_lossy(units), record.integer as i32));
    }
    given
}

/// Compiles script text into the image of a script block.
///
/// The text is UTF-16 code units, and every source
/// position and every string constant is counted in code units.
///
/// The handle is returned even when the script does not compile; the
/// failure is then read with `tjs2_script_status` and the
/// `tjs2_script_error_*` calls.
///
/// # Safety
///
/// `script` must be readable for `length` code units, and `values` must be
/// readable when it is not null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_compile(
    script: *const u16,
    length: u32,
    expression: c_int,
    result_needed: c_int,
    values: *const tjs2_pp_values,
) -> *mut tjs2_script {
    match guard(|| {
        if script.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: the caller promises the text is readable.
        let units = unsafe { std::slice::from_raw_parts(script, length as usize) };
        let given = if values.is_null() {
            Vec::new()
        } else {
            // SAFETY: the caller promises the record and every name it points
            // at are readable.
            unsafe { given_values(&*values) }
        };
        let mut initial = PpValues::new();
        for (name, value) in given {
            initial.set(&name, value);
        }
        compile_units(
            units,
            expression != 0,
            result_needed != 0,
            Some(initial),
            None,
        )
        .into_handle()
    }) {
        Ok(handle) => handle,
        // the front end panicked: the handle carries the failure, so the
        // panic's text is not lost
        Err(panic) => failed(&panic),
    }
}

// ---------------------------------------------------------------------------
// The text-to-number entry: the one number rule, in the C shape
// ---------------------------------------------------------------------------

/// The kind a number the entry read: an integer (the C `TJS2_NUMBER_INTEGER`).
const NUMBER_INTEGER: c_int = 0;
/// The kind a number the entry read: a real (the C `TJS2_NUMBER_REAL`).
const NUMBER_REAL: c_int = 1;

/// Reads the number at the start of a NUL-terminated UTF-16 text.
///
/// `kind` answers 0 for an integer and 1 for a real, and the value is written
/// to `integer` or to `real`. `consumed` answers the number of code units the
/// number occupies; its sign and the spaces after that sign are part of them.
///
/// Answers 1 when the text begins with a number, and 0, with the outputs
/// untouched, when it does not.
///
/// # Safety
///
/// `text` must be NUL-terminated and readable up to the terminator, and every
/// output pointer must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_number_parse(
    text: *const u16,
    kind: *mut c_int,
    integer: *mut i64,
    real: *mut f64,
    consumed: *mut usize,
) -> c_int {
    if text.is_null() {
        return 0;
    }
    // the text ends at its terminator, which is never part of a number
    let mut length = 0usize;
    // SAFETY: the caller promises the text is readable up to its terminator.
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: the caller promises the text is readable up to its terminator.
    let units = unsafe { std::slice::from_raw_parts(text, length) };
    let Ok(parsed) = number::parse(units) else {
        return 0;
    };
    // SAFETY: the caller promises every output pointer is writable.
    unsafe {
        match parsed.number {
            number::Number::Integer(value) => {
                *kind = NUMBER_INTEGER;
                *integer = value;
            }
            number::Number::Real(value) => {
                *kind = NUMBER_REAL;
                *real = value;
            }
        }
        *consumed = parsed.consumed;
    }
    1
}

// ---------------------------------------------------------------------------
// The text-to-date entry: the one date rule, in the C shape
// ---------------------------------------------------------------------------

/// The date the entry read: the text names an instant.
const DATE_OK: c_int = 0;
/// The date the entry read: the text is not a date the grammar reads.
const DATE_FORMAT: c_int = 1;
/// The date the entry read: the fields name no instant.
const DATE_TIMESTAMP: c_int = 2;

/// Reads a date from a NUL-terminated UTF-16 text.
///
/// `system_offset` is the system zone's standard offset in seconds east of
/// UTC. Answers [`DATE_OK`] with the epoch seconds written to `seconds`,
/// [`DATE_FORMAT`] when the text is not a date the grammar reads, and
/// [`DATE_TIMESTAMP`] when the fields name no instant. The outputs are written
/// only on [`DATE_OK`].
///
/// # Safety
///
/// `text` must be NUL-terminated and readable up to the terminator, and
/// `seconds` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_date_parse(
    text: *const u16,
    system_offset: i64,
    seconds: *mut i64,
) -> c_int {
    if text.is_null() {
        return DATE_FORMAT;
    }
    // the text ends at its terminator, which is never part of a date
    let mut length = 0usize;
    // SAFETY: the caller promises the text is readable up to its terminator.
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: the caller promises the text is readable up to its terminator.
    let units = unsafe { std::slice::from_raw_parts(text, length) };
    match date_parse::parse(units, system_offset) {
        Ok(value) => {
            // SAFETY: the caller promises the seconds pointer is writable.
            unsafe { *seconds = value };
            DATE_OK
        }
        Err(DateError::CannotParse) => DATE_FORMAT,
        Err(DateError::InvalidTimestamp) => DATE_TIMESTAMP,
    }
}

/// Frees the handle and every buffer of the image it owns.
///
/// # Safety
///
/// `script` must be a handle from `tjs2_script_compile` that has not been
/// freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_free(script: *mut tjs2_script) {
    if script.is_null() {
        return;
    }
    // SAFETY: the caller promises the handle is live and not freed.
    drop(unsafe { Box::from_raw(script) });
}

/// The status of the compile: `TJS2_SCRIPT_OK` or a negative code.
///
/// # Safety
///
/// `script` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_status(script: *const tjs2_script) -> c_int {
    // SAFETY: the caller promises the handle is live.
    unsafe { script.as_ref() }
        .map(|script| script.status)
        .unwrap_or(TJS2_SCRIPT_ERROR_PANIC)
}

/// The message of the first failure; owned by the handle.
///
/// # Safety
///
/// `script` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_error_message(script: *const tjs2_script) -> *const c_char {
    // SAFETY: the caller promises the handle is live.
    let Some(script) = (unsafe { script.as_ref() }) else {
        return std::ptr::null();
    };
    script
        .message
        .as_ref()
        .map(|message| message.as_ptr())
        .unwrap_or(std::ptr::null())
}

/// The source position of the first failure, in code units from the start
/// of the script.
///
/// # Safety
///
/// `script` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_error_position(script: *const tjs2_script) -> c_int {
    // SAFETY: the caller promises the handle is live.
    unsafe { script.as_ref() }
        .map(|script| script.position)
        .unwrap_or(-1)
}

/// The number of failures the front end counted.
///
/// # Safety
///
/// `script` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_error_count(script: *const tjs2_script) -> c_int {
    // SAFETY: the caller promises the handle is live.
    unsafe { script.as_ref() }
        .map(|script| script.count)
        .unwrap_or(0)
}

/// Whether the script used a conditional-compilation statement.
///
/// # Safety
///
/// `script` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_using_preprocessor(script: *const tjs2_script) -> c_int {
    // SAFETY: the caller promises the handle is live.
    unsafe { script.as_ref() }
        .map(|script| script.using_preprocessor)
        .unwrap_or(0)
}

/// The image of the script block; owned by the handle.
///
/// # Safety
///
/// `script` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_block_image(
    script: *const tjs2_script,
) -> *const tjs2_codegen_block {
    // SAFETY: the caller promises the handle is live.
    let Some(script) = (unsafe { script.as_ref() }) else {
        return std::ptr::null();
    };
    script
        .image
        .block
        .as_ref()
        .map(|block| block as *const tjs2_codegen_block)
        .unwrap_or(std::ptr::null())
}

/// The conditional-compilation values the compile left behind; owned by the
/// handle.
///
/// # Safety
///
/// `script` must be a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_script_pp_values(
    script: *const tjs2_script,
) -> *const tjs2_pp_values {
    // SAFETY: the caller promises the handle is live.
    let Some(script) = (unsafe { script.as_ref() }) else {
        return std::ptr::null();
    };
    &script.pp_values as *const tjs2_pp_values
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;

    use super::*;

    /// A panic in the front end is a failure the caller can read: the
    /// handle carries the panic's text.
    ///
    /// The reference raises on a failure of the compile
    /// (`reference/cpp/core/tjs2/tjsScriptBlock.cpp:444-446`), and the
    /// message it raises with is the first failure's
    /// (`reference/cpp/core/tjs2/tjsError.h:288`).
    #[test]
    fn a_panic_is_an_error_value() {
        let message = guard(|| -> () { panic!("the front end panicked") }).unwrap_err();
        assert_eq!(message, "the front end panicked");
        let handle = failed(&message);
        // SAFETY: the handle is live and not freed.
        unsafe {
            assert_eq!(tjs2_script_status(handle), TJS2_SCRIPT_ERROR_PANIC);
            let text = tjs2_script_error_message(handle);
            assert!(!text.is_null(), "the handle carries the message");
            assert_eq!(
                CStr::from_ptr(text).to_string_lossy(),
                "the front end panicked"
            );
            tjs2_script_free(handle);
        }
    }

    /// The front end's measurement is off until it is switched on, and a
    /// measured compile lands in the totals with its phases.
    ///
    /// The measurement is the front end's own account of where a compile's
    /// time went: the analyser times its tokens, the generator times the
    /// commands the parser drives it with, and the parser's own time is what
    /// the parse window holds besides the two.
    #[test]
    fn a_measured_compile_lands_in_the_totals() {
        assert!(
            !compile_stats_enabled(),
            "the measurement is off until a run asks for it"
        );
        let script = "var a = 1;\nfunction f(x) { return x + a; }\n";
        let units: Vec<u16> = script.encode_utf16().collect();
        let before = compile_stats();
        set_compile_stats_enabled(true);
        // SAFETY: the units are readable for the length the call takes, and
        // the null values pointer means "no conditional-compilation values".
        let handle = unsafe {
            tjs2_script_compile(units.as_ptr(), units.len() as u32, 0, 0, std::ptr::null())
        };
        assert!(!handle.is_null(), "the entry returned a handle");
        // SAFETY: the handle is live and not freed.
        unsafe {
            tjs2_script_free(handle);
        }
        let after = compile_stats();
        set_compile_stats_enabled(false);

        assert!(
            after.compiles > before.compiles,
            "the compile was counted: {} -> {}",
            before.compiles,
            after.compiles
        );
        assert!(
            after.code_units >= before.code_units + units.len() as u64,
            "the compile read its script: {} -> {}",
            before.code_units,
            after.code_units
        );
        assert!(
            after.bytes >= before.bytes + units.len() as u64 * 2,
            "the compile read its script's bytes: {} -> {}",
            before.bytes,
            after.bytes
        );
        assert!(
            after.total_ms > before.total_ms,
            "the compile was timed: {} -> {}",
            before.total_ms,
            after.total_ms
        );
        assert!(
            after.lexer_ms > before.lexer_ms,
            "the analyser timed its tokens: {} -> {}",
            before.lexer_ms,
            after.lexer_ms
        );
        let phases = after.lexer_ms + after.parser_ms + after.generator_ms + after.image_ms;
        assert!(
            after.total_ms + 1.0 >= phases,
            "the phases fit in the compile: {} against {}",
            after.total_ms,
            phases
        );
    }
}
