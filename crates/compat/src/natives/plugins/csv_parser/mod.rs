//! The `CSVParser` plugin class.
//!
//! The class parses CSV text — an in-memory string or a storage file — into
//! rows of field strings. A row is handed back one at a time through
//! `getNextLine`, or passed to a `target.doLine(fields, lineNo)` callback by
//! `parse` and `parseStorage`.
//!
//! The field split has a few observable rules that a conventional CSV reader
//! does not follow. A closing quote is followed by the rest of the field up to
//! the next separator. A quoted field that runs past the end of a physical
//! line continues on the next one, joined with the configured `newline`. An
//! empty physical line is still a row, and carries an empty field array.
//!
//! The parsing state — the character cursor, separator, newline, line number
//! and constructor target — belongs to each object. The class and every
//! instance read their members from one Rust member table.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, DropHook, MemberFn, NativeInstance};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Closure;
use tjs::{DetachedValue, NativeClass, Tjs2Engine, Tjs2ValueId, TjsValue, Variant};

use super::super::system::{resolve, tjs_string_to_integer};
use crate::native_util::services;
use crate::natives::construct;
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError};

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

/// A native failure with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// Read a text argument: only a text and the empty value are texts here.
fn strict_string(value: &Variant, member: &str) -> Result<String, ObjectError> {
    match value {
        Variant::String(text) => Ok(text.to_string()),
        Variant::Void => Ok(String::new()),
        other => Err(engine_error(format!(
            "CSVParser.{member}: cannot convert a {} value to a string",
            other.type_name()
        ))),
    }
}

/// The loose text form used for the constructor's `newline` argument.
fn loose_string(value: Option<&Variant>) -> String {
    match value {
        Some(Variant::String(text)) => text.to_string(),
        Some(Variant::Integer(number)) => number.to_string(),
        Some(Variant::Real(number)) => number.to_string(),
        Some(Variant::Void | Variant::Octet(_) | Variant::Object(_)) | None => String::new(),
    }
}

