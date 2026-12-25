//! Running one compiled script: the text in, the top-level call out.
//!
//! The entries below are the ones a host calls instead of the engine's own
//! execute and evaluate entries: each compiles the text with the front end,
//! builds the block the image describes, and runs the block's top-level
//! context against the scope's global object. The object that context reaches
//! is the scope's [`GlobalObject`](crate::vm::runtime::global::GlobalObject), so
//! a script that creates an engine object, reads its members and calls it is
//! running in the Rust executor while the values are still the engine's.
//!
//! # The receiver and the global
//!
//! The top-level call's receiver is the scope's global object, which is also the
//! machine's global. A top-level script runs in the global scope, so a `var` the
//! script declares and a `function` it declares are both members of that one
//! object and outlive the call. The block's top-level context is the code's own
//! structure; it does not receive the script's members. A caller that supplies a
//! context runs the same top-level context with that object as its receiver,
//! which is the execution context the compatibility surface exposes.
//!
//! # The global object and the engine's
//!
//! The scope keeps one global object, so a member one call declares is there
//! for the next: the object owns the members and the class objects and asks the
//! engine's global object as one source for a name it does not hold, which is
//! where the resolution order is written ([`crate::vm::runtime::global`]). A
//! declared function is a member of that object, so it is callable by the call
//! that follows whether the object it was declared on is the global object or a
//! context's.

use std::cell::RefCell;
use std::rc::Rc;

use crate::vm::runtime::bridge::CHandle;
use crate::vm::runtime::bridge::{
    SharedGlobals, flush_globals, global_members, global_object, scope_global,
};
use crate::vm::runtime::exec::build::{Block, BuildError};
use crate::vm::runtime::exec::source::ScriptText;
use crate::vm::runtime::exec::throw::Unwind;
use crate::vm::runtime::exec::throw::{self, FrameTrace};
use crate::vm::runtime::exec::{Fault, Machine};
use crate::vm::runtime::global::GlobalObject;
use crate::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::Variant;
use crate::vm::{ParseError, compile, compile_expression_result};
use crate::{RetainedValue, Tjs2Engine, Tjs2ValueId, TjsValue};

/// The log sink the current script entry reports through.
pub(crate) type LogSink = Box<dyn Fn(i32, &str)>;

thread_local! {
    static LOG_SINK: RefCell<Option<LogSink>> = const { RefCell::new(None) };
}

/// Runs `run` with `sink` as the active script-entry log sink.
pub(crate) fn with_log_sink<R>(sink: Option<LogSink>, run: impl FnOnce() -> R) -> R {
    let previous = LOG_SINK.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), sink));
    let result = run();
    LOG_SINK.with(|slot| *slot.borrow_mut() = previous);
    result
}

/// Reports one message to the active script-entry log sink, when there is one.
pub(crate) fn emit_log(level: i32, message: &str) {
    LOG_SINK.with(|slot| {
        if let Some(sink) = slot.borrow().as_ref() {
            sink(level, message);
        }
    });
}

/// The reason a script did not run.
///
/// Every branch carries the typed failure its own part returned: the front
/// end's compile failure, the builder's, a code fault, or an object the
/// executor reached refusing an entry.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EngineError {
    /// The script text does not compile.
    #[error(transparent)]
    Compile(#[from] ParseError),
    /// The compiled image does not describe a block.
    #[error(transparent)]
    Build(#[from] BuildError),
    /// The block's top-level code raised or reached an instruction this
    /// interpreter does not run.
    #[error(transparent)]
    Run(#[from] Unwind),
    /// An object the code reached refused the entry.
    #[error(transparent)]
    Object(#[from] ObjectError),
    /// The engine did not hand out its global object.
    #[error("the engine has no global object: {0}")]
    Global(String),
    /// The engine refused the execution context.
    #[error("the execution context cannot be used: {0}")]
    Context(String),
}

/// The reason a script answer cannot leave the runtime.
///
/// A scalar crosses as itself, and an object crosses as the engine's handle or
/// as a retention of it. The retained form publishes an object the Rust object
/// model owns behind an engine anchor; the plain host value has no anchor to
/// carry, so it refuses such an object rather than reporting an empty value.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AnswerError {
    /// The answer is an object with no engine handle.
    #[error(
        "the script result is an object with no engine handle; it cannot cross the VM boundary"
    )]
    ObjectWithoutHandle,
    /// The engine refused to retain an object answer.
    #[error("the script result could not be retained: {0}")]
    Retain(String),
}

