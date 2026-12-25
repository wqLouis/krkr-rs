//! `KAGParser` native class and the `.ks` scenario parser.
//!
//! The [`parser`] half is a dependency-free transform (no VM, no engine);
//! [`state`] is the pull state machine; [`kvp`] holds the string codecs used by
//! macro storage and `store`/`restore`; this module is the thin native adapter
//! that publishes `KAGParser` through the Rust member-table seam and marshals
//! script values.
//!
//! # Object results
//!
//! `getNextTag` returns a **real Dictionary** (`tagname` plus every attribute
//! plus `taglist`, an array of member names in source order). The dictionary
//! is the VM's own dictionary class and it is populated through
//! `Tjs2Engine::set_member`, so no scenario text is evaluated as TJS and no
//! script is compiled for the tag. The parser keeps **one** dictionary and
//! clears it before every tag, so the script sees the same dictionary object
//! for every tag, and the owner handlers (`onJump`, `onCall`, `onReturn`)
//! receive that same object. `macros`, `macroParams` and `paramMacros`
//! likewise return real Dictionaries.
//!
//! # The owner object
//!
//! A parser belongs to the object it is attached to: scenario expressions are
//! evaluated with that object as their `this` (so a free name resolves on the
//! parser first — `mp` is the macro parameters — and on the global after it),
//! and the owner's `onLabel`/`onScript`/`onJump`/`onCall`/`onReturn`/
//! `onScenarioLoad`/`onScenarioLoaded` members are dispatched through it. The
//! payload records that object as a weak handle and publishes its engine value
//! on first use.
//!
//! # No process globals
//!
//! The per-instance parser state lives in the native instance payload; the only
//! process-wide state touched is the engine binding (`crate::binding`), which
//! resolves the VM and its attached `engine_api::Storage`.
#![allow(unsafe_code)]

mod kvp;
mod parser;
mod state;

use crate::native_util::{class_only, engine_error, payload_cell};
// `state` is compiled standalone in `tests/kag.rs` and uses only `super::`
// paths, so expose the shared number coercion under a `kag::` name.
pub(crate) use crate::natives::tjsnum;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::{Rc, Weak};

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Tjs2Engine, Tjs2ValueId, TjsValue};

use crate::engine_api::Storage;
use crate::native_util::services;
use crate::natives::event::event_dictionary;
use crate::natives::system::{resolve, tjs_string_to_integer};
use crate::script::{ScriptOptions, ScriptScope};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};
use state::{
    Environ, EvalResult, KagParserState, LabelCallback, ScenarioLoadCallback,
    ScenarioLoadedCallback, ScriptCallback, TagCallback,
};

/// The failure for a value that is not a parser object.
const UNSPECIFIED: &str = "Please specify KAGParser object.";

/// The failure a member reports when the engine binding is not installed.
const NOT_BOUND: &str = "KAGParser: compat context is not bound";

/// The class handle, so an argument object can be mapped back to its instance.
type ClassHandle = Rc<RefCell<Option<Weak<NativeClass>>>>;

// ---------------------------------------------------------------------------
// values and conversions
// ---------------------------------------------------------------------------

/// The VM a bound member runs on.
fn host_of(engine: *mut c_void) -> Result<&'static Tjs2Engine, ObjectError> {
    resolve(engine)
        .map(|resolved| resolved.engine())
        .ok_or_else(|| engine_error(NOT_BOUND))
}

/// A script value in its string form: a text passes through, an integer and a
/// real answer their decimal form, and the empty value is the empty text.
fn param_to_string(value: &Variant) -> Result<String, String> {
    match value {
        Variant::String(text) => Ok(text.to_string()),
        Variant::Integer(number) => Ok(number.to_string()),
        Variant::Real(number) => Ok(number.to_string()),
        Variant::Void => Ok(String::new()),
        Variant::Object(_) | Variant::Octet(_) => {
            Err("KAGParser: argument cannot be converted to a string".to_string())
        }
    }
}

/// A script value in its boolean form (`operator bool`): strings are
/// `AsInteger() != 0`, void and `null` are false, every other object is true.
fn param_to_bool(value: &Variant) -> bool {
    match value {
        Variant::Void => false,
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()) != 0,
        Variant::Object(closure) => closure.object().is_some(),
        Variant::Octet(_) => true,
    }
}

/// A script value in its integer form (`AsInteger`), raising on the kinds the
/// conversion has no integer form for.
fn argument_as_integer(value: &Variant) -> Result<i64, String> {
    match value {
        Variant::Integer(number) => Ok(*number),
        Variant::Real(number) => Ok(*number as i64),
        Variant::String(text) => Ok(tjs_string_to_integer(&text.to_string())),
        Variant::Void => Ok(0),
        Variant::Object(closure) if closure.is_null() => {
            Err("value is null, not an integer".to_string())
        }
        Variant::Object(_) => Err("value is an object, not an integer".to_string()),
        Variant::Octet(_) => Err("value is an octet, not an integer".to_string()),
    }
}

/// A membership test for a callback result (`operator bool`): a string is
/// `AsInteger() != 0`, so `"0.5"` and a bare `"false"` are false.
fn tjs_value_truthy(value: &TjsValue) -> bool {
    match value {
        TjsValue::Void => false,
        TjsValue::Integer(number) => *number != 0,
        TjsValue::Real(number) => *number != 0.0,
        TjsValue::String(text) => tjs_string_to_integer(text) != 0,
        TjsValue::Octet(bytes) => !bytes.is_empty(),
        TjsValue::Object | TjsValue::Retained(_) => true,
    }
}

/// A retained object as a variant the member call can return.
fn object_variant(host: &Tjs2Engine, object: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), object)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// A second handle to an object the payload owns, as a variant.
fn duplicate_variant(
    host: &Tjs2Engine,
    object: &DetachedValue,
    what: &str,
) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(object.raw_id())
        .map_err(|error| engine_error(format!("KAGParser.{what}: {error}")))?;
    object_variant(host, duplicate)
}

/// Steal an object argument, whether the script handed over an engine object or
/// a Rust object published through an engine anchor.
fn retained_argument(
    host: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
    message: &str,
) -> Result<DetachedValue, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error(message));
    };
    let object = closure.object().ok_or_else(|| engine_error(message))?;
    match object.engine_id() {
        Some(id) => host.duplicate_retained(id).map_err(engine_error),
        None => retain_host_object(host, object, &services.script_globals())
            .map_err(|error| engine_error(error.to_string())),
    }
}

// ---------------------------------------------------------------------------
// the instance payload
// ---------------------------------------------------------------------------

/// One published dictionary and the content it was built from.
///
/// The parser hands the *same* dictionary object out on every read, so the
/// object is rebuilt only when the content changed.
#[derive(Default)]
struct DictCache {
    /// The cached dictionary (identity-stable while unchanged).
    dict: Option<DetachedValue>,
    /// The content last published through `dict`.
    snapshot: Vec<(String, String)>,
}

/// Per-parser state a property read can reach without borrowing the payload.
///
/// A condition evaluated during `getNextTag` reads `mp` while the walk holds
/// the payload; the macro-argument stack and its dictionary cache therefore
/// live behind their own shared handle.
struct KagInstanceShared {
    /// The macro-argument stack, shared with the parser state.
    macro_args: Rc<RefCell<Vec<Vec<(String, String)>>>>,
    /// The `macroParams`/`mp` dictionary and its content.
    macro_args_cache: RefCell<DictCache>,
}

/// The shared state of each parser, keyed by the receiver object's identity.
type SharedMap = Rc<RefCell<HashMap<u64, Rc<KagInstanceShared>>>>;

/// The native instance payload: the parser state plus the cached `macros` /
/// `macroParams` dictionary objects.
///
/// The dictionary caches are behind a cell because a property read refreshes
/// them; the tag dictionary is shared with the owner callbacks, which run while
/// the walk holds the state.
struct KagParserInst {
    state: KagParserState,
    /// The parser's one tag dictionary, cleared before every tag.
    tag_dict: Rc<RefCell<Option<DetachedValue>>>,
    /// The `macros` dictionary and its content.
    macros_cache: RefCell<DictCache>,
    /// The macro-argument stack and its dictionary cache, reachable from a
    /// property read while the payload is borrowed.
    shared: Rc<KagInstanceShared>,
    /// The object this parser belongs to (its scenario scope and the owner of
    /// its callbacks).
    owner: Option<DetachedValue>,
}

