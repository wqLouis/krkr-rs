//! `text_render` plugin — the `TextRenderBase` text-layout class.
//!
//! The plugin provides the KAG text-layout engine `TextRenderBase`: it parses
//! the KAG text markup (`%f`, `%b`, `\n`, `#rrggbb;`, …) into positioned
//! [`CharacterInfo`]s, tracks the render box and the per-instance style, and
//! exposes the plugin's full method/property surface.
//!
//! # L2 composition
//!
//! Per-character extents and the ascent come from the L2
//! `engine_api::TextEngine` (cosmic-text shaping), and a face is loaded from
//! the attached `engine_api::Storage` on first use — the same seam the visual
//! `Font` native uses. The `"user"` face resolves to the newest font
//! registered in the attached engine `engine_api::Scene`, which is the compat
//! equivalent of the layout engine's currently applied face.
//!
//! Every piece of layout state lives in the per-instance payload; the shared
//! shaping engine and face cache live in
//! [`CompatServices::state`](crate::CompatServices::state), never in a process
//! global.
//!
//! One Rust member table supplies the class's methods, properties and
//! class-named constructor, and every object carries its own layout state in a
//! payload.

#![allow(unsafe_code)]

mod layout;
mod metrics;
mod state;

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeInstance};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, NativeClass, Tjs2Engine, TjsValue};

use crate::native_util::services;
use crate::natives::construct;
use crate::natives::system::{resolve, tjs_string_to_integer, tjs_string_to_real};
use crate::{CompatCtx, CompatError, CompatServices};

use state::{CharacterInfo, TextRenderOptions, TextRenderState};

/// Per-object `TextRenderBase` payload: the layout state the class's private
/// members hold.
pub(super) struct TextRenderInst {
    pub(super) state: TextRenderState,
    pub(super) default: TextRenderState,
    pub(super) options: TextRenderOptions,
    pub(super) box_width: i32,
    pub(super) box_height: i32,
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) indent: i32,
    pub(super) auto_indent: i32,
    pub(super) is_beginning_of_line: bool,
    pub(super) vertical: bool,
    pub(super) characters: Vec<CharacterInfo>,
    pub(super) buffer: Vec<CharacterInfo>,
    pub(super) mode: u32,
}

impl Default for TextRenderInst {
    fn default() -> Self {
        Self {
            state: TextRenderState::default(),
            default: TextRenderState::default(),
            options: TextRenderOptions::default(),
            box_width: 0,
            box_height: 0,
            x: 0,
            y: 0,
            indent: 0,
            auto_indent: 0,
            is_beginning_of_line: true,
            vertical: false,
            characters: Vec::new(),
            buffer: Vec::new(),
            mode: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// Conversions and values
// ---------------------------------------------------------------------------

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The VM and the context a bound member runs on.
struct Bound {
    host: &'static Tjs2Engine,
    ctx: CompatCtx,
}

/// Resolve the installed engine → context binding for a bound member.
fn bound(engine: *mut c_void, what: &str) -> Result<Bound, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| {
        engine_error(format!(
            "TextRenderBase.{what}: compat context is not bound"
        ))
    })?;
    let ctx = resolved.ctx();
    Ok(Bound {
        host: resolved.engine(),
        ctx,
    })
}

/// The loose string form of an argument: text, integer and real answers their
/// text, everything else is empty.
fn loose_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => String::new(),
    }
}

/// The loose integer form of an argument.
fn loose_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

/// The loose boolean form of an argument, with the script `operator bool`:
/// strings parse their leading number token, `void` and `null` are false and
/// every other object is true.
fn loose_bool(value: &Variant) -> bool {
    match value {
        Variant::Void => false,
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()) != 0,
        Variant::Object(closure) => closure.object().is_some(),
        Variant::Octet(_) => true,
    }
}