/// A script failure and the frames the code passed before it surfaced.
///
/// The trace is innermost first. A failure raised before any code ran — a
/// compile, a block build, or the global object's own refusal — has an empty
/// trace.
#[derive(Debug)]
pub struct ScriptFailure {
    /// The executor failure.
    pub error: Box<EngineError>,
    /// The frames the code passed, innermost first.
    pub trace: Vec<FrameTrace>,
    /// The label of the script the failure belongs to.
    name: String,
    /// The source line the failure names, before the offset of that script.
    line: Option<usize>,
    /// The line-number offset the script's caller gave its block.
    lineofs: i32,
    /// The script the reported line belongs to.
    ///
    /// It is the script of the innermost frame that can be placed, which is not
    /// always the block this entry ran: a declared function keeps the text of
    /// the script that declared it.
    source: Option<Rc<ScriptText>>,
}

impl ScriptFailure {
    /// A failure raised before the block ran.
    fn before_run(
        error: EngineError,
        name: &str,
        source: &str,
        lineofs: i32,
        line: Option<usize>,
    ) -> Self {
        let line = line.or_else(|| match &error {
            EngineError::Compile(parse) => line_at(source, parse.position()),
            _ => None,
        });
        Self {
            error: Box::new(error),
            trace: Vec::new(),
            name: name.to_string(),
            line,
            lineofs,
            source: Some(Rc::new(ScriptText::new(name, source, Vec::new(), lineofs))),
        }
    }

    /// The source line the failure names, with the caller's offset applied.
    ///
    /// `None` when the failure names no place in the text, which is the case
    /// for a block that was never compiled.
    pub fn line(&self) -> Option<usize> {
        let line = self.line?;
        let shifted = i64::try_from(line).ok()? + i64::from(self.lineofs);
        usize::try_from(shifted.max(1)).ok()
    }

    /// The text of the script the reported line belongs to.
    ///
    /// `None` when the failure names no script text, which is the case for a
    /// block a loader built without text.
    pub fn source_text(&self) -> Option<&str> {
        self.source.as_ref().map(|source| source.text())
    }

    /// The failure's own message, without the block and line prefix.
    pub fn message(&self) -> String {
        match self.error.as_ref() {
            EngineError::Compile(error) => error.message().to_string(),
            EngineError::Run(unwind) => match unwind.fault() {
                Fault::Object(error) => match unwind.text() {
                    Some(member) => {
                        format!("the object surface failed on {member}: {error}")
                    }
                    None => format!("the object surface failed: {error}"),
                },
                Fault::Thrown => thrown_message(unwind),
                _ => throw::message_of(unwind),
            },
            EngineError::Build(error) => error.to_string(),
            EngineError::Object(error) => error.to_string(),
            EngineError::Global(error) => error.clone(),
            EngineError::Context(error) => error.clone(),
        }
    }

    /// The failure as a script diagnostic names it: `block(line): message`.
    ///
    /// A failure whose frames are all outside any kept script text names the
    /// block and says that it has no source line, rather than borrowing the
    /// line of a caller from another script.
    pub fn diagnostic(&self) -> String {
        match self.line() {
            Some(line) => format!("{}({line}): {}", self.name, self.message()),
            None if !self.trace.is_empty() && !self.name.is_empty() => {
                format!("{}: {} (no source line)", self.name, self.message())
            }
            None => self.message(),
        }
    }
}

/// The message the engine gives a script's thrown value.
///
/// A thrown object's `message` member is quoted after the engine's own prefix;
/// every other thrown value, including a text, reports only the prefix.
pub(crate) fn thrown_message(unwind: &Unwind) -> String {
    let Some(Variant::Object(closure)) = unwind.thrown_value() else {
        return "script exception".to_string();
    };
    let Some(object) = closure.object() else {
        return "script exception".to_string();
    };
    match object.prop_get(&TjsString::from("message"), MemberFlags::NONE, None) {
        Ok(message) => match message.to_string() {
            Ok(message) => format!("script exception : {message}"),
            Err(_) => "script exception".to_string(),
        },
        Err(_) => "script exception".to_string(),
    }
}