impl KagParserInst {
    fn new() -> Self {
        let state = KagParserState::default();
        let shared = Rc::new(KagInstanceShared {
            macro_args: state.macro_args_handle(),
            macro_args_cache: RefCell::default(),
        });
        Self {
            state,
            tag_dict: Rc::new(RefCell::new(None)),
            macros_cache: RefCell::default(),
            shared,
            owner: None,
        }
    }

    /// The state a construction leaves: an empty walk with no cached
    /// dictionary, keeping the object the parser belongs to.
    fn reset(&mut self) {
        self.state.clear();
        self.tag_dict = Rc::new(RefCell::new(None));
        *self.macros_cache.get_mut() = DictCache::default();
        *self.shared.macro_args_cache.borrow_mut() = DictCache::default();
    }
}

/// Re-initialise an instance the way a construction does, keeping the object
/// the parser belongs to.
fn reset_payload(instance: &dyn NativeObject) -> Result<Variant, ObjectError> {
    payload_cell::<KagParserInst>(instance)?
        .borrow_mut()
        .reset();
    Ok(Variant::Void)
}

/// The class this module publishes.
fn class_from(handle: &ClassHandle) -> Result<Rc<NativeClass>, ObjectError> {
    handle
        .borrow()
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or(ObjectError::InvalidObject)
}

/// The instance behind a script object of this class.
///
/// An object that crossed the engine keeps the instance as the receiver of the
/// class-named member the class published, so the lookup uses that receiver
/// when the object itself is only a proxy.
fn class_instance(
    handle: &ClassHandle,
    object: &Rc<dyn Dispatch>,
) -> Result<Option<Rc<dyn NativeObject>>, ObjectError> {
    let class = class_from(handle)?;
    if let Some(instance) = class.instance_for_lookup(Some(object.as_ref())) {
        return Ok(Some(instance));
    }
    let Some(Variant::Object(named)) = object.rust_member(&TjsString::from(class.name())) else {
        return Ok(None);
    };
    let Some(receiver) = named.objthis() else {
        return Ok(None);
    };
    Ok(class.instance_for_lookup(Some(receiver.as_ref())))
}

/// Publish the object a parser belongs to, so a scenario expression runs with
/// it as its scope and its event handlers are reachable.
///
/// An object the engine owns is retained as itself; a Rust object is published
/// as the engine value the bridge anchors it in.
fn publish_owner(
    engine: *mut c_void,
    owner: &Rc<dyn Dispatch>,
) -> Result<DetachedValue, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| engine_error(NOT_BOUND))?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    let globals = services(&ctx).script_globals();
    let unpublished = |error: String| {
        engine_error(format!(
            "KAGParser: the parser object was not published: {error}"
        ))
    };
    match owner.engine_id() {
        Some(id) => host.duplicate_retained(id).map_err(unpublished),
        None => retain_host_object(host, owner, &globals)
            .map_err(|error| unpublished(error.to_string())),
    }
}

// ---------------------------------------------------------------------------
// the walk environment
// ---------------------------------------------------------------------------

/// A boxed expression evaluator (`Env.eval`).
type EvalFn = Box<dyn FnMut(&str) -> Result<EvalResult, String>>;
/// A boxed storage loader (`Env.load_storage`).
type LoadFn = Box<dyn FnMut(&str) -> Result<String, String>>;
/// A boxed owner `onLabel(label, page)` callback.
type LabelClosure = Box<dyn FnMut(&str, Option<&str>)>;
/// A boxed owner `onScript(script, storageShortName, scriptStart)` callback.
type ScriptClosure = Box<dyn FnMut(&str, &str, usize)>;
/// A boxed owner `onJump`/`onCall`/`onReturn` veto callback.
type TagClosure = Box<dyn FnMut(&str, &[(String, String)]) -> bool>;
/// A boxed owner `onScenarioLoad(name)` callback.
type ScenarioLoadClosure = Box<dyn FnMut(&str) -> Option<String>>;
/// A boxed owner `onScenarioLoaded(name)` callback.
type ScenarioLoadedClosure = Box<dyn FnMut(&str)>;

/// Reborrow a boxed label closure as a `dyn FnMut` with the borrow's own
/// object lifetime (`Environ<'a>` is invariant over `'a`).
fn shorten_label_closure<'a>(c: &'a mut LabelClosure) -> LabelCallback<'a> {
    &mut **c
}

/// Reborrow a boxed `onScript` closure (see [`shorten_label_closure`]).
fn shorten_script_closure<'a>(c: &'a mut ScriptClosure) -> ScriptCallback<'a> {
    &mut **c
}

/// Reborrow a boxed tag veto closure (see [`shorten_label_closure`]).
fn shorten_tag_closure<'a>(c: &'a mut TagClosure) -> TagCallback<'a> {
    &mut **c
}

/// Reborrow a boxed `onScenarioLoad` closure (see [`shorten_label_closure`]).
fn shorten_scenario_load_closure<'a>(c: &'a mut ScenarioLoadClosure) -> ScenarioLoadCallback<'a> {
    &mut **c
}

/// Reborrow a boxed `onScenarioLoaded` closure (see [`shorten_label_closure`]).
fn shorten_scenario_loaded_closure<'a>(
    c: &'a mut ScenarioLoadedClosure,
) -> ScenarioLoadedCallback<'a> {
    &mut **c
}

/// The injectable environment [`KagParserState`] walks in: TJS expression
/// evaluation through the bound VM, scenario loading through the attached
/// `engine_api::Storage`, and the optional owner event callbacks.
struct KagEnv {
    eval: EvalFn,
    load: LoadFn,
    label: Option<LabelClosure>,
    script: Option<ScriptClosure>,
    jump: Option<TagClosure>,
    call: Option<TagClosure>,
    return_: Option<TagClosure>,
    scenario_load: Option<ScenarioLoadClosure>,
    scenario_loaded: Option<ScenarioLoadedClosure>,
}

/// A TJS closure that yields an object's string form (`'' + v`, the VM's
/// object-to-string path).
const OBJECT_TO_STRING_SRC: &str = "(function(v){ return '' + v; })";

/// A TJS closure returning the `count` of a dictionary member (a
/// `[name, value, ...]` array). The member is read and counted in TJS so the
/// array's own receiver is used; an array cannot cross as a Rust value without
/// its `count` lookup resolving against the wrong receiver.
const PARAM_MACRO_COUNT_SRC: &str = "(function(d,k){ var a=d[k]; return a.count; })";

/// A TJS closure returning one element of a dictionary member array. Like
/// [`PARAM_MACRO_COUNT_SRC`] the array is indexed in TJS, so only a scalar
/// crosses.
const PARAM_MACRO_ELEMENT_SRC: &str = "(function(d,k,i){ var a=d[k]; return a[i]; })";

/// The string form of an already-evaluated TJS object. The object is passed to
/// a helper closure as a retained argument, so the expression that produced it
/// is never evaluated a second time.
fn object_to_string(scripts: &ScriptScope<'_>, object: &DetachedValue) -> Result<String, String> {
    let engine = scripts.engine();
    let helper = match scripts.evaluate(
        OBJECT_TO_STRING_SRC,
        "KAGParser.to_string",
        ScriptOptions::default(),
    ) {
        Ok(tjs::RetainedValue::Object(helper)) => helper,
        Ok(tjs::RetainedValue::Value(value)) => {
            return Err(format!("KAGParser: object-to-string helper is {value:?}"));
        }
        Err(error) => return Err(error.to_string()),
    };
    let argument = engine.duplicate_retained(object.raw_id())?;
    match engine.call_detached(
        &helper,
        &[TjsValue::Retained(argument.raw_id().as_ptr() as u64)],
    ) {
        Ok(TjsValue::String(text)) => Ok(text),
        Ok(other) => Err(format!("KAGParser: object string form is {other:?}")),
        Err(error) => Err(error),
    }
}