/// The loose real form of an argument.
fn loose_real(value: &Variant) -> f64 {
    match value {
        Variant::Integer(number) => *number as f64,
        Variant::Real(number) => *number,
        Variant::String(text) => tjs_string_to_real(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0.0,
    }
}

/// Retain an object argument, whether the script handed over an engine object
/// or a Rust object published through an engine anchor.
fn retain_object(
    host: &Tjs2Engine,
    services: &CompatServices,
    object: &Rc<dyn Dispatch>,
    what: &str,
) -> Result<DetachedValue, ObjectError> {
    match object.engine_id() {
        Some(id) => host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("TextRenderBase.{what}: {error}"))),
        None => retain_host_object(host, object, &services.script_globals())
            .map_err(|error| engine_error(format!("TextRenderBase.{what}: {error}"))),
    }
}

/// The object value a retained handle stands for, in the form the style
/// reader's argument takes.
fn object_slot(retained: &DetachedValue) -> tjs::Value {
    tjs::Value {
        ty: tjs::VAL_OBJECT,
        integer: 0,
        real: 0.0,
        string: std::ptr::null(),
        array: std::ptr::null(),
        array_count: 0,
        retained: retained.raw_id().as_ptr() as usize,
    }
}

/// A retained object as a variant the member call can return.
fn object_variant(host: &Tjs2Engine, raw: tjs::Tjs2ValueId) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(raw)
        .map_err(|error| engine_error(format!("TextRenderBase: {error}")))?;
    let handle = CHandle::new(Rc::new(host.share()), duplicate)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// The empty array `getKeyWait` and the `keyWait` property answer.
fn empty_array(host: &Tjs2Engine) -> Result<Variant, ObjectError> {
    let array = construct::array(host).map_err(engine_error)?;
    object_variant(host, array.raw_id())
}

// ---------------------------------------------------------------------------
// Methods
// ---------------------------------------------------------------------------

/// `render(text, autoIndent, diff, all, same)` → `!overflow`.
///
/// All five parameters are mandatory: the plugin's binding rejects a call with
/// fewer arguments than the declared parameters.
fn render(
    engine: *mut c_void,
    payload: &mut TextRenderInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "render")?;
    if arguments.len() < 5 {
        return Err(engine_error("TextRenderBase.render requires 5 arguments"));
    }
    let text = arguments.first().map(loose_string).unwrap_or_default();
    let ctx = resolved.ctx;
    let service = crate::resource::text_service(&ctx).map_err(engine_error)?;
    let answer = payload.render(&ctx, service, &text).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(answer)))
}

/// `setRenderSize(width, height)` — set the render box and clear.
fn set_render_size(
    engine: *mut c_void,
    payload: &mut TextRenderInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    bound(engine, "setRenderSize")?;
    if arguments.len() < 2 {
        return Err(engine_error(
            "TextRenderBase.setRenderSize requires 2 arguments",
        ));
    }
    payload.box_width = loose_integer(&arguments[0]) as i32;
    payload.box_height = loose_integer(&arguments[1]) as i32;
    payload.clear();
    Ok(Variant::Void)
}

/// `setDefault(dictionary)` — replace the default style.
///
/// The style members are read under the lower-case spellings the shipped
/// `textrender.dll` uses (`color`, `fontsize`, `linespacing`, ...) and under
/// the camel-case ones the class properties use (`chColor`, `fontSize`,
/// `lineSpacing`, ...).
fn set_default(
    engine: *mut c_void,
    payload: &mut TextRenderInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "setDefault")?;
    let Some(value) = arguments.first() else {
        return Err(engine_error(
            "TextRenderBase.setDefault requires 1 argument",
        ));
    };
    let host = resolved.host;
    // A value that is not an object (or is `null`) names no style, and reading
    // a style from no dictionary leaves the default untouched.
    let Variant::Object(closure) = value else {
        return Ok(Variant::Void);
    };
    let Some(object) = closure.object() else {
        return Ok(Variant::Void);
    };
    let ctx = resolved.ctx;
    let retained = retain_object(host, services(&ctx), object, "setDefault")?;
    payload
        .default
        .deserialize(host, &object_slot(&retained))
        .map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `setOption(options)` — the option reader is a no-op, so the argument is