/// How one script entry runs its top-level context.
///
/// The defaults run against the engine's global object, at the text's own
/// lines, and treat an expression's value as required. A caller that supplies
/// a context makes that object the top-level receiver; a caller that does not
/// need an expression's value compiles it in a statement context.
#[derive(Clone, Copy, Debug)]
pub struct ScriptOptions {
    /// The script's `this`, or no context for the global object.
    pub context: Option<Tjs2ValueId>,
    /// The line-number offset the caller reports.
    pub lineofs: i32,
    /// Whether an expression's value is required.
    pub result_needed: bool,
}

impl Default for ScriptOptions {
    fn default() -> Self {
        Self {
            context: None,
            lineofs: 0,
            result_needed: true,
        }
    }
}

/// The host value a runtime answer crosses as.
///
/// Scalars cross as themselves. An object crosses as the engine's object
/// marker when it stands for an engine object (or is `null`); an object the
/// Rust object model owns has no engine handle in this plain form, so the
/// answer is refused rather than reported as an empty value.
///
/// # Errors
///
/// [`AnswerError::ObjectWithoutHandle`] for an object the Rust object model
/// owns.
pub fn host_value(answer: Variant) -> Result<TjsValue, AnswerError> {
    match answer {
        Variant::Void => Ok(TjsValue::Void),
        Variant::Integer(value) => Ok(TjsValue::Integer(value)),
        Variant::Real(value) => Ok(TjsValue::Real(value)),
        Variant::String(text) => Ok(TjsValue::String(text.to_string())),
        Variant::Octet(octet) => Ok(TjsValue::Octet(octet.as_slice().to_vec())),
        Variant::Object(closure) => {
            engine_id(&closure)?;
            Ok(TjsValue::Object)
        }
    }
}

/// The retained value a runtime answer crosses as.
///
/// Scalars cross as themselves. An object crosses as a name for the value in
/// the engine's own table, so the answer keeps working after the call that
/// made it and is released by its own handle.
///
/// # Errors
///
/// [`AnswerError::Retain`] when the engine has no name left for the value.
pub fn retained_value(engine: &Tjs2Engine, answer: Variant) -> Result<RetainedValue, AnswerError> {
    engine
        .retain_variant_rust(answer)
        .map_err(AnswerError::Retain)
}

/// The retained value a runtime answer crosses as.
///
/// This is [`retained_value`]; the scope is the one the script ran in and does
/// not own the retention.
///
/// # Errors
///
/// [`AnswerError::Retain`] when the engine has no name left for the value.
pub fn retained_value_with_members(
    engine: &Tjs2Engine,
    answer: Variant,
    _globals: &SharedGlobals,
) -> Result<RetainedValue, AnswerError> {
    retained_value(engine, answer)
}

/// The engine id a variant's object carries, if it carries one.
///
/// `None` is the null object. An object the Rust object model owns has no
/// engine handle, and the plain host value cannot carry one.
fn engine_id(
    closure: &crate::vm::runtime::variant::Closure,
) -> Result<Option<Tjs2ValueId>, AnswerError> {
    match closure.object() {
        None => Ok(None),
        Some(object) => object
            .engine_id()
            .map(Some)
            .ok_or(AnswerError::ObjectWithoutHandle),
    }
}

/// Compiles `script` and runs its top-level context.
///
/// `name` labels the block, as it does in [`compile`]. The answer is what the
/// top-level code stored as its result: the empty variant for a script whose
/// top code falls off its end, and the value of a top-level `return`.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; no
/// step substitutes a value for a failure.
pub fn run(engine: Rc<Tjs2Engine>, script: &str, name: &str) -> Result<Variant, EngineError> {
    run_with_members(engine, script, name, global_members()).map_err(|failure| *failure.error)
}

/// Compiles `script` and runs its top-level context with a shared global.
///
/// The global is the handle the machine uses and the receiver a top-level
/// context runs with. The members the engine cannot hold are kept in `globals`,
/// so a top-level function outlives the call that declared it.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; a
/// code failure carries the frames it passed.
pub fn run_with_members(
    engine: Rc<Tjs2Engine>,
    script: &str,
    name: &str,
    globals: SharedGlobals,
) -> Result<Variant, ScriptFailure> {
    run_with_members_options(engine, script, name, globals, ScriptOptions::default())
}