impl KagEnv {
    fn new(
        engine: &'static Tjs2Engine,
        ctx: &CompatCtx,
        storage: Option<*mut Storage>,
        owner: Option<Tjs2ValueId>,
        tag_dict: Rc<RefCell<Option<DetachedValue>>>,
    ) -> Self {
        // The expression is evaluated with the parser as its context: a free
        // name resolves on the parser first (`mp` is the macro parameters) and
        // on the global after it.
        let scripts = ScriptScope::new(engine, ctx);
        let eval: EvalFn = Box::new(move |exp: &str| -> Result<EvalResult, String> {
            // Evaluate the expression exactly once; the object arm carries
            // everything later consumers need, so a side effect cannot run
            // twice.
            let value = scripts
                .evaluate(
                    exp,
                    "KAGParser",
                    ScriptOptions {
                        context: owner.map_or(std::ptr::null_mut(), Tjs2ValueId::as_ptr),
                        lineofs: 0,
                    },
                )
                .map_err(|error| error.to_string())?;
            match value {
                tjs::RetainedValue::Value(TjsValue::Void) => Ok(EvalResult::Void),
                tjs::RetainedValue::Value(TjsValue::Integer(i)) => Ok(EvalResult::Integer(i)),
                tjs::RetainedValue::Value(TjsValue::Real(r)) => Ok(EvalResult::Real(r)),
                tjs::RetainedValue::Value(TjsValue::String(s)) => Ok(EvalResult::Str(s)),
                tjs::RetainedValue::Value(TjsValue::Octet(_)) => {
                    Err("KAGParser: eval produced an octet".to_string())
                }
                tjs::RetainedValue::Value(TjsValue::Object | TjsValue::Retained(_)) => {
                    Err("KAGParser: eval produced an unretained object".to_string())
                }
                tjs::RetainedValue::Object(object) => {
                    // An object is stringified on the string path and tested
                    // with `operator bool` (`Object != nullptr`) on the
                    // condition path. `class_names` fails for the null object
                    // (an object with no dispatch target), so it tells null
                    // apart from a real object.
                    let truthy = engine.class_names(object.raw_id()).is_ok();
                    let text = object_to_string(&scripts, &object)?;
                    Ok(EvalResult::Object { text, truthy })
                }
            }
        });
        let load: LoadFn = Box::new(move |name: &str| {
            let Some(ptr) = storage else {
                return Err("KAGParser: no storage is attached to the compat services".to_string());
            };
            // SAFETY: the host keeps an attached storage alive for the whole
            // VM lifetime (see `CompatServices::attach_storage`).
            let bytes = unsafe { &*ptr }
                .read(strip_file_media(name))
                .map_err(|e| e.to_string())?;
            crate::text::decode_text(&bytes, crate::text::TextEncoding::Detect)
        });
        let label: Option<LabelClosure> = owner.map(|id| -> LabelClosure {
            Box::new(move |label: &str, page: Option<&str>| {
                let arguments = [
                    TjsValue::String(label.to_string()),
                    page.map(|p| TjsValue::String(p.to_string()))
                        .unwrap_or(TjsValue::Void),
                ];
                // A missing `onLabel` or any error the handler raises is
                // ignored.
                let _ = engine.call_member(id, "onLabel", &arguments);
            })
        });
        let script: Option<ScriptClosure> = owner.map(|id| -> ScriptClosure {
            Box::new(move |script: &str, storage: &str, start: usize| {
                let arguments = [
                    TjsValue::String(script.to_string()),
                    TjsValue::String(storage.to_string()),
                    TjsValue::Integer(start as i64),
                ];
                // A missing `onScript` or a handler error is ignored.
                let _ = engine.call_member(id, "onScript", &arguments);
            })
        });
        let jump = owner_tag_closure(engine, owner, "onJump", Rc::clone(&tag_dict));
        let call = owner_tag_closure(engine, owner, "onCall", Rc::clone(&tag_dict));
        let return_ = owner_tag_closure(engine, owner, "onReturn", Rc::clone(&tag_dict));
        let scenario_load: Option<ScenarioLoadClosure> = owner.map(|id| -> ScenarioLoadClosure {
            Box::new(move |name: &str| -> Option<String> {
                // `onScenarioLoad` overrides the scenario only when it returns
                // a string.
                match engine.call_member(
                    id,
                    "onScenarioLoad",
                    &[TjsValue::String(name.to_string())],
                ) {
                    Ok(TjsValue::String(text)) => Some(text),
                    _ => None,
                }
            })
        });
        let scenario_loaded: Option<ScenarioLoadedClosure> =
            owner.map(|id| -> ScenarioLoadedClosure {
                Box::new(move |name: &str| {
                    let _ = engine.call_member(
                        id,
                        "onScenarioLoaded",
                        &[TjsValue::String(name.to_string())],
                    );
                })
            });
        Self {
            eval,
            load,
            label,
            script,
            jump,
            call,
            return_,
            scenario_load,
            scenario_loaded,
        }
    }

    fn environ(&mut self) -> Environ<'_> {
        let fire_label = self.label.as_mut().map(shorten_label_closure);
        let fire_script = self.script.as_mut().map(shorten_script_closure);
        let fire_jump = self.jump.as_mut().map(shorten_tag_closure);
        let fire_call = self.call.as_mut().map(shorten_tag_closure);
        let fire_return = self.return_.as_mut().map(shorten_tag_closure);
        let fire_scenario_load = self
            .scenario_load
            .as_mut()
            .map(shorten_scenario_load_closure);
        let fire_scenario_loaded = self
            .scenario_loaded
            .as_mut()
            .map(shorten_scenario_loaded_closure);
        Environ {
            eval: &mut *self.eval,
            load_storage: &mut *self.load,
            fire_label,
            fire_script,
            fire_jump,
            fire_call,
            fire_return,
            fire_scenario_load,
            fire_scenario_loaded,
        }
    }
}

/// Build an owner veto closure for `member` (`onJump`/`onCall`/`onReturn`). A
/// missing handler or any error leaves the tag processed.
///
/// The closure hands the owner the parser's own tag dictionary — the object
/// `getNextTag` returns.
fn owner_tag_closure(
    engine: &'static Tjs2Engine,
    owner: Option<Tjs2ValueId>,
    member: &'static str,
    tag_dict: Rc<RefCell<Option<DetachedValue>>>,
) -> Option<TagClosure> {
    let owner = owner?;
    Some(Box::new(
        move |name: &str, params: &[(String, String)]| -> bool {
            let Ok(dict) = tag_dictionary(engine, &tag_dict) else {
                return true;
            };
            if let Err(error) = fill_tag_dict(engine, &dict, name, params) {
                log::debug!("KAGParser: the {member} tag dictionary could not be filled: {error}");
                return true;
            }
            match engine.call_member(
                owner,
                member,
                &[TjsValue::Retained(dict.raw_id().as_ptr() as u64)],
            ) {
                Ok(value) => tjs_value_truthy(&value),
                Err(_) => true,
            }
        },
    ))
}

/// Build the walk environment for a member call, resolving the VM, the storage
/// and the owner object.
fn make_env(engine: *mut c_void, inst: &KagParserInst) -> Result<KagEnv, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| engine_error(NOT_BOUND))?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    let storage = services(&ctx).storage();
    Ok(KagEnv::new(
        host,
        &ctx,
        storage,
        inst.owner.as_ref().map(DetachedValue::raw_id),
        Rc::clone(&inst.tag_dict),
    ))
}

// ---------------------------------------------------------------------------
// dictionaries
// ---------------------------------------------------------------------------