/// Read an argument as an integer, refusing the kinds the conversion has no
/// integer form for.
fn strict_integer(value: &Variant) -> Result<i64, String> {
    match value {
        Variant::Integer(number) => Ok(*number),
        Variant::Real(_) => value.to_integer().map_err(|error| error.to_string()),
        Variant::String(text) => Ok(tjs_string_to_integer(&text.to_string())),
        Variant::Void => Ok(0),
        Variant::Octet(_) => Err("value is an octet, not an integer".to_string()),
        Variant::Object(closure) if closure.is_null() => {
            Err("value is null, not an integer".to_string())
        }
        Variant::Object(_) => Err("value is an object, not an integer".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Character source
// ---------------------------------------------------------------------------

/// A character cursor over decoded text.
struct IFileStr {
    chars: Vec<char>,
    pos: usize,
}

impl IFileStr {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
        }
    }

    /// The next character, or none at the end of the input.
    fn getc(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    /// Step back one character, never before the start.
    fn ungetc(&mut self) {
        if self.pos > 0 {
            self.pos -= 1;
        }
    }

    fn eof(&self) -> bool {
        self.pos >= self.chars.len()
    }

    /// Consume one line terminator, treating `\r\n` as one unit. A lone `\r`
    /// that is not followed by `\n` is pushed back.
    fn end_of_line(&mut self, c: char) -> bool {
        let eol = c == '\r' || c == '\n';
        if c == '\r' {
            let next = self.getc();
            if !self.eof() && next != Some('\n') {
                self.ungetc();
            }
        }
        eol
    }

    /// Append the next physical line, without its terminator, to `out`.
    fn add_next_line(&mut self, out: &mut Vec<char>) -> bool {
        let mut length = 0usize;
        loop {
            match self.getc() {
                None => return length > 0,
                Some(c) => {
                    if self.end_of_line(c) {
                        return true;
                    }
                    out.push(c);
                    length += 1;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Per-instance state
// ---------------------------------------------------------------------------

/// The state one `CSVParser` object owns.
///
/// `target` is the object passed to the constructor, or none when `parse`
/// should call back into the object the method was invoked on. `line` is the
/// scratch buffer a quoted field may extend across physical lines.
struct CsvParserInst {
    target: Option<Variant>,
    file: Option<IFileStr>,
    line_no: i64,
    separator: char,
    newline: String,
    line: Vec<char>,
}

impl Default for CsvParserInst {
    fn default() -> Self {
        Self {
            target: None,
            file: None,
            line_no: 0,
            separator: ',',
            newline: "\r\n".to_string(),
            line: Vec::new(),
        }
    }
}

impl CsvParserInst {
    fn clear(&mut self) {
        self.file = None;
    }

    fn add_line(&mut self) -> bool {
        match self.file.as_mut() {
            Some(file) => file.add_next_line(&mut self.line),
            None => false,
        }
    }

    /// The first index at or after `start` holding `ch`.
    fn find(line: &[char], ch: char, start: usize) -> usize {
        let start = start.min(line.len());
        match line[start..].iter().position(|&c| c == ch) {
            Some(offset) => start + offset,
            None => line.len(),
        }
    }

    fn init(&mut self, text: &str) {
        self.clear();
        self.file = Some(IFileStr::new(text));
        self.line_no = 0;
    }

    /// The next row, or none once the character source is exhausted.
    fn next_line(&mut self, host: &Tjs2Engine) -> Result<Option<DetachedValue>, ObjectError> {
        self.line.clear();
        if self.add_line() {
            self.line_no += 1;
            let fields = construct::array(host).map_err(engine_error)?;
            self.split(host, fields.raw_id())?;
            Ok(Some(fields))
        } else {
            self.clear();
            Ok(None)
        }
    }

    /// Append the fields of `self.line` to the array `fields`.
    fn split(&mut self, host: &Tjs2Engine, fields: Tjs2ValueId) -> Result<(), ObjectError> {
        if self.line.is_empty() {
            return Ok(());
        }

        let mut count: i64 = 0;
        let mut i: usize = 0;
        loop {
            let (field, j): (String, usize) = if i < self.line.len() && self.line[i] == '"' {
                i += 1;
                let mut value = String::new();
                let mut jj = i;
                'inner: loop {
                    while jj < self.line.len() {
                        if self.line[jj] == '"' {
                            jj += 1;
                            if self.line.get(jj).copied() != Some('"') {
                                let end = Self::find(&self.line, self.separator, jj);
                                while jj < end {
                                    value.push(self.line[jj]);
                                    jj += 1;
                                }
                                break 'inner (value, jj);
                            }
                        }
                        value.push(self.line[jj]);
                        jj += 1;
                    }
                    value.push_str(&self.newline);
                    if !self.add_line() {
                        break 'inner (value, jj);
                    }
                }
            } else {
                let end = Self::find(&self.line, self.separator, i);
                (self.line[i..end].iter().collect(), end)
            };

            host.set_member(fields, &count.to_string(), &TjsValue::String(field))
                .map_err(|error| {
                    engine_error(format!("CSVParser: could not set field {count}: {error}"))
                })?;
            count += 1;

            i = j + 1;
            if j >= self.line.len() {
                break;
            }
        }
        Ok(())
    }

    /// Drive `doLine(fields, lineNo)` for every remaining row.
    fn parse(
        &mut self,
        host: &Tjs2Engine,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if self.file.is_none() {
            return Ok(());
        }
        let stored = match &self.target {
            Some(Variant::Object(closure)) if !closure.is_null() => {
                Some(Variant::Object(closure.clone()))
            }
            Some(_) => None,
            None => None,
        };
        let target: Option<&dyn Dispatch> = match &stored {
            Some(Variant::Object(closure)) => closure.object().map(|object| object.as_ref()),
            Some(_) => None,
            None => objthis,
        };
        let Some(target) = target else {
            return Ok(());
        };
        let do_line = TjsString::from("doLine");
        match target.prop_get(&do_line, MemberFlags::NONE, Some(target)) {
            Ok(Variant::Void) => return Ok(()),
            Ok(_) => {}
            Err(
                ObjectError::MemberNotFound
                | ObjectError::MemberMustExist
                | ObjectError::CallNotServed,
            ) => {
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        while let Some(fields) = self.next_line(host)? {
            let fields = array_value(host, fields)?;
            let arguments = [fields, Variant::Integer(self.line_no)];
            target.func_call(&do_line, Some(&arguments), Some(target))?;
        }
        self.clear();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Storage and value bridges
// ---------------------------------------------------------------------------

/// Read `filename` through the attached storage and decode it.
fn read_storage_text(
    engine: *mut c_void,
    filename: &str,
    utf8: bool,
) -> Result<String, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("CSVParser: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    let services = services(&ctx);
    let Some(storage) = services.storage() else {
        return Err(engine_error("CSVParser: no storage attached"));
    };
    // SAFETY: the host owns the attached storage and keeps it alive for the
    // binding's lifetime, which covers this call.
    let bytes = unsafe { &*storage }
        .read(strip_file_media(filename))
        .map_err(|error| engine_error(format!("CSVParser: {error}")))?;
    if utf8 {
        String::from_utf8(bytes).map_err(|error| engine_error(format!("CSVParser: UTF-8: {error}")))
    } else {
        crate::text::decode_text(&bytes, crate::text::TextEncoding::Detect).map_err(engine_error)
    }
}

/// The callable value a script row array becomes.
fn array_value(host: &Tjs2Engine, value: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), value)
        .map_err(|error| engine_error(format!("CSVParser: could not publish a row: {error}")))?;
    let object: Rc<dyn Dispatch> = Rc::new(handle);
    Ok(Variant::Object(Closure::bound(object)))
}

/// The engine a bound member runs on.
fn bound_engine(engine: *mut c_void, member: &str) -> Result<&'static Tjs2Engine, ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error(format!("CSVParser.{member}: compat context is not bound")))?;
    Ok(resolved.engine())
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// The payload installed by `new CSVParser(target?, separator?, newline?)`.
fn make_payload(arguments: &[Variant]) -> Result<CsvParserInst, ObjectError> {
    let mut payload = CsvParserInst::default();
    if let Some(target) = arguments.first() {
        match target {
            Variant::Object(closure) if closure.is_null() => {}
            Variant::Object(_) => payload.target = Some(target.clone()),
            Variant::Void
            | Variant::Integer(_)
            | Variant::Real(_)
            | Variant::String(_)
            | Variant::Octet(_) => {
                return Err(engine_error(
                    "CSVParser: the target argument cannot be converted to an object",
                ));
            }
        }
    }
    if let Some(separator) = arguments.get(1) {
        let code = strict_integer(separator)
            .map_err(|error| engine_error(format!("CSVParser: separator: {error}")))?;
        let unit = code.rem_euclid(i64::from(u16::MAX) + 1);
        payload.separator = char::from_u32(unit as u32)
            .ok_or_else(|| engine_error("CSVParser: separator is not a character"))?;
    }
    if let Some(newline) = arguments.get(2) {
        payload.newline = loose_string(Some(newline));
    }
    Ok(payload)
}

/// The cleanup an instance attaches to its payload.
fn cleanup() -> DropHook<CsvParserInst> {
    Rc::new(|payload| {
        payload.clear();
        payload.target = None;
    })
}

// ---------------------------------------------------------------------------
// Member table
// ---------------------------------------------------------------------------

/// The one class object and member table this class publishes.
fn csv_parser_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "CSVParser",
            native_seam::instance(move |payload: &mut CsvParserInst, arguments, _objthis| {
                bound_engine(engine, "CSVParser")?;
                *payload = make_payload(arguments)?;
                Ok(Variant::Void)
            }),
        ),
        (
            "init",
            native_seam::instance(move |payload: &mut CsvParserInst, arguments, _objthis| {
                bound_engine(engine, "init")?;
                let text = arguments
                    .first()
                    .ok_or_else(|| engine_error("CSVParser.init requires 1 argument"))?;
                payload.init(&strict_string(text, "init")?);
                Ok(Variant::Void)
            }),
        ),
        (
            "initStorage",
            native_seam::instance(move |payload: &mut CsvParserInst, arguments, _objthis| {
                bound_engine(engine, "initStorage")?;
                let filename = arguments
                    .first()
                    .ok_or_else(|| engine_error("CSVParser.initStorage requires 1 argument"))?;
                let filename = strict_string(filename, "initStorage")?;
                let utf8 = match arguments.get(1) {
                    Some(value) => loose_integer(value) != 0,
                    None => false,
                };
                payload.init(&read_storage_text(engine, &filename, utf8)?);
                Ok(Variant::Void)
            }),
        ),
        (
            "getNextLine",
            native_seam::instance(move |payload: &mut CsvParserInst, _arguments, _objthis| {
                let host = bound_engine(engine, "getNextLine")?;
                match payload.next_line(host)? {
                    Some(fields) => array_value(host, fields),
                    None => Ok(Variant::Void),
                }
            }),
        ),
        (
            "parse",
            native_seam::instance(move |payload: &mut CsvParserInst, arguments, objthis| {
                let host = bound_engine(engine, "parse")?;
                if let Some(text) = arguments.first() {
                    payload.init(&strict_string(text, "parse")?);
                }
                payload.parse(host, objthis)?;
                Ok(Variant::Void)
            }),
        ),
        (
            "parseStorage",
            native_seam::instance(move |payload: &mut CsvParserInst, arguments, objthis| {
                let host = bound_engine(engine, "parseStorage")?;
                if let Some(filename) = arguments.first() {
                    let filename = strict_string(filename, "parseStorage")?;
                    let utf8 = match arguments.get(1) {
                        Some(value) => loose_integer(value) != 0,
                        None => false,
                    };
                    payload.init(&read_storage_text(engine, &filename, utf8)?);
                }
                payload.parse(host, objthis)?;
                Ok(Variant::Void)
            }),
        ),
        (
            "currentLineNumber",
            native_seam::property::<CsvParserInst>(
                |payload| Ok(Variant::Integer(payload.line_no)),
                Some(|_payload: &mut CsvParserInst, _value: &Variant| {
                    Err(engine_error(
                        "CSVParser.currentLineNumber cannot be written",
                    ))
                }),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "CSVParser",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            bound_engine(engine, "CSVParser")?;
            let instance = NativeInstance::with_drop(
                class,
                "CSVParser",
                make_payload(arguments)?,
                Some(cleanup()),
            );
            let receiver: Rc<dyn Dispatch> = instance;
            native_seam::class_named_constructor(class, &receiver, make_payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        bound_engine(engine, "CSVParser")?;
        let instance = NativeInstance::with_drop(
            class,
            "CSVParser",
            CsvParserInst::default(),
            Some(cleanup()),
        );
        let native: Rc<dyn native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        native_seam::class_named_constructor(class, receiver, make_payload)?;
        Ok(Some(instance))
    });
    class
}

/// The failure a class-level write to an instance member answers with.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The loose integer form of the optional encoding flag.
fn loose_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Publish the `CSVParser` class on the VM global.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    engine
        .register_rust_class(csv_parser_class(engine.raw() as *mut c_void))
        .map_err(CompatError::Register)
}