/// Compiles `script` and runs it with the given global and options.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; a
/// code failure carries the frames it passed.
pub fn run_with_members_options(
    engine: Rc<Tjs2Engine>,
    script: &str,
    name: &str,
    globals: SharedGlobals,
    options: ScriptOptions,
) -> Result<Variant, ScriptFailure> {
    let image = compile(script, name).map_err(|error| {
        ScriptFailure::before_run(error.into(), name, script, options.lineofs, None)
    })?;
    let block = Block::build(&image).map_err(|error| {
        ScriptFailure::before_run(error.into(), name, script, options.lineofs, None)
    })?;
    run_block(engine, block, globals, name, script, options, None)
}

/// Compiles `script` and runs it against `global`, a Rust object this engine
/// owns.
///
/// The engine's global object is not consulted: a Rust executor that owns its
/// scope needs no retention in the compiled VM.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; a
/// code failure carries the frames it passed.
pub fn run_with_own_global(
    engine: Rc<Tjs2Engine>,
    script: &str,
    name: &str,
    globals: SharedGlobals,
    _global: Rc<GlobalObject>,
    options: ScriptOptions,
) -> Result<Variant, ScriptFailure> {
    let image = compile(script, name).map_err(|error| {
        ScriptFailure::before_run(error.into(), name, script, options.lineofs, None)
    })?;
    let block = Block::build(&image).map_err(|error| {
        ScriptFailure::before_run(error.into(), name, script, options.lineofs, None)
    })?;
    run_block(engine, block, globals, name, script, options, None)
}

/// Runs a block a caller built instead of compiled.
///
/// The compiled-script loader makes a block of its own; this entry runs it
/// with the global object and the receiver a compiled script gets, so a
/// compiled storage and a text storage reach the engine one way. The block
/// carries no script text, so a failure names its block and its message and
/// no source line.
///
/// # Errors
///
/// The code's own failure, or an object entry's; a code failure carries the
/// frames it passed.
pub fn run_loaded_with_members_options(
    engine: Rc<Tjs2Engine>,
    block: Block,
    globals: SharedGlobals,
    name: &str,
    options: ScriptOptions,
) -> Result<Variant, ScriptFailure> {
    run_block(engine, block, globals, name, "", options, None)
}

/// Compiles `expression` and runs its top-level context.
///
/// `name` labels the block, as it does in [`compile`]. The answer is the value
/// the expression produced.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; no
/// step substitutes a value for a failure.
pub fn eval(engine: Rc<Tjs2Engine>, expression: &str, name: &str) -> Result<Variant, EngineError> {
    eval_with_members(engine, expression, name, global_members()).map_err(|failure| *failure.error)
}

/// Compiles `expression` and runs it with a shared global.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; a
/// code failure carries the frames it passed.
pub fn eval_with_members(
    engine: Rc<Tjs2Engine>,
    expression: &str,
    name: &str,
    globals: SharedGlobals,
) -> Result<Variant, ScriptFailure> {
    let options = ScriptOptions {
        result_needed: true,
        ..ScriptOptions::default()
    };
    eval_with_members_options(engine, expression, name, globals, options)
}

/// Compiles `expression` and runs it with the given global and options.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; a
/// code failure carries the frames it passed.
pub fn eval_with_members_options(
    engine: Rc<Tjs2Engine>,
    expression: &str,
    name: &str,
    globals: SharedGlobals,
    options: ScriptOptions,
) -> Result<Variant, ScriptFailure> {
    let image =
        compile_expression_result(expression, name, options.result_needed).map_err(|error| {
            ScriptFailure::before_run(error.into(), name, expression, options.lineofs, None)
        })?;
    let block = Block::build(&image).map_err(|error| {
        ScriptFailure::before_run(error.into(), name, expression, options.lineofs, None)
    })?;
    run_block(engine, block, globals, name, expression, options, None)
}

/// Compiles `expression` and runs it against `global`, a Rust object this
/// engine owns.
///
/// # Errors
///
/// The compile's failure, the builder's, the code's, or an object entry's; a
/// code failure carries the frames it passed.
pub fn eval_with_own_global(
    engine: Rc<Tjs2Engine>,
    expression: &str,
    name: &str,
    globals: SharedGlobals,
    _global: Rc<GlobalObject>,
    options: ScriptOptions,
) -> Result<Variant, ScriptFailure> {
    let image =
        compile_expression_result(expression, name, options.result_needed).map_err(|error| {
            ScriptFailure::before_run(error.into(), name, expression, options.lineofs, None)
        })?;
    let block = Block::build(&image).map_err(|error| {
        ScriptFailure::before_run(error.into(), name, expression, options.lineofs, None)
    })?;
    run_block(engine, block, globals, name, expression, options, None)
}