/// Synchronize the live `macros` dictionary with the parser's macro table.
///
/// The parser keeps one `macros` dictionary that scripts and
/// `@macro`/`@erasemacro` both mutate and the walk reads. The walk state owns
/// the table, so:
/// * when the state changed since the last publish, rebuild the cached
///   dictionary from it;
/// * otherwise read the cached dictionary back, picking up script mutations.
fn sync_macros(host: &Tjs2Engine, inst: &mut KagParserInst) -> Result<(), String> {
    let mut guard = inst.macros_cache.borrow_mut();
    let cache = &mut *guard;
    let Some(dict_id) = cache.dict.as_ref().map(DetachedValue::raw_id) else {
        return Ok(());
    };
    let state_entries = inst.state.macros_entries();
    if state_entries != cache.snapshot {
        return publish_cached_dict(host, &mut cache.dict, &mut cache.snapshot, &state_entries);
    }
    let names = host.enum_members(dict_id)?;
    let mut entries: Vec<(String, String)> = Vec::with_capacity(names.len());
    for name in names {
        let body = scalar_member(host, dict_id, &name).unwrap_or_default();
        entries.push((name, body));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    if entries != cache.snapshot {
        inst.state.set_macros(entries.clone());
        cache.snapshot = entries;
    }
    Ok(())
}

/// Publish `entries` through a cached dictionary: reuse the cached object while
/// the content is unchanged — the parser hands the same dictionary out on every
/// read — and rebuild it when the content changed. A TJS `Dictionary` cannot be
/// cleared through an instance member (`clear` and `assign` are class members,
/// so instance lookup misses them), so an unchanged read reuses the object and
/// a changed one replaces it.
fn publish_cached_dict(
    host: &Tjs2Engine,
    cache: &mut Option<DetachedValue>,
    snapshot: &mut Vec<(String, String)>,
    entries: &[(String, String)],
) -> Result<(), String> {
    if cache.is_some() && snapshot.as_slice() == entries {
        return Ok(());
    }
    *cache = Some(retain_dict(host, entries)?);
    *snapshot = entries.to_vec();
    Ok(())
}

/// Retain an object-valued member of a retained object. `member` records the
/// object as the most recent object result, which the detached retention
/// resolves against.
fn retain_object_member(
    host: &Tjs2Engine,
    object: Tjs2ValueId,
    key: &str,
) -> Option<DetachedValue> {
    if !matches!(host.member(object, key), Ok(TjsValue::Object)) {
        return None;
    }
    host.retain_value_detached(&TjsValue::Object).ok()
}

/// A scalar member in its string form.
fn scalar_member(host: &Tjs2Engine, object: Tjs2ValueId, key: &str) -> Option<String> {
    match host.member(object, key) {
        Ok(TjsValue::String(value)) => Some(value),
        Ok(TjsValue::Integer(value)) => Some(value.to_string()),
        Ok(TjsValue::Real(value)) => Some(value.to_string()),
        _ => None,
    }
}

/// A dictionary/array element count, read from the object's `count` member.
fn object_count(host: &Tjs2Engine, object: Tjs2ValueId) -> Result<i64, String> {
    match host.member(object, "count")? {
        TjsValue::Integer(count) => Ok(count),
        TjsValue::Real(count) => Ok(count as i64),
        other => Err(format!("KAGParser: count is not numeric ({other:?})")),
    }
}

/// Build a TJS array of strings.
///
/// The array is the VM's own array class and every item is appended with the
/// VM's `add` method, so no script is compiled for it.
fn string_array(engine: &Tjs2Engine, items: &[String]) -> Result<DetachedValue, String> {
    let array = engine.new_array()?;
    for item in items {
        engine.array_add(array.raw_id(), &TjsValue::String(item.clone()))?;
    }
    Ok(array)
}

/// Build a real TJS Dictionary from ordered `(key, value)` entries.
fn retain_dict(engine: &Tjs2Engine, entries: &[(String, String)]) -> Result<DetachedValue, String> {
    let dict = event_dictionary(engine)?;
    for (key, value) in entries {
        engine.set_member(dict.raw_id(), key, &TjsValue::String(value.clone()))?;
    }
    Ok(dict)
}

/// The parser's tag dictionary, cleared and ready to be filled.
///
/// The parser keeps one dictionary and clears it before every tag, so the
/// script sees the same dictionary object for every tag of the walk — and the
/// owner handlers (`onJump`, `onCall`, `onReturn`) receive that same object.
///
/// The dictionary is created on the first tag instead of in the constructor, so
/// a parser that never walks a scenario allocates nothing.
fn tag_dictionary(
    engine: &Tjs2Engine,
    slot: &Rc<RefCell<Option<DetachedValue>>>,
) -> Result<DetachedValue, String> {
    let id = {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(event_dictionary(engine)?);
        }
        let Some(dict) = slot.as_ref() else {
            // The dictionary was created just above.
            return Err("KAGParser: the tag dictionary is missing".to_string());
        };
        dict.raw_id()
    };
    clear_dictionary(engine, id)?;
    // The caller gets its own handle; the payload keeps the dictionary alive
    // for the parser's lifetime.
    engine.duplicate_retained(id)
}

/// Empty a dictionary.
///
/// The dictionary class's `clear` is a class member, so it is not reachable
/// through the instance's own member table; deleting every member reaches the
/// same state.
fn clear_dictionary(engine: &Tjs2Engine, dict: Tjs2ValueId) -> Result<(), String> {
    for name in engine.enum_members(dict)? {
        engine.delete_member(dict, &name)?;
    }
    Ok(())
}

/// Fill a tag dictionary: `tagname`, every attribute in source order, and
/// `taglist` (the member names in insertion order).
fn fill_tag_dict(
    engine: &Tjs2Engine,
    dict: &DetachedValue,
    name: &str,
    params: &[(String, String)],
) -> Result<(), String> {
    engine.set_member(
        dict.raw_id(),
        "tagname",
        &TjsValue::String(name.to_string()),
    )?;
    for (key, value) in params {
        // An attribute whose name is empty (a tag written `[x =v]`) has no
        // member in the dictionary: the name stays in `taglist` only.
        if key.is_empty() {
            continue;
        }
        engine.set_member(dict.raw_id(), key, &TjsValue::String(value.clone()))?;
    }
    let mut names: Vec<String> = Vec::with_capacity(params.len() + 1);
    names.push("tagname".to_string());
    names.extend(params.iter().map(|(key, _)| key.clone()));
    let taglist = string_array(engine, &names)?;
    engine.set_member(
        dict.raw_id(),
        "taglist",
        &TjsValue::Retained(taglist.raw_id().as_ptr() as u64),
    )?;
    Ok(())
}