/// accepted and discarded; the binding still requires it.
fn set_option(arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("TextRenderBase.setOption requires 1 argument"));
    }
    Ok(Variant::Void)
}

/// `getCharacters(start, end)` — the positioned characters as an array.
fn get_characters(
    engine: *mut c_void,
    payload: &TextRenderInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getCharacters")?;
    let host = resolved.host;
    if arguments.len() < 2 {
        return Err(engine_error(
            "TextRenderBase.getCharacters requires 2 arguments",
        ));
    }
    let start = loose_integer(&arguments[0]) as i32;
    let end = loose_integer(&arguments[1]) as i32;
    let array = construct::array(host).map_err(engine_error)?;
    // The array is populated for `end < start` or `(0, 0)` only.
    if end < start || (start == 0 && end == 0) {
        for (index, character) in payload.characters.iter().enumerate() {
            let dict = character.serialize(host).map_err(engine_error)?;
            let id = dict.raw_id().as_ptr() as u64;
            // The retention is consumed by the write; forget the RAII wrapper
            // so it is not released a second time.
            std::mem::forget(dict);
            host.set_member(array.raw_id(), &index.to_string(), &TjsValue::Retained(id))
                .map_err(|error| engine_error(format!("TextRenderBase.getCharacters: {error}")))?;
        }
    }
    object_variant(host, array.raw_id())
}

/// `done()` — flush the pending character buffer.
fn done(engine: *mut c_void, payload: &mut TextRenderInst) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "done")?;
    let ctx = resolved.ctx;
    let service = crate::resource::text_service(&ctx).map_err(engine_error)?;
    payload.flush(&ctx, service, false).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `newline()` — break the line: the pending characters are flushed and the
/// next line starts below the current one.
fn newline(engine: *mut c_void, payload: &mut TextRenderInst) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "newline")?;
    let ctx = resolved.ctx;
    let service = crate::resource::text_service(&ctx).map_err(engine_error)?;
    payload.break_line(&ctx, service).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `getKeyWait()` — the plugin answers an empty array.
fn get_key_wait(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getKeyWait")?;
    empty_array(resolved.host)
}

/// A property write the class refuses, with the text a script reads.
fn write_refused(
    message: &'static str,
) -> impl Fn(&mut TextRenderInst, &Variant) -> Result<Variant, ObjectError> {
    move |_payload, _value| Err(engine_error(message))
}

// ---------------------------------------------------------------------------
// Member helpers
// ---------------------------------------------------------------------------