/// Runs a built block's top-level context against the scope's global object,
/// with the engine's installed log callback active.
fn run_block(
    engine: Rc<Tjs2Engine>,
    block: Block,
    globals: SharedGlobals,
    name: &str,
    source: &str,
    options: ScriptOptions,
    own_global: Option<Rc<GlobalObject>>,
) -> Result<Variant, ScriptFailure> {
    let sink = engine.log_sink();
    with_log_sink(sink, move || {
        run_block_in_sink(engine, block, globals, name, source, options, own_global)
    })
}

/// Runs a built block with the script entry's log sink already installed.
fn run_block_in_sink(
    engine: Rc<Tjs2Engine>,
    block: Block,
    globals: SharedGlobals,
    name: &str,
    source: &str,
    options: ScriptOptions,
    own_global: Option<Rc<GlobalObject>>,
) -> Result<Variant, ScriptFailure> {
    let global = match own_global.or_else(|| scope_global(&globals)) {
        Some(global) => global,
        None => {
            let value = engine.global_object().map_err(|error| {
                ScriptFailure::before_run(
                    EngineError::Global(error),
                    name,
                    source,
                    options.lineofs,
                    None,
                )
            })?;
            global_object(&engine, &globals, value).map_err(|error| {
                ScriptFailure::before_run(
                    EngineError::Object(error),
                    name,
                    source,
                    options.lineofs,
                    None,
                )
            })?
        }
    };
    let global: Rc<dyn Dispatch> = global;
    let top_level = block
        .top_level()
        .ok_or(BuildError::TopLevel { index: -1 })
        .map_err(|error| {
            ScriptFailure::before_run(
                EngineError::Build(error),
                name,
                source,
                options.lineofs,
                None,
            )
        })?;
    let context = top_level.object().clone();
    if !source.is_empty() {
        block.bind_text(name, source, options.lineofs);
    }
    let receiver = match options.context {
        None => None,
        Some(id) if id.is_null() => None,
        Some(id) => {
            let retained = engine.retain_object_detached(id).map_err(|error| {
                ScriptFailure::before_run(
                    EngineError::Context(error),
                    name,
                    source,
                    options.lineofs,
                    None,
                )
            })?;
            let store = crate::vm::runtime::bridge::context_members(&globals, id);
            let handle =
                CHandle::with_context(Rc::clone(&engine), retained, store).map_err(|error| {
                    ScriptFailure::before_run(
                        EngineError::Object(error),
                        name,
                        source,
                        options.lineofs,
                        None,
                    )
                })?;
            Some(Rc::new(handle) as Rc<dyn Dispatch>)
        }
    };
    let mut machine = Machine::with_global(global);
    // A top-level context handed no receiver runs with the machine's global
    // object, which is the scope a script's own body runs in.
    let outcome = machine.run_context_traced(&context, receiver, &[]);
    // The script's globals reach the engine before the run answers: whatever
    // the engine reads next sees what the script wrote.
    let flushed = flush_globals(&globals).map_err(|error| {
        ScriptFailure::before_run(
            EngineError::Object(error),
            name,
            source,
            options.lineofs,
            None,
        )
    });
    match outcome {
        Ok(answer) => {
            flushed?;
            Ok(answer)
        }
        Err(unwind) => {
            let trace = unwind.trace().to_vec();
            let placed = unwind
                .origin()
                .and_then(FrameTrace::placement)
                .or_else(|| trace.iter().find_map(FrameTrace::placement));
            let (name, line, lineofs, source) = match placed {
                Some(placed) => (
                    placed.name().to_string(),
                    Some(placed.line),
                    0,
                    Some(Rc::clone(&placed.script)),
                ),
                None => (name.to_string(), None, options.lineofs, None),
            };
            Err(ScriptFailure {
                error: Box::new(EngineError::Run(unwind)),
                trace,
                name,
                line,
                lineofs,
                source,
            })
        }
    }
}

/// The one-based source line that holds `position`, in UTF-16 code units.
fn line_at(source: &str, position: i32) -> Option<usize> {
    let position = usize::try_from(position).ok()?;
    Some(
        1 + source
            .encode_utf16()
            .take(position)
            .filter(|unit| *unit == u16::from(b'\n'))
            .count(),
    )
}