/// Build the `store()` dictionary for the current state.
fn build_store_dict(host: &Tjs2Engine, state: &KagParserState) -> Result<DetachedValue, String> {
    let dict = event_dictionary(host)?;
    let raw = dict.raw_id();
    // The emulator snapshot `restore` reads; its saved walk position is
    // ignored so the label rewind still applies.
    host.set_member(raw, "data", &TjsValue::String(state.store()))?;
    // The save-format top-level members, plus the `cur*` walk state.
    for (key, value) in [
        (
            "storageName",
            TjsValue::String(state.storage_name().to_string()),
        ),
        (
            "storageShortName",
            TjsValue::String(state.storage_short_name().to_string()),
        ),
        ("curLabel", TjsValue::String(state.cur_label().to_string())),
        ("curLine", TjsValue::Integer(state.cur_line() as i64)),
        ("curPos", TjsValue::Integer(state.cur_pos() as i64)),
        (
            "lineBuffer",
            TjsValue::String(state.line_buffer().to_string()),
        ),
        (
            "lineBufferUsing",
            TjsValue::Integer(state.line_buffer_using() as i64),
        ),
        (
            "ExcludeLevel",
            TjsValue::Integer(i64::from(state.exclude_level())),
        ),
        ("IfLevel", TjsValue::Integer(i64::from(state.if_level()))),
        (
            "ExcludeLevelStack",
            TjsValue::String(state::encode_int_stack(state.exclude_level_stack())),
        ),
        (
            "IfLevelExecutedStack",
            TjsValue::String(state::encode_bool_stack(state.if_level_executed_stack())),
        ),
        (
            "macroArgStackBase",
            TjsValue::Integer(state.macro_args_base() as i64),
        ),
        (
            "macroArgStackDepth",
            TjsValue::Integer(state.macro_args_depth() as i64),
        ),
    ] {
        host.set_member(raw, key, &value)?;
    }
    // `macros` dictionary.
    let macros = retain_dict(host, &state.macros_entries())?;
    host.set_member(
        raw,
        "macros",
        &TjsValue::Retained(macros.raw_id().as_ptr() as u64),
    )?;
    drop(macros);
    // `macroArgs`: an array of dictionaries.
    let levels = host.new_array()?;
    let macro_args = state.macro_args_entries();
    for (index, level) in macro_args.iter().enumerate() {
        let level_dict = retain_dict(host, level)?;
        host.set_member(
            levels.raw_id(),
            &index.to_string(),
            &TjsValue::Retained(level_dict.raw_id().as_ptr() as u64),
        )?;
        drop(level_dict);
    }
    host.set_member(
        raw,
        "macroArgs",
        &TjsValue::Retained(levels.raw_id().as_ptr() as u64),
    )?;
    drop(levels);
    // `callStack`: an array of dictionaries.
    let stack = host.new_array()?;
    for (index, entry) in state.call_stack_snapshots().iter().enumerate() {
        let entry_dict = event_dictionary(host)?;
        let entry_raw = entry_dict.raw_id();
        for (key, value) in [
            ("storage", TjsValue::String(entry.storage.clone())),
            ("label", TjsValue::String(entry.label.clone())),
            ("offset", TjsValue::Integer(entry.offset as i64)),
            ("orgLineStr", TjsValue::String(entry.org_line_str.clone())),
            ("lineBuffer", TjsValue::String(entry.line_buffer.clone())),
            (
                "lineBufferUsing",
                TjsValue::Integer(entry.line_buffer_using as i64),
            ),
            ("pos", TjsValue::Integer(entry.pos as i64)),
            (
                "macroArgStackBase",
                TjsValue::Integer(entry.macro_arg_stack_base as i64),
            ),
            (
                "macroArgStackDepth",
                TjsValue::Integer(entry.macro_arg_stack_depth as i64),
            ),
            (
                "ExcludeLevel",
                TjsValue::Integer(i64::from(entry.exclude_level)),
            ),
            ("IfLevel", TjsValue::Integer(i64::from(entry.if_level))),
            (
                "ExcludeLevelStack",
                TjsValue::String(entry.exclude_level_stack.clone()),
            ),
            (
                "IfLevelExecutedStack",
                TjsValue::String(entry.if_level_executed_stack.clone()),
            ),
        ] {
            host.set_member(entry_raw, key, &value)?;
        }
        host.set_member(
            stack.raw_id(),
            &index.to_string(),
            &TjsValue::Retained(entry_raw.as_ptr() as u64),
        )?;
        drop(entry_dict);
    }
    host.set_member(
        raw,
        "callStack",
        &TjsValue::Retained(stack.raw_id().as_ptr() as u64),
    )?;
    drop(stack);
    Ok(dict)
}

/// Convert a save dictionary into the emulator's ordered entries for
/// `KagParserState::restore_decoded`, mapping the member names the save format
/// carries onto the state's keys.
fn dict_to_entries(host: &Tjs2Engine, dict: Tjs2ValueId) -> Result<Vec<(String, String)>, String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let scalar = |src: &str, dst: &str, entries: &mut Vec<(String, String)>| {
        if let Some(value) = scalar_member(host, dict, src) {
            entries.push((dst.to_string(), value));
        }
    };
    // Top-level scalars, mapped onto the emulator's walk state.
    scalar("storageName", "storageName", &mut entries);
    scalar("storageShortName", "storageShortName", &mut entries);
    scalar("curLabel", "curLabel", &mut entries);
    scalar("curLine", "curLine", &mut entries);
    scalar("curPos", "curPos", &mut entries);
    scalar("lineBuffer", "lineBuffer", &mut entries);
    scalar("lineBufferUsing", "lineBufferUsing", &mut entries);
    scalar("ignoreCR", "ignoreCR", &mut entries);
    scalar("processSpecialTags", "processSpecialTags", &mut entries);
    scalar("multiLineTagEnabled", "multiLineTagEnabled", &mut entries);
    scalar("debugLevel", "debugLevel", &mut entries);
    scalar("ExcludeLevel", "excludeLevel", &mut entries);
    scalar("IfLevel", "ifLevel", &mut entries);
    scalar("ExcludeLevelStack", "excludeLevelStack", &mut entries);
    scalar("IfLevelExecutedStack", "ifLevelExecutedStack", &mut entries);
    scalar("macroArgStackBase", "macroArgStackBase", &mut entries);

    // `macroArgs`, including the depth check a malformed save must fail.
    let explicit_depth =
        host.member(dict, "macroArgStackDepth")
            .ok()
            .and_then(|value| match value {
                TjsValue::Integer(v) => Some(v),
                TjsValue::Real(v) => Some(v as i64),
                _ => None,
            });
    if let Some(levels) = retain_object_member(host, dict, "macroArgs") {
        let count = object_count(host, levels.raw_id())?;
        if explicit_depth.unwrap_or(0) != count {
            return Err("Malformed savedata, data may damaged.".to_string());
        }
        entries.push(("macroArgStackDepth".to_string(), count.to_string()));
        for index in 0..count {
            let Some(level) = retain_object_member(host, levels.raw_id(), &index.to_string())
            else {
                continue;
            };
            for (ordinal, key) in host.enum_members(level.raw_id())?.iter().enumerate() {
                let value = scalar_member(host, level.raw_id(), key).unwrap_or_default();
                entries.push((format!("macroArgs.{index}.{ordinal}.name"), key.clone()));
                entries.push((format!("macroArgs.{index}.{ordinal}.value"), value));
            }
            drop(level);
        }
        drop(levels);
    }

    // `macros`.
    if let Some(macros) = retain_object_member(host, dict, "macros") {
        let names = host.enum_members(macros.raw_id())?;
        entries.push(("macrosCount".to_string(), names.len().to_string()));
        for name in &names {
            let body = scalar_member(host, macros.raw_id(), name).unwrap_or_default();
            entries.push((format!("macros.{}", kvp::escape_field(name)), body));
        }
        drop(macros);
    }

    // `callStack`: the save entry keys are mapped onto the emulator's
    // (`orgLineStr` → `orgSig`, `pos` → `curPos`, `lineBuffer`/
    // `lineBufferUsing` → the entry's expansion buffer).
    if let Some(stack) = retain_object_member(host, dict, "callStack") {
        let count = object_count(host, stack.raw_id())?;
        entries.push(("callStackCount".to_string(), count.to_string()));
        for index in 0..count {
            let Some(entry) = retain_object_member(host, stack.raw_id(), &index.to_string()) else {
                continue;
            };
            let prefix = format!("callStack.{index}.");
            for (src, dst) in [
                ("storage", "storage"),
                ("label", "label"),
                ("offset", "offset"),
                ("orgLineStr", "orgSig"),
                ("lineBuffer", "lineBuffer"),
                ("lineBufferUsing", "lineBufferUsing"),
                ("pos", "curPos"),
                ("macroArgStackBase", "macroArgStackBase"),
                ("macroArgStackDepth", "macroArgStackDepth"),
                ("ExcludeLevel", "excludeLevel"),
                ("IfLevel", "ifLevel"),
                ("ExcludeLevelStack", "excludeLevelStack"),
                ("IfLevelExecutedStack", "ifLevelExecutedStack"),
            ] {
                if let Some(value) = scalar_member(host, entry.raw_id(), src) {
                    entries.push((format!("{prefix}{dst}"), value));
                }
            }
            drop(entry);
        }
        drop(stack);
    }
    Ok(entries)
}

/// One `paramMacros` entry: the macro name and its `[name, value, ...]` pairs.
type ParamMacroEntry = (String, Vec<(String, String)>);

/// Build a `paramMacros` dictionary: macro name → the flattened
/// `[name, value, name, value, ...]` array the plugin's readme documents.
fn retain_param_macros_dict(
    host: &Tjs2Engine,
    entries: &[(String, Vec<(String, String)>)],
) -> Result<DetachedValue, String> {
    let dict = event_dictionary(host)?;
    for (name, list) in entries {
        let mut flat: Vec<String> = Vec::with_capacity(list.len() * 2);
        for (key, value) in list {
            flat.push(key.clone());
            flat.push(value.clone());
        }
        let array = string_array(host, &flat)?;
        host.set_member(
            dict.raw_id(),
            name,
            &TjsValue::Retained(array.raw_id().as_ptr() as u64),
        )?;
    }
    Ok(dict)
}