/// An integer property backed by one payload field.
fn int_property(get: fn(&TextRenderInst) -> i32, set: fn(&mut TextRenderInst, i32)) -> MemberFn {
    native_seam::property::<TextRenderInst>(
        move |payload| Ok(Variant::Integer(i64::from(get(payload)))),
        Some(move |payload: &mut TextRenderInst, value: &Variant| {
            set(payload, loose_integer(value) as i32);
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// A boolean property backed by one payload field.
fn bool_property(get: fn(&TextRenderInst) -> bool, set: fn(&mut TextRenderInst, bool)) -> MemberFn {
    native_seam::property::<TextRenderInst>(
        move |payload| Ok(Variant::Integer(i64::from(get(payload)))),
        Some(move |payload: &mut TextRenderInst, value: &Variant| {
            set(payload, loose_bool(value));
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// A real property backed by one payload field.
fn real_property(get: fn(&TextRenderInst) -> f64, set: fn(&mut TextRenderInst, f64)) -> MemberFn {
    native_seam::property::<TextRenderInst>(
        move |payload| Ok(Variant::Real(get(payload))),
        Some(move |payload: &mut TextRenderInst, value: &Variant| {
            set(payload, loose_real(value));
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// A text property backed by one payload field.
fn string_property(
    get: fn(&TextRenderInst) -> String,
    set: fn(&mut TextRenderInst, String),
) -> MemberFn {
    native_seam::property::<TextRenderInst>(
        move |payload| Ok(Variant::String(TjsString::from(get(payload)))),
        Some(move |payload: &mut TextRenderInst, value: &Variant| {
            set(payload, loose_string(value));
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// The one class object and member table this class publishes.
fn text_render_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "render",
            native_seam::instance(move |payload: &mut TextRenderInst, arguments, _objthis| {
                render(engine, payload, arguments)
            }),
        ),
        (
            "setRenderSize",
            native_seam::instance(move |payload: &mut TextRenderInst, arguments, _objthis| {
                set_render_size(engine, payload, arguments)
            }),
        ),
        (
            "setDefault",
            native_seam::instance(move |payload: &mut TextRenderInst, arguments, _objthis| {
                set_default(engine, payload, arguments)
            }),
        ),
        (
            "setOption",
            native_seam::instance(move |_payload: &mut TextRenderInst, arguments, _objthis| {
                set_option(arguments)
            }),
        ),
        (
            "getCharacters",
            native_seam::instance(move |payload: &mut TextRenderInst, arguments, _objthis| {
                get_characters(engine, payload, arguments)
            }),
        ),
        (
            "clear",
            native_seam::instance(|payload: &mut TextRenderInst, _arguments, _objthis| {
                payload.clear();
                Ok(Variant::Void)
            }),
        ),
        (
            "done",
            native_seam::instance(move |payload: &mut TextRenderInst, _arguments, _objthis| {
                done(engine, payload)
            }),
        ),
        (
            "newline",
            native_seam::instance(move |payload: &mut TextRenderInst, _arguments, _objthis| {
                newline(engine, payload)
            }),
        ),
        (
            "resetFont",
            native_seam::instance(|payload: &mut TextRenderInst, _arguments, _objthis| {
                payload.reset_font();
                Ok(Variant::Void)
            }),
        ),
        (
            "resetStyle",
            native_seam::instance(|payload: &mut TextRenderInst, _arguments, _objthis| {
                payload.reset_style();
                Ok(Variant::Void)
            }),
        ),
        (
            "getKeyWait",
            native_seam::instance(move |_payload: &mut TextRenderInst, _arguments, _objthis| {
                get_key_wait(engine)
            }),
        ),
        (
            "calcShowCount",
            native_seam::instance(|payload: &mut TextRenderInst, _arguments, _objthis| {
                let count = i64::try_from(payload.characters.len()).map_err(|_| {
                    engine_error("TextRenderBase.calcShowCount: too many characters")
                })?;
                Ok(Variant::Integer(count))
            }),
        ),
        (
            "keyWait",
            native_seam::property::<TextRenderInst>(
                move |_payload| empty_array(bound(engine, "getKeyWait")?.host),
                Some(write_refused("no support setKeyWait")),
                class_only,
            ),
        ),
        (
            "renderCount",
            native_seam::property::<TextRenderInst>(
                |payload: &TextRenderInst| {
                    let count = i64::try_from(payload.state.render_text.encode_utf16().count())
                        .map_err(|_| {
                            engine_error("TextRenderBase.renderCount: too many characters")
                        })?;
                    Ok(Variant::Integer(count))
                },
                Some(write_refused("avoid to set renderCount")),
                class_only,
            ),
        ),
        (
            "renderOver",
            bool_property(
                |payload| payload.state.render_over,
                |payload, value| payload.state.render_over = value,
            ),
        ),
        (
            "renderDelay",
            int_property(
                |payload| payload.state.render_delay,
                |payload, value| payload.state.render_delay = value,
            ),
        ),
        (
            "renderText",
            string_property(
                |payload| payload.state.render_text.clone(),
                |payload, value| payload.state.render_text = value,
            ),
        ),
        (
            "renderLeft",
            int_property(|payload| payload.x, |payload, value| payload.x = value),
        ),
        (
            "renderRight",
            native_seam::property::<TextRenderInst>(
                |payload: &TextRenderInst| {
                    Ok(Variant::Integer(i64::from(
                        payload.x.wrapping_add(payload.box_width),
                    )))
                },
                Some(|payload: &mut TextRenderInst, value: &Variant| {
                    let right = loose_integer(value) as i32;
                    payload.box_width = right.wrapping_sub(payload.x);
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        (
            "renderTop",
            int_property(|payload| payload.y, |payload, value| payload.y = value),
        ),
        (
            "renderBottom",
            native_seam::property::<TextRenderInst>(
                |payload: &TextRenderInst| {
                    Ok(Variant::Integer(i64::from(
                        payload.y.wrapping_add(payload.box_height),
                    )))
                },
                Some(|payload: &mut TextRenderInst, value: &Variant| {
                    let bottom = loose_integer(value) as i32;
                    payload.box_height = bottom.wrapping_sub(payload.y);
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        (
            "vertical",
            bool_property(
                |payload| payload.vertical,
                |payload, value| payload.vertical = value,
            ),
        ),
        (
            "bold",
            bool_property(
                |payload| payload.state.bold,
                |payload, value| payload.state.bold = value,
            ),
        ),
        (
            "italic",
            bool_property(
                |payload| payload.state.italic,
                |payload, value| payload.state.italic = value,
            ),
        ),
        (
            "face",
            string_property(
                |payload| payload.state.face.clone(),
                |payload, value| payload.state.face = value,
            ),
        ),
        (
            "fontSize",
            int_property(
                |payload| payload.state.font_size,
                |payload, value| payload.state.font_size = value,
            ),
        ),
        (
            "fontScale",
            real_property(
                |payload| payload.state.font_scale,
                |payload, value| payload.state.font_scale = value,
            ),
        ),
        (
            "chColor",
            int_property(
                |payload| payload.state.ch_color as i32,
                |payload, value| payload.state.ch_color = value as u32,
            ),
        ),
        (
            "rubySize",
            int_property(
                |payload| payload.state.ruby_size,
                |payload, value| payload.state.ruby_size = value,
            ),
        ),
        (
            "rubyOffset",
            int_property(
                |payload| payload.state.ruby_offset,
                |payload, value| payload.state.ruby_offset = value,
            ),
        ),
        (
            "shadow",
            bool_property(
                |payload| payload.state.shadow,
                |payload, value| payload.state.shadow = value,
            ),
        ),
        (
            "edge",
            bool_property(
                |payload| payload.state.edge,
                |payload, value| payload.state.edge = value,
            ),
        ),
        (
            "lineSpacing",
            int_property(
                |payload| payload.state.line_spacing,
                |payload, value| payload.state.line_spacing = value,
            ),
        ),
        (
            "pitch",
            int_property(
                |payload| payload.state.pitch,
                |payload, value| payload.state.pitch = value,
            ),
        ),
        (
            "lineSize",
            int_property(
                |payload| payload.state.line_size,
                |payload, value| payload.state.line_size = value,
            ),
        ),
        (
            "defaultBold",
            bool_property(
                |payload| payload.default.bold,
                |payload, value| payload.default.bold = value,
            ),
        ),
        (
            "defaultItalic",
            bool_property(
                |payload| payload.default.italic,
                |payload, value| payload.default.italic = value,
            ),
        ),
        (
            "defaultFace",
            string_property(
                |payload| payload.default.face.clone(),
                |payload, value| payload.default.face = value,
            ),
        ),
        (
            "defaultFontSize",
            int_property(
                |payload| payload.default.font_size,
                |payload, value| payload.default.font_size = value,
            ),
        ),
        (
            "defaultFontScale",
            real_property(
                |payload| f64::from(payload.default.font_scale as f32),
                |payload, value| payload.default.font_scale = f64::from(value as f32),
            ),
        ),
        (
            "defaultChColor",
            int_property(
                |payload| payload.default.ch_color as i32,
                |payload, value| payload.default.ch_color = value as u32,
            ),
        ),
        (
            "defaultRubySize",
            int_property(
                |payload| payload.default.ruby_size,
                |payload, value| payload.default.ruby_size = value,
            ),
        ),
        (
            "defaultRubyOffset",
            int_property(
                |payload| payload.default.ruby_offset,
                |payload, value| payload.default.ruby_offset = value,
            ),
        ),
        (
            "defaultShadow",
            bool_property(
                |payload| payload.default.shadow,
                |payload, value| payload.default.shadow = value,
            ),
        ),
        (
            "defaultEdge",
            bool_property(
                |payload| payload.default.edge,
                |payload, value| payload.default.edge = value,
            ),
        ),
        (
            "defaultLineSpacing",
            int_property(
                |payload| payload.default.line_spacing,
                |payload, value| payload.default.line_spacing = value,
            ),
        ),
        (
            "defaultPitch",
            int_property(
                |payload| payload.default.pitch,
                |payload, value| payload.default.pitch = value,
            ),
        ),
        (
            "defaultLineSize",
            int_property(
                |payload| payload.default.line_size,
                |payload, value| payload.default.line_size = value,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "TextRenderBase",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance: Rc<dyn Dispatch> =
                NativeInstance::new(class, "TextRenderBase", TextRenderInst::default());
            native_seam::class_named_constructor(class, &instance, |_arguments| {
                Ok(TextRenderInst::default())
            })?;
            Ok(Variant::Object(Closure::bound(instance)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "TextRenderBase", TextRenderInst::default());
        let native: Rc<dyn native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// Register the `TextRenderBase` class through the Rust member-table seam.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    ctx.register_rust_class(text_render_class(engine.raw() as *mut c_void))
}

#[cfg(test)]
mod tests {
    use super::register;
    use crate::engine_api::Scene;
    use crate::{CompatCtx, CompatHost, CompatServices};
    use tjs::{Tjs2Engine, TjsValue};

    /// Registration smoke test that installs the engine → context binding
    /// directly and registers only this plugin. It is independent of the
    /// shared plugin aggregator (`plugins/mod.rs`), so it verifies the class
    /// surface even while sibling plugins are being ported.
    #[test]
    fn registers_the_class_and_defaults() {
        let _lock = crate::native_util::test_vm_lock();
        let engine = Box::new(Tjs2Engine::new().expect("create engine"));
        let mut scene = Box::new(Scene::default());
        let mut host = CompatHost::new();
        // SAFETY: the boxed scene outlives the host and the binding.
        unsafe {
            host.services_mut()
                .attach_scene(scene.as_mut() as *mut Scene);
        }
        let services = host.services_mut() as *mut CompatServices;
        crate::binding::install(&engine, services, host.registry()).expect("install binding");
        {
            // SAFETY: `engine` and `services` are live for the test body.
            let mut ctx = unsafe {
                CompatCtx::from_raw(&*engine as *const Tjs2Engine as usize, services as usize)
            };
            register(&mut ctx).expect("register TextRenderBase");
        }

        engine
            .exec_script("var t = new TextRenderBase(); t.fontSize = 30;", "unit")
            .expect("construct TextRenderBase");
        assert_eq!(
            engine.eval("t.fontSize", "unit").expect("read fontSize"),
            TjsValue::Integer(30)
        );
        assert_eq!(
            engine.eval("t.face", "unit").expect("read face"),
            TjsValue::String("user".to_string())
        );

        crate::binding::uninstall();
    }
}