/// Read a `paramMacros` dictionary back into the state's ordered entries.
/// Each value is the alternating `[name, value, ...]` array; a missing or
/// non-array value is an error. The count and the elements are read through TJS
/// helpers (see [`PARAM_MACRO_COUNT_SRC`] and [`PARAM_MACRO_ELEMENT_SRC`]) so no
/// object crosses.
fn read_param_macros_dict(
    host: &Tjs2Engine,
    scripts: &ScriptScope<'_>,
    dict: Tjs2ValueId,
) -> Result<Vec<ParamMacroEntry>, String> {
    let view = host.duplicate_retained(dict)?;
    let names = crate::natives::plugins::scripts_ex::data_member_names(host, &view)?;
    let count_helper = retained_object(scripts, PARAM_MACRO_COUNT_SRC)?;
    let element_helper = retained_object(scripts, PARAM_MACRO_ELEMENT_SRC)?;
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let count = match call_param_macro_helper(host, &count_helper, dict, &name, None)? {
            TjsValue::Integer(value) => value,
            TjsValue::Real(value) => value as i64,
            other => {
                return Err(format!(
                    "KAGParser.paramMacros: {name} is not an array ({other:?})"
                ));
            }
        };
        if count < 0 {
            return Err(format!(
                "KAGParser.paramMacros: {name} has a negative parameter count"
            ));
        }
        if count % 2 != 0 {
            return Err(format!(
                "KAGParser.paramMacros: {name} has an odd-length parameter list"
            ));
        }
        let half = usize::try_from(count / 2)
            .map_err(|_| format!("KAGParser.paramMacros: {name} has too many parameters"))?;
        let mut list = Vec::with_capacity(half);
        let mut index = 0;
        while index < count {
            let key = scalar_param_macro_element(host, &element_helper, dict, &name, index)?;
            let value = scalar_param_macro_element(host, &element_helper, dict, &name, index + 1)?;
            list.push((key, value));
            index += 2;
        }
        entries.push((name, list));
    }
    Ok(entries)
}

/// Invoke a `paramMacros` reader helper with the dictionary and macro name (and,
/// for an element read, the array index). The dictionary is duplicated so the
/// call's argument conversion cannot invalidate the caller's handle for the
/// next iteration.
fn call_param_macro_helper(
    host: &Tjs2Engine,
    helper: &DetachedValue,
    dict: Tjs2ValueId,
    name: &str,
    index: Option<i64>,
) -> Result<TjsValue, String> {
    let dict_arg = host.duplicate_retained(dict)?;
    let mut arguments = vec![
        TjsValue::Retained(dict_arg.raw_id().as_ptr() as u64),
        TjsValue::String(name.to_string()),
    ];
    if let Some(index) = index {
        arguments.push(TjsValue::Integer(index));
    }
    host.call_detached(helper, &arguments)
}

/// Read one element of a `paramMacros` array through the element helper and
/// render it as a scalar's text form.
fn scalar_param_macro_element(
    host: &Tjs2Engine,
    helper: &DetachedValue,
    dict: Tjs2ValueId,
    name: &str,
    index: i64,
) -> Result<String, String> {
    match call_param_macro_helper(host, helper, dict, name, Some(index))? {
        TjsValue::String(value) => Ok(value),
        TjsValue::Integer(value) => Ok(value.to_string()),
        TjsValue::Real(value) => Ok(value.to_string()),
        TjsValue::Void => Ok(String::new()),
        other => Err(format!(
            "KAGParser.paramMacros: {name}[{index}] is not a scalar ({other:?})"
        )),
    }
}

/// Evaluate a small object expression (a TJS helper) and retain the resulting
/// object.
fn retained_object(scripts: &ScriptScope<'_>, expression: &str) -> Result<DetachedValue, String> {
    match scripts
        .evaluate(expression, "KAGParser", ScriptOptions::default())
        .map_err(|e| e.to_string())?
    {
        tjs::RetainedValue::Object(object) => Ok(object),
        tjs::RetainedValue::Value(value) => Err(format!(
            "KAGParser: expression {expression:?} did not yield an object ({value:?})"
        )),
    }
}

/// The tag dictionary's content as a member result.
fn tag_result(
    host: &Tjs2Engine,
    slot: &Rc<RefCell<Option<DetachedValue>>>,
    name: &str,
    params: &[(String, String)],
) -> Result<Variant, ObjectError> {
    let dict = tag_dictionary(host, slot).map_err(engine_error)?;
    fill_tag_dict(host, &dict, name, params).map_err(engine_error)?;
    object_variant(host, dict)
}

// ---------------------------------------------------------------------------
// scenario / walk
// ---------------------------------------------------------------------------

/// `loadScenario(storageName)`.
fn load_scenario(
    engine: *mut c_void,
    inst: &mut KagParserInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("KAGParser.loadScenario requires 1 argument"));
    };
    let name = param_to_string(value).map_err(engine_error)?;
    let mut env = make_env(engine, inst)?;
    log::info!("KAGParser: scenario loaded : {name}");
    inst.state
        .load_scenario(&name, &mut env.environ())
        .map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `getNextTag()` — the next tag as a real Dictionary, or void at the end of
/// the scenario.
fn get_next_tag(engine: *mut c_void, inst: &mut KagParserInst) -> Result<Variant, ObjectError> {
    let host = host_of(engine)?;
    let mut env = make_env(engine, inst)?;
    // Pick up script mutations of the live `macros` table before the walk.
    sync_macros(host, inst).map_err(engine_error)?;
    match inst
        .state
        .next_tag(&mut env.environ())
        .map_err(engine_error)?
    {
        Some((name, params)) => tag_result(host, &inst.tag_dict, &name, &params),
        None => Ok(Variant::Void),
    }
}

/// `goToLabel(label)`.
fn go_to_label(inst: &mut KagParserInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("KAGParser.goToLabel requires 1 argument"));
    };
    let name = param_to_string(value).map_err(engine_error)?;
    inst.state.go_to_label(&name).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `callLabel(label)`.
fn call_label(
    engine: *mut c_void,
    inst: &mut KagParserInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("KAGParser.callLabel requires 1 argument"));
    };
    let name = param_to_string(value).map_err(engine_error)?;
    let mut env = make_env(engine, inst)?;
    inst.state
        .call_label(&name, &mut env.environ())
        .map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `assign(src)` — copy another parser's state. A non-object or a non-parser
/// object raises the same specification error.
fn assign(
    engine: *mut c_void,
    class: &ClassHandle,
    inst: &mut KagParserInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("KAGParser.assign requires 1 argument"));
    };
    host_of(engine)?;
    let Variant::Object(closure) = value else {
        return Err(engine_error(UNSPECIFIED));
    };
    let Some(object) = closure.object() else {
        return Err(engine_error(UNSPECIFIED));
    };
    let Some(source) = class_instance(class, object)? else {
        return Err(engine_error(UNSPECIFIED));
    };
    let cell = payload_cell::<KagParserInst>(source.as_ref())?;
    // A source that is this very object is already borrowed by this call, and
    // copying a parser onto itself changes nothing.
    if let Ok(source) = cell.try_borrow() {
        inst.state.assign_from(&source.state);
    }
    Ok(Variant::Void)
}

/// `clear()`.
fn clear(inst: &mut KagParserInst) -> Result<Variant, ObjectError> {
    inst.state.clear();
    Ok(Variant::Void)
}

/// `store()` — the parser state as a dictionary.
fn store(engine: *mut c_void, inst: &KagParserInst) -> Result<Variant, ObjectError> {
    let host = host_of(engine)?;
    let dict = build_store_dict(host, &inst.state).map_err(engine_error)?;
    object_variant(host, dict)
}

/// `restore(dict)` — restore from a `store()` dictionary. The argument must be
/// an object; our own snapshots are read through the `data` member, and
/// dictionary-shaped saves are imported through [`dict_to_entries`].
fn restore(
    engine: *mut c_void,
    inst: &mut KagParserInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("KAGParser.restore requires 1 argument"));
    };
    let resolved = resolve(engine).ok_or_else(|| engine_error(NOT_BOUND))?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    let object = retained_argument(
        host,
        services(&ctx),
        value,
        "KAGParser.restore: please specify the dictionary returned by store()",
    )?;
    let mut env = make_env(engine, inst)?;
    match host.member(object.raw_id(), "data") {
        // The emulator's own snapshot; `restore` applies the save fields and
        // rewinds to `curLabel`.
        Ok(TjsValue::String(snapshot)) => {
            inst.state
                .restore(&snapshot, &mut env.environ())
                .map_err(engine_error)?;
        }
        // A save-format dictionary (or anything else): import it.
        _ => {
            let entries = dict_to_entries(host, object.raw_id()).map_err(engine_error)?;
            inst.state
                .restore_decoded(entries, &mut env.environ())
                .map_err(engine_error)?;
        }
    }
    Ok(Variant::Void)
}

/// `clearCallStack()`.
fn clear_call_stack(inst: &mut KagParserInst) -> Result<Variant, ObjectError> {
    inst.state.clear_call_stack();
    Ok(Variant::Void)
}

/// `popMacroArgs()`.
fn pop_macro_args(inst: &mut KagParserInst) -> Result<Variant, ObjectError> {
    inst.state.pop_macro_args_public().map_err(engine_error)?;
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// properties
// ---------------------------------------------------------------------------

/// `macros` — the parser's macro table as a dictionary.
fn macros(engine: *mut c_void, inst: &KagParserInst) -> Result<Variant, ObjectError> {
    let host = host_of(engine)?;
    let entries = inst.state.macros_entries();
    let mut guard = inst.macros_cache.borrow_mut();
    let cache = &mut *guard;
    publish_cached_dict(host, &mut cache.dict, &mut cache.snapshot, &entries)
        .map_err(engine_error)?;
    match cache.dict.as_ref() {
        Some(dict) => duplicate_variant(host, dict, "macros"),
        None => Ok(Variant::Void),
    }
}

/// `macroParams` / `mp` — the top macro-args dictionary, or `null` when the
/// stack is empty. The getter sees only its receiver, so a condition evaluated
/// while the walk holds the payload can still read the macro parameters.
fn macro_params_property(
    engine: *mut c_void,
    shared_map: SharedMap,
    member: &'static str,
) -> MemberFn {
    let get_map = Rc::clone(&shared_map);
    let get: Rc<tjs::native_seam::ObjThisPropertyGetter> = Rc::new(move |receiver| {
        let receiver =
            receiver.ok_or_else(|| engine_error("KAGParser: the parser receiver is missing"))?;
        let key = receiver
            .object_id()
            .ok_or_else(|| engine_error("KAGParser: the parser receiver has no identity"))?;
        let shared = {
            let map = get_map.borrow();
            map.get(&key).cloned()
        }
        .ok_or_else(|| engine_error("KAGParser: the parser instance is not registered"))?;
        let host = host_of(engine)?;
        let entries = shared.macro_args.borrow().last().cloned();
        let Some(entries) = entries else {
            return Ok(Variant::Object(Closure::null()));
        };
        let mut guard = shared.macro_args_cache.borrow_mut();
        let cache = &mut *guard;
        publish_cached_dict(host, &mut cache.dict, &mut cache.snapshot, &entries)
            .map_err(engine_error)?;
        match cache.dict.as_ref() {
            Some(dict) => duplicate_variant(host, dict, "macroParams"),
            None => Ok(Variant::Void),
        }
    });
    let set: Rc<tjs::native_seam::ObjThisPropertySetter> = Rc::new(move |_value, _receiver| {
        Err(engine_error(format!(
            "KAGParser.{member}: the member cannot be written"
        )))
    });
    MemberFn::ReceiverProperty {
        get,
        set: Some(set),
        write: class_only,
    }
}

/// `paramMacros` — the dictionary of registered parameter macros.
fn param_macros(engine: *mut c_void, inst: &KagParserInst) -> Result<Variant, ObjectError> {
    let host = host_of(engine)?;
    let entries = inst.state.param_macros_entries();
    let dict = retain_param_macros_dict(host, &entries).map_err(engine_error)?;
    object_variant(host, dict)
}

/// `paramMacros = dict` — replace the registered parameter macros from a
/// dictionary of `[name, value, ...]` arrays.
fn set_param_macros(
    engine: *mut c_void,
    inst: &mut KagParserInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let host = host_of(engine)?;
    let resolved = resolve(engine).ok_or_else(|| engine_error(NOT_BOUND))?;
    let ctx = resolved.ctx();
    let object = retained_argument(
        host,
        services(&ctx),
        value,
        "KAGParser.paramMacros: please specify a dictionary",
    )?;
    let scripts = ScriptScope::new(resolved.engine(), &ctx);
    match read_param_macros_dict(host, &scripts, object.raw_id()) {
        Ok(entries) => {
            inst.state.set_param_macros(entries);
            Ok(Variant::Void)
        }
        Err(error) => Err(engine_error(error)),
    }
}

/// `curStorage = name` — load the named scenario.
fn set_cur_storage(
    engine: *mut c_void,
    inst: &mut KagParserInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let name = param_to_string(value).map_err(engine_error)?;
    let mut env = make_env(engine, inst)?;
    inst.state
        .load_scenario(&name, &mut env.environ())
        .map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `debugLevel = level` — the script's integer conversion, which truncates
/// reals and raises on objects.
fn set_debug_level(inst: &mut KagParserInst, value: &Variant) -> Result<Variant, ObjectError> {
    let level = argument_as_integer(value).map_err(engine_error)?;
    inst.state.debug_level = level as i32;
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// the member table
// ---------------------------------------------------------------------------

/// A boolean property backed by one payload field.
fn bool_property(get: fn(&KagParserInst) -> bool, set: fn(&mut KagParserInst, bool)) -> MemberFn {
    native_seam::property::<KagParserInst>(
        move |payload| Ok(Variant::Integer(i64::from(get(payload)))),
        Some(move |payload: &mut KagParserInst, value: &Variant| {
            set(payload, param_to_bool(value));
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// Register a parser instance's shared state under its receiver's identity.
fn register_shared(
    shared_map: &SharedMap,
    receiver: &Rc<dyn Dispatch>,
    instance: &Rc<NativeInstance<KagParserInst>>,
) -> Result<(), ObjectError> {
    let receiver_key = receiver.object_id().ok_or(ObjectError::NoIdentity)?;
    let instance_key = instance.dispatch().object_id();
    let shared = {
        let cell = payload_cell::<KagParserInst>(instance.as_ref())?;
        let payload = cell.borrow();
        Rc::clone(&payload.shared)
    };
    {
        let mut map = shared_map.borrow_mut();
        map.insert(receiver_key, Rc::clone(&shared));
        if let Some(instance_key) = instance_key {
            map.insert(instance_key, shared);
        }
    }
    let map = Rc::clone(shared_map);
    instance.set_cleanup(Rc::new(move |_payload| {
        let mut map = map.borrow_mut();
        map.remove(&receiver_key);
        if let Some(instance_key) = instance_key {
            map.remove(&instance_key);
        }
    }));
    Ok(())
}

/// The one class object and member table this class publishes.
fn kag_parser_class(engine: *mut c_void) -> Rc<NativeClass> {
    let handle: ClassHandle = Rc::new(RefCell::new(None));
    let shared_map: SharedMap = Rc::new(RefCell::new(HashMap::new()));
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    table.push((
        "loadScenario",
        native_seam::instance(move |inst: &mut KagParserInst, arguments, _objthis| {
            load_scenario(engine, inst, arguments)
        }),
    ));
    table.push((
        "goToLabel",
        native_seam::instance(|inst: &mut KagParserInst, arguments, _objthis| {
            go_to_label(inst, arguments)
        }),
    ));
    table.push((
        "callLabel",
        native_seam::instance(move |inst: &mut KagParserInst, arguments, _objthis| {
            call_label(engine, inst, arguments)
        }),
    ));
    table.push((
        "getNextTag",
        native_seam::instance(move |inst: &mut KagParserInst, _arguments, _objthis| {
            get_next_tag(engine, inst)
        }),
    ));
    let class_handle = Rc::clone(&handle);
    table.push((
        "assign",
        native_seam::instance(move |inst: &mut KagParserInst, arguments, _objthis| {
            assign(engine, &class_handle, inst, arguments)
        }),
    ));
    table.push((
        "clear",
        native_seam::instance(|inst: &mut KagParserInst, _arguments, _objthis| clear(inst)),
    ));
    table.push((
        "store",
        native_seam::instance(move |inst: &mut KagParserInst, _arguments, _objthis| {
            store(engine, inst)
        }),
    ));
    table.push((
        "restore",
        native_seam::instance(move |inst: &mut KagParserInst, arguments, _objthis| {
            restore(engine, inst, arguments)
        }),
    ));
    table.push((
        "clearCallStack",
        native_seam::instance(|inst: &mut KagParserInst, _arguments, _objthis| {
            clear_call_stack(inst)
        }),
    ));
    table.push((
        "popMacroArgs",
        native_seam::instance(|inst: &mut KagParserInst, _arguments, _objthis| {
            pop_macro_args(inst)
        }),
    ));
    table.push((
        "interrupt",
        native_seam::instance(|inst: &mut KagParserInst, _arguments, _objthis| {
            inst.state.interrupt();
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "resetInterrupt",
        native_seam::instance(|inst: &mut KagParserInst, _arguments, _objthis| {
            inst.state.reset_interrupt();
            Ok(Variant::Void)
        }),
    ));

    table.push((
        "ignoreCR",
        bool_property(
            |inst| inst.state.ignore_cr,
            |inst, value| inst.state.ignore_cr = value,
        ),
    ));
    table.push((
        "processSpecialTags",
        bool_property(
            |inst| inst.state.process_special_tags,
            |inst, value| inst.state.process_special_tags = value,
        ),
    ));
    table.push((
        "multiLineTagEnabled",
        bool_property(
            |inst| inst.state.multi_line_tag_enabled,
            |inst, value| inst.state.multi_line_tag_enabled = value,
        ),
    ));
    table.push((
        "debugLevel",
        native_seam::property::<KagParserInst>(
            |inst: &KagParserInst| Ok(Variant::Integer(i64::from(inst.state.debug_level))),
            Some(set_debug_level),
            class_only,
        ),
    ));
    table.push((
        "curLine",
        native_seam::property::<KagParserInst>(
            |inst: &KagParserInst| Ok(Variant::Integer(inst.state.cur_line() as i64)),
            Some(|_: &mut KagParserInst, _: &Variant| {
                Err(engine_error(
                    "KAGParser.curLine: the member cannot be written",
                ))
            }),
            class_only,
        ),
    ));
    table.push((
        "curPos",
        native_seam::property::<KagParserInst>(
            |inst: &KagParserInst| Ok(Variant::Integer(inst.state.cur_pos() as i64)),
            Some(|_: &mut KagParserInst, _: &Variant| {
                Err(engine_error(
                    "KAGParser.curPos: the member cannot be written",
                ))
            }),
            class_only,
        ),
    ));
    table.push((
        "curLineStr",
        native_seam::property::<KagParserInst>(
            |inst: &KagParserInst| {
                Ok(Variant::String(TjsString::from(
                    inst.state.cur_line_str().to_string(),
                )))
            },
            Some(|_: &mut KagParserInst, _: &Variant| {
                Err(engine_error(
                    "KAGParser.curLineStr: the member cannot be written",
                ))
            }),
            class_only,
        ),
    ));
    table.push((
        "callStackDepth",
        native_seam::property::<KagParserInst>(
            |inst: &KagParserInst| Ok(Variant::Integer(inst.state.call_stack_depth() as i64)),
            Some(|_: &mut KagParserInst, _: &Variant| {
                Err(engine_error(
                    "KAGParser.callStackDepth: the member cannot be written",
                ))
            }),
            class_only,
        ),
    ));
    table.push((
        "curStorage",
        native_seam::property::<KagParserInst>(
            |inst: &KagParserInst| {
                Ok(Variant::String(TjsString::from(
                    inst.state.storage_name().to_string(),
                )))
            },
            Some(move |inst: &mut KagParserInst, value: &Variant| {
                set_cur_storage(engine, inst, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "curLabel",
        native_seam::property::<KagParserInst>(
            |inst: &KagParserInst| {
                Ok(Variant::String(TjsString::from(
                    inst.state.cur_label().to_string(),
                )))
            },
            Some(|_: &mut KagParserInst, _: &Variant| {
                Err(engine_error(
                    "KAGParser.curLabel: the member cannot be written",
                ))
            }),
            class_only,
        ),
    ));
    table.push((
        "macros",
        native_seam::property::<KagParserInst>(
            move |inst| macros(engine, inst),
            Some(|_: &mut KagParserInst, _: &Variant| {
                Err(engine_error(
                    "KAGParser.macros: the member cannot be written",
                ))
            }),
            class_only,
        ),
    ));
    table.push((
        "paramMacros",
        native_seam::property::<KagParserInst>(
            move |inst| param_macros(engine, inst),
            Some(move |inst: &mut KagParserInst, value: &Variant| {
                set_param_macros(engine, inst, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "macroParams",
        macro_params_property(engine, Rc::clone(&shared_map), "macroParams"),
    ));
    table.push((
        "mp",
        macro_params_property(engine, Rc::clone(&shared_map), "mp"),
    ));
    table.push(("finalize", native_seam::finalizer()));

    let ctor_engine = engine;
    let ctor_shared = Rc::clone(&shared_map);
    let class = NativeClass::new(
        "KAGParser",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, _arguments| {
            let instance = NativeInstance::new(class, "KAGParser", KagParserInst::new());
            let receiver: Rc<dyn Dispatch> = instance.clone();
            register_shared(&ctor_shared, &receiver, &instance)?;
            class.install_named_constructor(&receiver, |_arguments, instance| {
                reset_payload(instance.as_ref())
            })?;
            let owner = publish_owner(ctor_engine, &receiver)?;
            payload_cell::<KagParserInst>(instance.as_ref())?
                .borrow_mut()
                .owner = Some(owner);
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    *handle.borrow_mut() = Some(Rc::downgrade(&class));
    let base_shared = Rc::clone(&shared_map);
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, "KAGParser", KagParserInst::new());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        register_shared(&base_shared, receiver, &instance)?;
        class.install_named_constructor(receiver, |_arguments, instance| {
            reset_payload(instance.as_ref())
        })?;
        let owner = publish_owner(engine, receiver)?;
        payload_cell::<KagParserInst>(instance.as_ref())?
            .borrow_mut()
            .owner = Some(owner);
        Ok(Some(instance))
    });
    class
}

// ---------------------------------------------------------------------------
// registration
// ---------------------------------------------------------------------------

/// Register the `KAGParser` class through the Rust member-table seam.
///
/// The core startup pass calls this from [`crate::natives::register_all`]; no
/// plugin link is required.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    ctx.register_rust_class(kag_parser_class(engine.raw() as *mut c_void))
}

/// The `KAGParserEx.dll` / `KAGParser.dll` plugin entry.
///
/// `KAGParser` is a core native class, registered once at startup by
/// [`register`]. The DLLs register no TJS surface of their own, so linking them
/// succeeds without adding the class again.
pub fn register_plugin(_ctx: &mut CompatCtx) -> Result<(), CompatError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::tjs_value_truthy;
    use tjs::TjsValue;

    /// `tTJSVariant::operator bool` for a string is `AsInteger() != 0`, so
    /// `"0.5"` is false while `"true"` and `"12abc"` are true.
    #[test]
    fn truthy_strings_use_as_integer() {
        assert!(!tjs_value_truthy(&TjsValue::String("0.5".into())));
        assert!(!tjs_value_truthy(&TjsValue::String("false".into())));
        assert!(!tjs_value_truthy(&TjsValue::String("abc".into())));
        assert!(tjs_value_truthy(&TjsValue::String("true".into())));
        assert!(tjs_value_truthy(&TjsValue::String("12abc".into())));
    }
}
