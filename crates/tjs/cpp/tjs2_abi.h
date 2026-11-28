// C ABI boundary between Rust (krkr-rs) and the C++ TJS2 scripting VM.
// The C++ implementation lives in tjs2_abi.cpp; this header is mirrored
// manually in crates/tjs2-sys/src/lib.rs (the surface is small and stable,
// no bindgen needed).
#ifndef TJS2_ABI_H
#define TJS2_ABI_H

#include <stddef.h> /* size_t */
#include <stdint.h> /* uint16_t */

#ifdef __cplusplus
extern "C" {
#endif

typedef struct tjs2_engine tjs2_engine;

/* Log levels, keep in sync with the Rust mirror. */
#define TJS2_LOG_DEBUG 0
#define TJS2_LOG_INFO 1
#define TJS2_LOG_WARN 2
#define TJS2_LOG_ERROR 3

/* Console output / log callback. msg is UTF-8, valid only during the call. */
typedef void (*tjs2_log_cb)(int level, const char *msg, void *user);

/* Result value types. */
#define TJS2_VAL_VOID 0
#define TJS2_VAL_INTEGER 1
#define TJS2_VAL_REAL 2
#define TJS2_VAL_STRING 3
#define TJS2_VAL_OBJECT 4
#define TJS2_VAL_ARRAY 5
#define TJS2_VAL_RETAINED 6
#define TJS2_VAL_OCTET 7
/* TJS `null`: an object value with no object pointer (tvtObject with
 * Object == nullptr). Distinct from TJS2_VAL_VOID (no value) and from
 * TJS2_VAL_OBJECT with a zero handle (an object whose handle was not
 * marshaled). */
#define TJS2_VAL_NULL 8

typedef struct tjs2_value_id_t *tjs2_value_id;

typedef struct {
    int type;
    long long integer;
    double real;
    /* UTF-8 string; owned by the engine, valid until the next engine call.
     * TJS2_VAL_OCTET: raw binary data (may contain NUL); `array_count` is its
     * byte length. Also owned by the engine/caller for the duration of the
     * call, exactly like `string`. */
    const char *string;
    /* TJS2_VAL_ARRAY: `count` NUL-terminated UTF-8 strings (owned by the
     * caller, valid until the callback returns).
     * TJS2_VAL_OBJECT: the closure receiver (`objthis`, an opaque
     *   iTJSDispatch2*) of the object argument when it is a method/closure
     *   reference; 0 for a plain object. Retaining the value preserves the
     *   receiver so a later call runs with the correct `this`. */
    const char **array;
    /* TJS2_VAL_ARRAY: element count. TJS2_VAL_OCTET: byte length of
     * `string`. Unused (0) for objects. */
    int array_count;
    /* TJS2_VAL_RETAINED: a value retained via tjs2_retain_value.
     * TJS2_VAL_OBJECT: the raw iTJSDispatch2* of the object argument (an
     *   opaque pointer in this ABI; 0 when the object is not known).
     *   tjs2_retain_value retains exactly this object when it is set, and
     *   otherwise falls back to the engine's most recent object-valued
     *   result. */
    tjs2_value_id retained;
} tjs2_value;

/* Create / destroy a script engine instance. */
tjs2_engine *tjs2_create(void);

// Stream factories + data dir (see streams.cpp).
void tjs2_wire_stream_factories(void);
void tjs2_set_data_dir(const char *dir);

/*
 * Read a text stream and return its first `size` units (0 = all of them) as
 * a malloc'd NUL-terminated UTF-8 string.
 *
 * `path_utf8` names the member to read and `mode_utf8` the access mode; both
 * are NUL-terminated UTF-8, and `mode_utf8` may be NULL, which reads the
 * member as it is. `size` counts the characters the read returns: 0 reads
 * the whole stream, any other value reads at most that many characters and
 * stops at the end of the stream.
 *
 * On success the function returns 0 and stores the string in *out_utf8; the
 * caller owns that string and frees it with tjs2_free_string. On failure the
 * function returns non-zero and leaves *out_utf8 NULL; the reason is not
 * reported.
 */
int tjs2_read_text_stream_n(const char *path_utf8, const char *mode_utf8,
                             unsigned int size, char **out_utf8);

/*
 * Read a whole text stream and return its text as a malloc'd UTF-8 string.
 *
 * The same conventions as tjs2_read_text_stream_n without the size cap: the
 * whole stream is read, and the returned buffer belongs to the caller, who
 * releases it with tjs2_free_string.
 */
int tjs2_read_text_stream_all(const char *path_utf8, const char *mode_utf8,
                               char **out_utf8);

/*
 * Storage seam for the text/binary stream factories.
 *
 * The reference wires TJSCreate{Text,Binary}StreamFor{Read,Write} to the
 * storage layer (ScriptMgnIntf.cpp:464-469), so `Array.load` on
 * `archive.xp3>member` opens the archive member (StorageIntf.cpp:1131-1148).
 * The storage lives in the compatibility layer, not in this crate, so the
 * host installs one read callback here. The read factories call it first for
 * every name and fall back to the local filesystem when it reports
 * TJS2_STORAGE_READ_NOT_FOUND; a name neither source serves raises.
 *
 * `name`/`name_len` are UTF-8 (not NUL-terminated) and may carry the
 * `archive.xp3>member` form. On TJS2_STORAGE_READ_OK the callback stores a
 * malloc'd buffer in *out_data (freed by the stream layer with
 * tjs2_free_storage_bytes) and its byte length in *out_len. On
 * TJS2_STORAGE_READ_ERROR it may store a malloc'd UTF-8 message in
 * *out_error (freed with tjs2_free_string).
 */
#define TJS2_STORAGE_READ_OK 0
#define TJS2_STORAGE_READ_NOT_FOUND 1
#define TJS2_STORAGE_READ_ERROR 2

typedef int (*tjs2_storage_read_fn)(void *user, const char *name,
                                    size_t name_len,
                                    unsigned char **out_data, size_t *out_len,
                                    char **out_error);

/*
 * Install (or, with a NULL callback, clear) the storage read callback. One
 * process-wide registration; `user` is owned by the installer and must
 * outlive the registration.
 */
void tjs2_set_storage_read_callback(tjs2_storage_read_fn read, void *user);

/* Free a buffer a storage read callback returned. */
void tjs2_free_storage_bytes(void *data);

/*
 * Text decode seam for the text read factory.
 *
 * The stream layer owns the `FE FE` container and the byte-order-mark
 * branches of a text payload; the charset of a BOM-less payload is the
 * host's decision, because the host owns the detector. The host therefore
 * reads a BOM-less Shift-JIS member as Japanese instead of as mojibake.
 *
 * `data`/`len` are the raw payload (not NUL-terminated). On
 * TJS2_TEXT_DECODE_OK the callback stores a malloc'd buffer of UTF-16 code
 * units in *out_units (freed by the stream layer with
 * tjs2_free_storage_bytes) and the unit count in *out_len. On
 * TJS2_TEXT_DECODE_ERROR it may store a malloc'd UTF-8 message in *out_error
 * (freed with tjs2_free_string).
 */
#define TJS2_TEXT_DECODE_OK 0
#define TJS2_TEXT_DECODE_ERROR 1

typedef int (*tjs2_text_decode_fn)(void *user,
                                   const unsigned char *data, size_t len,
                                   unsigned short **out_units, size_t *out_len,
                                   char **out_error);

/*
 * Install (or, with a NULL callback, clear) the text decode callback. One
 * process-wide registration; `user` is owned by the installer and must
 * outlive the registration.
 */
void tjs2_set_text_decode_callback(tjs2_text_decode_fn decode, void *user);
void tjs2_destroy(tjs2_engine *e);

/* Set the console output / log callback (may be NULL). */
void tjs2_set_log_cb(tjs2_engine *e, tjs2_log_cb cb, void *user);

/*
 * Execute a TJS script (UTF-8). On success returns 0 and, if out_result is
 * non-NULL, fills it. On failure returns non-zero and, if out_error is
 * non-NULL, points it at a malloc'd UTF-8 message (free with
 * tjs2_free_string).
 *
 * `script` is a byte pointer and `script_len` its length; the pair is
 * passed to the VM as `ttstr` so the ABI neither rejects nor cuts an
 * interior NUL. The VM's text storage is NUL-terminated, so the VM itself
 * decides what an interior NUL means (it may cut the payload); that is the
 * VM's behaviour, not a pre-check here.
 *
 * `name` stays a NUL-terminated diagnostic label: the VM consumes it as a
 * `ttstr` as well, but a name is a C-string-shaped label and is not the
 * payload a script byte range is. `context` is the raw iTJSDispatch2* the
 * script runs with as `this` (the `context` argument of the reference
 * `TJS::tTJS::ExecScript`), or NULL for the global object. `lineofs` shifts
 * the reported line numbers (the reference `lineofs`).
 */
int tjs2_exec_script(tjs2_engine *e, const char *script, size_t script_len,
                     const char *name, void *context, int lineofs,
                     tjs2_value *out_result, char **out_error);

/* Evaluate a TJS expression (UTF-8). Same conventions as tjs2_exec_script. */
int tjs2_eval(tjs2_engine *e, const char *expression, size_t expression_len,
              const char *name, void *context, int lineofs,
              tjs2_value *out_result, char **out_error);

/*
 * Execute a TJS script whose source is UTF-16 code units (the reference
 * `tjs_char` array). Identical to tjs2_exec_script except the payload is not
 * a UTF-8 byte range, so an unpaired surrogate survives the boundary. The
 * script loader uses this because the reference text stream keeps the code
 * units (`reference/cpp/core/base/TextStream.cpp`). `script_len` counts code
 * units; `name` is UTF-8 like tjs2_exec_script.
 */
int tjs2_exec_script_wide(tjs2_engine *e, const uint16_t *script,
                          size_t script_len, const char *name, void *context,
                          int lineofs, tjs2_value *out_result,
                          char **out_error);

/* Evaluate a TJS expression from UTF-16 code units; same conventions. */
int tjs2_eval_wide(tjs2_engine *e, const uint16_t *expression,
                   size_t expression_len, const char *name, void *context,
                   int lineofs, tjs2_value *out_result, char **out_error);

/*
 * Replace the text of the registered TJS message named `name` (UTF-8) and
 * return 1, or return 0 when no message by that name is registered
 * (reference `TJS::TJSAssignMessage`).
 */
int tjs2_assign_message(const char *name, const char *message);

/*
 * Compile a UTF-8 script to a binary bytecode stream (reference
 * `tTJS::CompileScript` / `TVPCompileStorage`). `script`/`script_len` are
 * length-aware like tjs2_exec_script; `output_path` stays NUL-terminated
 * because it is a filesystem path handed to the OS. `output_path` names the
 * binary file to create; it is resolved by the wired binary-stream factory
 * (absolute paths, data-dir-relative names). `isresult`, `outputdebug` and
 * `isexpression` mirror the reference bool parameters; `name` and `lineofs`
 * label the script block for diagnostics.
 *
 * Returns 0 on success. On failure returns non-zero and, if out_error is
 * non-NULL, points it at a malloc'd UTF-8 message (free with
 * tjs2_free_string). The output file is written incrementally, so a failed
 * compile may leave a partial file (the caller controls the path).
 */
int tjs2_compile_script(tjs2_engine *e, const char *script, size_t script_len,
                        const char *output_path, int isresult,
                        int outputdebug, int isexpression, const char *name,
                        int lineofs, char **out_error);

/* The kind of a number the text-to-number rule answers. */
#define TJS2_NUMBER_INTEGER 0
#define TJS2_NUMBER_REAL 1

/*
 * Read the number at the start of `text`, a NUL-terminated UTF-16 string, with
 * the engine's text-to-number rule. Answers 1 and fills `kind`
 * (TJS2_NUMBER_INTEGER or TJS2_NUMBER_REAL), the value in `integer` or in
 * `real`, and `consumed` with the number of code units the number occupies;
 * the number's sign and the spaces after that sign are part of them. Answers 0,
 * and writes nothing, when the text does not begin with a number.
 */
int tjs2_number_parse(const uint16_t *text, int *kind, long long *integer,
                      double *real, size_t *consumed);

/* The outcome of the date text rule. */
#define TJS2_DATE_OK 0
#define TJS2_DATE_FORMAT 1
#define TJS2_DATE_TIMESTAMP 2

/*
 * Read a date from `text`, a NUL-terminated UTF-16 string, with the engine's
 * text-to-date rule. `system_offset` is the system zone's standard offset in
 * seconds east of UTC. Answers TJS2_DATE_OK with the epoch seconds written to
 * `seconds`; TJS2_DATE_FORMAT when the text is not a date the rule reads, and
 * TJS2_DATE_TIMESTAMP when the fields name no instant. The outputs are written
 * only on TJS2_DATE_OK.
 */
int tjs2_date_parse(const uint16_t *text, long long system_offset,
                    long long *seconds);

/*
 * The vendored TJS2 engine version as `major.minor.release` UTF-8 (reference
 * `TJSVersionMajor`/`TJSVersionMinor`/`TJSVersionRelease`, `tjs.cpp:44-46`).
 * The returned pointer is a static string; do not free it.
 */
const char *tjs2_tjs_version_string(void);

/*
 * The C++ translation unit's compile date/time (`__DATE__`/`__TIME__`) as
 * static strings, the counterpart of the reference's `TVPCompileDate` /
 * `TVPCompileTime` (`MsgIntf.cpp:136-137`). Do not free them.
 */
const char *tjs2_compile_date(void);
const char *tjs2_compile_time(void);

/*
 * Dump every live script block to the engine's console/log output
 * (reference `tTJS::Dump` / `TVPDumpScriptEngine`). Returns 0 on success;
 * on failure returns non-zero with a malloc'd message in *out_error.
 */
int tjs2_dump(tjs2_engine *e, char **out_error);

/*
 * Request a member-table rebuild for every live object. The rebuild is lazy:
 * an object rebuilds on its next property access. The frame body calls this
 * every 1500 ms. Returns nothing; the request only bumps the VM's rebuild
 * magic.
 */
void tjs2_do_rehash(void);

/*
 * Run the TJS2 garbage collector (reference `tTJS::DoGarbageCollection`).
 * This is the `clIdle` half of `System.doCompact`: the reference's compact
 * event hook calls it whenever the compact level reaches
 * `TVP_COMPACT_LEVEL_IDLE`. Returns 0 on success; on failure returns non-zero
 * and, if out_error is non-NULL, points it at a malloc'd UTF-8 message (free
 * with tjs2_free_string).
 */
int tjs2_do_gc(tjs2_engine *e, char **out_error);

/*
 * Class-name list of a retained object (reference `Scripts.getClassNames`):
 * loop `iTJSDispatch2::ClassInstanceInfo(TJS_CII_GET, n, value)` and build
 * a TJS Array of names, the last (most-derived) class first. `obj` is a
 * retained object id (see tjs2_retain_value / tjs2_retain_object).
 *
 * Returns 0 on success and, if out is non-NULL, fills it with a
 * TJS2_VAL_RETAINED id for the new Array (release it with
 * tjs2_release_value, or consume it through a native's return slot). On
 * failure returns non-zero with a malloc'd UTF-8 message in *out_error.
 */
int tjs2_get_class_names(tjs2_engine *e, tjs2_value_id obj, tjs2_value *out,
                         char **out_error);

/*
 * Add a class name to a retained object (`ClassInstanceInfo(TJS_CII_ADD)`).
 * `name_utf8` is a NUL-terminated UTF-8 class name. Returns 0 on success; on
 * failure returns non-zero with a malloc'd UTF-8 message in *out_error.
 */
int tjs2_add_class_name(tjs2_engine *e, tjs2_value_id obj,
                        const char *name_utf8, char **out_error);

/*
 * Enumerate the members of a retained object (reference
 * `Scripts.getObjectKeys` / `ScriptsAdd::_getKeys`): walk the object's
 * `iTJSDispatch2::EnumMembers` with `TJS_IGNOREPROP | TJS_ENUM_NO_VALUE`
 * (the flags the reference uses), skipping hidden members, and return the
 * names as a TJS Array of strings. Class objects are enumerated together
 * with their inherited / static members, so the result is the object's
 * whole observable member surface. `obj` is a retained object id (see
 * tjs2_retain_value / tjs2_retain_object).
 *
 * Returns 0 on success and, if out is non-NULL, fills it with a
 * TJS2_VAL_RETAINED id for the new Array (release it with
 * tjs2_release_value, or consume it through a native's return slot). On
 * failure returns non-zero with a malloc'd UTF-8 message in *out_error.
 */
int tjs2_enum_members(tjs2_engine *e, tjs2_value_id obj, tjs2_value *out,
                      char **out_error);

/*
 * Enable the "missing" member handler on a retained object (reference
 * `Scripts.setCallMissing`): `ClassInstanceInfo(TJS_CII_SET_MISSING, 0,
 * "missing")` so an unknown member routes to the object's `missing`
 * method. Returns 0 on success; on failure returns non-zero with a malloc'd
 * message in *out_error.
 */
int tjs2_set_call_missing(tjs2_engine *e, tjs2_value_id obj,
                          char **out_error);

/*
 * Resolve a retained object to the Rust payload pointer of an
 * instance-based native class — the C++ equivalent of the reference's
 * `objthis->NativeInstanceSupport(TJS_NIS_GETINSTANCE, classid, &native)`
 * lookup that TJS_GET_NATIVE_INSTANCE performs in method bodies, followed by
 * the payload the VM kept for that instance. It is exposed so Rust can map
 * "script object" -> "our native payload" without the script-visible `id` /
 * `nativeId` helper properties.
 *
 * `obj` is a retained object id (see tjs2_retain_value /
 * tjs2_retain_object). `class_name_utf8` is the UTF-8 name the class was
 * registered with via tjs2_register_native_class_instance — the class
 * *name*, not a numeric class id: numeric ids are allocated inside the VM
 * (TJSRegisterNativeClass) and are never exposed to Rust, while the name is
 * exactly what Rust supplies at registration.
 *
 * Returns the payload pointer on a hit, or NULL when there is none:
 *   - `e`, `obj` or `class_name_utf8` is NULL, `obj` is not a live
 *     retained id, or the retained value is not an object;
 *   - the object is TJS `null` (an object value with no object pointer);
 *   - `class_name_utf8` does not name a class registered with
 *     tjs2_register_native_class_instance on this engine (names of
 *     static-only or builtin classes resolve to NULL too — their objects
 *     carry no Rust payload, and their VM-native instances must not be
 *     mistaken for ours);
 *   - the object is not an instance of that class: a plain script object,
 *     an instance of another native class, or the class object itself
 *     (class objects have no native instance registered under their own
 *     class id);
 *   - the create callback produced no payload.
 *
 * An object whose native instance was invalidated is still a hit: the
 * reference NativeInstanceSupport keeps the instance registered until the
 * object is destructed (`tTJSCustomObject::Finalize` calls Invalidate, the
 * class ids stay until Destruct), so an argument lookup must keep
 * recognizing its class. NULL is therefore an ordinary, non-error outcome;
 * this entry point never raises a TJS error and never lets a C++ exception
 * cross the ABI.
 *
 * Ownership: the payload stays owned by the engine (allocated by the
 * tjs2_native_create_instance_fn callback, freed exactly once by
 * tjs2_native_destroy_instance_fn when the object dies); this call borrows
 * the pointer and never transfers ownership — callers must not free it.
 *
 * Validity: the pointer is valid only while the object stays alive (keep
 * the retained id live) and must not outlive tjs2_destroy. An `invalidate
 * obj;` still resolves, but the invalidate callback has already released the
 * resources the payload owns; callers must treat the payload's state as shut
 * down (a layer has no images, a window has no draw device). Direct
 * method/property dispatch is separate: it keeps rejecting a finalized
 * instance, so this lookup must not be used to run methods on such an
 * object.
 */
void *tjs2_get_native_instance(tjs2_engine *e, tjs2_value_id obj,
                               const char *class_name_utf8);

/* Free a string returned via out_error. */
void tjs2_free_string(char *s);

/*
 * Retained TJS values (function objects in particular), so Rust can hold a
 * script value across engine calls and invoke it later — the Timer native
 * needs this: timers fire from the host update loop and call their script
 * callback.
 *
 * A tjs2_value cannot carry an object handle, so an OBJECT-typed value is
 * resolved against the engine's most recent object-valued result (e.g. the
 * result of eval'ing the name of a script function). Retained ids are
 * engine-local; release them with tjs2_release_value before (or by)
 * tjs2_destroy. Release is idempotent.
 */


/* Retain a script value. Returns a per-engine id holding its own reference
 * (the retained value stays callable until released), or NULL on failure
 * (e.g. an OBJECT value when no object result is available to resolve
 * against). */
tjs2_value_id tjs2_retain_value(void *engine, const tjs2_value *v);

/* The id the engine's retained map already holds for the same value as
 * `id`, or NULL. Looks only; neither retains nor releases anything. */
tjs2_value_id tjs2_canonical_retained_id(void *engine, tjs2_value_id id);

/* Release a retained value. Idempotent: releasing an unknown or NULL id is
 * a safe no-op. */
void tjs2_release_value(void *engine, tjs2_value_id id);

/* Invalidate the retained object value (the reference `invalidate obj;`
 * statement): calls the object's `iTJSDispatch2::Invalidate` so its script
 * `finalize` runs. Returns 0 on success, non-zero on an unknown id or a
 * script exception. The retention is *not* released. */
int tjs2_invalidate_retained(void *engine, tjs2_value_id id);

/* The reason the last tjs2_invalidate_retained call failed: the failing
 * script's own message when the finalizer raised, a description of the
 * failure otherwise. NULL when the last call succeeded. The string is
 * malloc'd; free it with tjs2_free_string. */
char *tjs2_invalidate_error_message(void *engine);

/* Diagnostic: number of entries currently in the retained-value map (used by
 * the test suite to detect retention leaks). */
size_t tjs2_retained_count(void *engine);

/* Stack trace string for Scripts.getTraceString; malloc'd, free with
 * tjs2_free_string. */
char *tjs2_get_stack_trace_string(void *engine, int limit);

/* Retain a raw TJS object (see tjs2_abi.cpp). Returns a per-engine id or NULL. */
tjs2_value_id tjs2_retain_object(void *engine, void *obj);

/* Retain the engine's global object -- the object the `global` keyword
 * evaluates to (the VM's global dispatch). Returns a per-engine id or NULL.
 * A native that walks the script object graph reads it here instead of
 * compiling a script to evaluate the `global` keyword. */
tjs2_value_id tjs2_get_global(void *engine);

/* Duplicate an existing retained id into a fresh id (the original stays
 * live). Used to return a cached object without consuming the cache. */
tjs2_value_id tjs2_retain_retained_id(void *engine, tjs2_value_id id);

/*
 * Invoke the retained value's default member (FuncCall, no membername, no
 * objthis) with argc arguments. On success returns 0 and, if out is
 * non-NULL, fills it. On failure (unknown id, non-callable value, or a
 * script exception) returns non-zero and, if out_error is non-NULL, points
 * it at a malloc'd UTF-8 message (free with tjs2_free_string).
 */
int tjs2_call_value(void *engine, tjs2_value_id id, int argc,
                    const tjs2_value *argv, tjs2_value *out,
                    char **out_error);

/*
 * Like tjs2_call_value, but supplies a fallback receiver. The retained
 * value's own ObjThis wins when it is set; otherwise `objthis` is used, and
 * only when both are null does it fall back to the function object itself
 * (tTJSVariantClosure::FuncCall's preference). Script callbacks that pass an
 * anonymous function to a helper use the helper's calling context as the
 * fallback (reference `ScriptsAdd::foreach`, scriptsEx.cpp:690-693).
 */
int tjs2_call_value_with_objthis(void *engine, tjs2_value_id id, int argc,
                                 const tjs2_value *argv, void *objthis,
                                 tjs2_value *out, char **out_error);

/*
 * Like tjs2_call_value_with_objthis, but an object answer is retained for the
 * caller and crosses as TJS2_VAL_RETAINED (its `retained` slot owns the
 * release); `objthis` is a retained object id, or 0 for no fallback receiver.
 * A null answer stays TJS2_VAL_NULL, and a byte string stays TJS2_VAL_OCTET.
 */
int tjs2_call_value_with_objthis_retained(void *engine, tjs2_value_id id,
                                          int argc, const tjs2_value *argv,
                                          tjs2_value_id objthis,
                                          tjs2_value *out, char **out_error);

/*
 * Invoke a named member of a retained object value (FuncCall with the member
 * name), so naming a method is one call rather than a read of the member
 * followed by a call on the value the read answered. Member lookup goes
 * through the object's own class chain, so a subclass override runs instead of
 * the method it overrides.
 *
 * Returns 0 on success and, if out is non-NULL, fills it. On failure (an
 * unknown id, a value that is not an object, a member that is not there, or a
 * script exception) returns non-zero and, if out_error is non-NULL, points it
 * at a malloc'd UTF-8 message (free with tjs2_free_string).
 */
int tjs2_call_member(void *engine, tjs2_value_id id, const char *membername,
                     int argc, const tjs2_value *argv, tjs2_value *out,
                     char **out_error);

/*
 * Like tjs2_call_member, but an object answer is retained for the caller and
 * crosses as TJS2_VAL_RETAINED; `objthis` is a retained object id, or 0 for no
 * fallback receiver. The retained id in `objthis` is not consumed.
 */
int tjs2_call_member_retained(void *engine, tjs2_value_id id,
                              const char *membername, int argc,
                              const tjs2_value *argv, tjs2_value_id objthis,
                              tjs2_value *out, char **out_error);

/*
 * Construct a new object through a retained value's default member (CreateNew
 * with no member name, which is what `new C(...)` does on a class object)
 * with argc arguments. The object it answers crosses as a TJS2_VAL_OBJECT
 * value: retain it with tjs2_retain_value before the next engine call to keep
 * it alive across the call, because the value itself carries no handle.
 *
 * The arguments follow tjs2_call_value's convention, and a TJS2_VAL_RETAINED
 * argument is consumed. On failure (an unknown id, a value that is not a
 * class, or a script exception) returns non-zero and, if out_error is
 * non-NULL, points it at a malloc'd UTF-8 message.
 */
int tjs2_create_new(void *engine, tjs2_value_id id, int argc,
                    const tjs2_value *argv, tjs2_value *out,
                    char **out_error);

/*
 * Construct through a named member of a retained value, with a retained
 * receiver, and retain an object answer for the caller. `membername` is the
 * member to construct through, or NULL/empty for the value's default member.
 * `objthis` is a retained object id, or 0 for no fallback receiver. An object
 * answer crosses as TJS2_VAL_RETAINED.
 */
int tjs2_create_new_named(void *engine, tjs2_value_id id,
                          const char *membername, int argc,
                          const tjs2_value *argv, tjs2_value_id objthis,
                          tjs2_value *out, char **out_error);

/*
 * Read a named property from a retained object value (PropGet through the
 * object's class chain). Same conventions as tjs2_call_value: returns 0 on
 * success and fills out; on failure returns non-zero with a malloc'd UTF-8
 * message in out_error.
 *
 * `flags` is the TJS PropGet flag set: 0 reads the member and calls the
 * object's default member, TJS_IGNOREPROP (0x800) reads the member's own
 * value without calling it. The member walks of ScriptsAdd::_getKeys and
 * ScriptsAdd::foreach pass TJS_IGNOREPROP, so a member that is a TJS
 * `property` yields the property object and its getter never runs.
 */
int tjs2_prop_get(void *engine, tjs2_value_id id, const char *membername,
                  unsigned int flags, tjs2_value *out, char **out_error);

/*
 * Write a named property on a retained object value (PropSet through the
 * object's class chain).
 *
 * `flags` is the TJS PropSet flag set: TJS_MEMBERENSURE (0x200) creates a
 * missing member and invokes an existing native or script property setter,
 * which is the flag the VM's plain assignment passes; TJS_MEMBERMUSTEXIST
 * (0x400) refuses an absent member instead of creating it; TJS_HIDDENMEMBER
 * (0x1000) and TJS_STATICMEMBER (0x10000) set the flag of the member the
 * write creates; TJS_IGNOREPROP (0x800) writes the property object itself
 * instead of calling its setter.
 *
 * `value` is a tjs2_value produced by the Rust side (scalars/strings,
 * octets, null, or a TJS2_VAL_RETAINED id, which is consumed). Writing to an
 * invalid/invalidated object, a read-only property, or an unknown member is
 * reported as a catchable error. Same error convention as tjs2_prop_get:
 * returns 0 on success; on failure returns non-zero with a malloc'd UTF-8
 * message in out_error.
 */
int tjs2_prop_set(void *engine, tjs2_value_id id, const char *membername,
                  unsigned int flags, const tjs2_value *value,
                  char **out_error);

/*
 * Create a fresh TJS Array object and retain it for the caller.
 *
 * The object is the VM's own array class (the reference's
 * `TJSCreateArrayObject()`, reference/cpp/plugins/psbfile/PSBValue.cpp:186),
 * so a script sees the same object kind the reference's value conversion
 * builds. A host that turns a data tree into script objects needs that
 * constructor directly: reaching it through the script compiler would compile
 * and run one script per node.
 *
 * The returned id is a retained value the caller owns (release it with
 * tjs2_release_value). A null id is a failure; the reason is a malloc'd
 * UTF-8 message in out_error (the caller may pass a NULL out_error).
 */
tjs2_value_id tjs2_new_array(void *engine, char **out_error);

/*
 * Create a fresh TJS Dictionary object and retain it for the caller.
 *
 * The object is the VM's own dictionary class (the reference's
 * `TJSCreateDictionaryObject()`, reference/cpp/plugins/psbfile/PSBValue.cpp:212).
 * Same ownership and error conventions as tjs2_new_array.
 */
tjs2_value_id tjs2_new_dictionary(void *engine, char **out_error);

/*
 * Append a value to an Array object: the VM's `add` method, which is what
 * the reference's value conversion calls
 * (reference/cpp/plugins/psbfile/PSBValue.cpp:189, :215).
 *
 * `value` is a tjs2_value produced by the Rust side; a TJS2_VAL_RETAINED id
 * is consumed, like everywhere else in this ABI. The array must be a live
 * retained array object.
 *
 * Same error convention as tjs2_prop_set: returns 0 on success; on failure
 * returns non-zero with a malloc'd UTF-8 message in out_error.
 */
int tjs2_array_add(void *engine, tjs2_value_id id, const tjs2_value *value,
                   char **out_error);

/*
 * Delete a named property from a retained object value (reference
 * `iTJSDispatch2::DeleteMember`, tjsObject.h:472; the `tTJSCustomObject`
 * implementation is tjsObject.cpp:1537-1552 over `DeleteByName`,
 * tjsObject.cpp:759). `flag` is 0 and `objthis` is the dispatch object
 * itself — the same values the VM's own `delete` operator passes
 * (tjsInterCodeExec.cpp:1826) — so the member is removed from the object's
 * own table, not from a superclass.
 *
 * An absent member is the reference's `TJS_E_MEMBERNOTFOUND`
 * (tjsObject.cpp:1546), which the `delete` operator surfaces as the boolean
 * `false` rather than a thrown exception (tjsInterCodeExec.cpp:1829-1833);
 * this entry point reports it as a typed failure, the same way a member read
 * reports it. A retained id that is not a live object (null, released, or a
 * non-object value such as TJS `null`) is also a typed failure.
 *
 * Same error convention as tjs2_prop_get: returns 0 on success; on failure
 * returns non-zero with a malloc'd UTF-8 message in out_error.
 */
int tjs2_prop_delete(tjs2_engine *e, tjs2_value_id obj,
                     const char *membername_utf8, char **out_error);

/*
 * Write the **default member** of a retained object value (PropSet with a
 * NULL member name). A native `missing` handler uses this to supply the
 * value for an absent member: the VM passes a `tTJSSimpleGetSetProperty` as
 * the handler's third argument, and `CallGetMissing` reads that object's
 * default member back, so setting it is what lets an absent member be
 * *called* rather than merely read.
 *
 * Same value/error conventions as tjs2_prop_set.
 */
int tjs2_prop_set_default(void *engine, tjs2_value_id id,
                          const tjs2_value *value, char **out_error);

/*
 * Apply a compound assignment to a member of a retained object value
 * (Operation) in one call, so a property or a container sees the read and the
 * write as the single operation it is instead of observing both halves.
 *
 * `membername` names the member, or is NULL for the value's default member.
 * `op` carries one compound-assignment code, in its low five bits:
 *   0x0001 &=   0x0002 |=   0x0003 ^=   0x0004 -=
 *   0x0005 +=   0x0006 %=   0x0007 /=   0x0008 \=
 *   0x0009 *=   0x000a ||   0x000b &&   0x000c >>= (arithmetic)
 *   0x000d <<=  0x000e >>>= 0x000f ++      0x0010 --
 * `right` is the right-hand operand and is NULL only for 0x000f and 0x0010,
 * which take no operand; a TJS2_VAL_RETAINED operand is consumed. On success
 * the member's new value is written to out when it is non-NULL.
 *
 * Same error convention as tjs2_prop_get: returns 0 on success; on failure
 * returns non-zero with a malloc'd UTF-8 message in out_error.
 */
int tjs2_operation(void *engine, tjs2_value_id id, const char *membername,
                   unsigned int op, const tjs2_value *right, tjs2_value *out,
                   char **out_error);

/*
 * Whether a retained value belongs to a class (IsInstanceOf with no member
 * name). `class_name_utf8` names the class the question asks about, and `out`
 * receives 1 or 0.
 *
 * Returns 0 when the question was answered. An unknown id, a value that is
 * not an object, a null object and a raised error are failures rather than
 * answers: they return non-zero with a malloc'd UTF-8 message in out_error.
 */
int tjs2_is_instance_of(void *engine, tjs2_value_id id,
                        const char *class_name_utf8, int *out,
                        char **out_error);

/*
 * Whether a retained object value is still usable (IsValid with no member
 * name): `out` receives 1 for valid and 0 for invalid. An object that does
 * not implement the question counts as valid, which is the VM's own rule for
 * the boolean `isinvalid` operator.
 *
 * "Invalid" and "could not ask" are different answers. An unknown id, a
 * value that is not an object and a null object return non-zero with a
 * malloc'd UTF-8 message in out_error; only an object that answered returns
 * 0.
 */
int tjs2_is_valid(void *engine, tjs2_value_id id, int *out,
                  char **out_error);

/*
 * Write a value back into a by-reference argument of the native method call
 * currently executing on this engine (reference native methods do
 * `(*param[index]) = value`, e.g. `Window.getMouseVelocity`). `index` is the
 * zero-based argument position; only valid while a native method callback is
 * running, because the ABI snapshots the arguments into `tjs2_value` copies
 * and this is the only way to reach the caller's original variant slot.
 *
 * Returns 0 on success; on failure returns non-zero with a malloc'd UTF-8
 * message in out_error. Callers that do not need to report the failure can
 * pass a NULL out_error.
 */
int tjs2_set_arg(tjs2_engine *e, int index, const tjs2_value *value,
                 char **out_error);

/*
 * Whether the VM asked for the return value of the native method call
 * currently executing on `e`. Reference native methods receive a null
 * `result` pointer when the caller discards the value (e.g. a bare method
 * call statement); this exposes that to a Rust callback so expression-mode
 * evaluation can compile without requiring a result. Returns 1 when the
 * value is wanted, 0 when it is discarded. Only meaningful during a native
 * method callback.
 */
int tjs2_result_needed(tjs2_engine *e);

/*
 * Native class registration (static methods only for this milestone).
 *
 * The VM is single-threaded: register classes only from the thread that
 * owns the engine, and not from inside a native method callback.
 */

/* A native method implemented in Rust.
 *
 * Returns 0 on success and fills `out`. On error returns non-zero and, if
 * out_error is non-NULL, points it at a malloc'd UTF-8 message (free with
 * tjs2_free_string).
 *
 *   engine   opaque tjs2_engine* the method was registered on
 *   argc     number of arguments
 *   argv     argc tjs2_value entries, valid only during the call
 *   out      return slot, filled by the callback on success
 */
typedef int (*tjs2_native_method_fn)(void *engine, int argc,
                                     const tjs2_value *argv, tjs2_value *out,
                                     char **out_error);

typedef struct tjs2_native_method {
    const char *name;         /* UTF-8, method name on the class */
    tjs2_native_method_fn fn; /* Rust callback */
} tjs2_native_method;

/* A native function object implemented in Rust.
 *
 * A script value, not a class member: the VM calls it directly with no
 * member name. `construct` is 0 for a call and 1 for `new`; `objthis` is the
 * receiver the VM passed (NULL when the value itself is the receiver). The
 * callback follows the same result/error convention as
 * tjs2_native_method_fn.
 *
 *   engine     opaque tjs2_engine* the function was made on
 *   host       the opaque owner handle passed to tjs2_make_native_function
 *   construct  0 for a call, 1 for a construction
 *   objthis    the receiver, or NULL
 *   argc       number of arguments
 *   argv       argc tjs2_value entries, valid only during the call
 *   out        return slot, filled by the callback on success
 */
typedef int (*tjs2_native_function_fn)(void *engine, void *host,
                                       int construct, void *objthis, int argc,
                                       const tjs2_value *argv,
                                       tjs2_value *out, char **out_error);

/* Release the owner handle when the native function object is destroyed.
 * Called exactly once, from the engine thread. */
typedef void (*tjs2_native_function_release_fn)(void *host);

/*
 * Create a callable TJS value backed by a Rust callback and retain it.
 *
 * The value is a real native function object: the engine can hold it, call
 * it, pass it to another script, and construct through it when the Rust
 * object answers a construction. The owner handle is consumed by this call:
 * the value's destructor calls `release(host)` exactly once, including when
 * this entry fails. On success `out` is a TJS2_VAL_RETAINED value whose id
 * the caller owns (release it with tjs2_release_value).
 *
 * Returns 0 on success; non-zero on failure, with a malloc'd UTF-8 message
 * in *out_error when it is non-NULL.
 */
int tjs2_make_native_function(tjs2_engine *e, void *host,
                              tjs2_native_function_fn fn,
                              tjs2_native_function_release_fn release,
                              tjs2_value *out, char **out_error);

/*
 * Register a native class named `class_name` on the VM **global object** so
 * scripts can call ClassName.method(...). Methods are registered as static
 * members; `objthis` is not passed through (instance semantics are handled
 * by tjs2_register_native_class_instance below). The class and its members
 * are owned by the engine and released by tjs2_destroy.
 *
 * Returns 0 on success; non-zero on failure (invalid arguments, duplicate
 * class name, or an exception while registering).
 */
int tjs2_register_native_class(tjs2_engine *e, const char *class_name_utf8,
                               const tjs2_native_method *methods, int count);

/* Native property accessors, implemented in Rust.
 *
 * A get callback returns 0 on success and fills `out`; on error returns
 * non-zero and may point *out_error at a malloc'd UTF-8 message (free with
 * tjs2_free_string). A set callback receives the new value and follows the
 * same error convention (no return slot). */
typedef int (*tjs2_native_property_get_fn)(void *engine, tjs2_value *out,
                                           char **out_error);
typedef int (*tjs2_native_property_set_fn)(void *engine,
                                           const tjs2_value *value,
                                           char **out_error);

typedef struct tjs2_native_property {
    const char *name;               /* UTF-8, property name on the class */
    tjs2_native_property_get_fn get; /* may be NULL (write-only) */
    tjs2_native_property_set_fn set; /* may be NULL (read-only) */
} tjs2_native_property;

/*
 * Like tjs2_register_native_class, but also registers static, class-level
 * native properties. Scripts read and write them as plain members
 * (ClassName.prop / ClassName.prop = v) and may `delete ClassName.prop`.
 * A registered property without a getter reads as Void; without a setter,
 * writes raise an access-denied error. Same return conventions.
 */
int tjs2_register_native_class_ex(tjs2_engine *e, const char *class_name_utf8,
                                  const tjs2_native_method *methods, int count,
                                  const tjs2_native_property *properties,
                                  int prop_count);

/*
 * Instance-based native classes: `new ClassName(...)` creates an object
 * backed by a Rust-owned opaque instance.
 */

/* Create the Rust-side payload for a new instance of the class. Returns an
 * opaque pointer stored on the TJS object; must be non-NULL. */
typedef void *(*tjs2_native_create_instance_fn)(void *engine);

/* Free a payload created by tjs2_native_create_instance_fn, called exactly
 * once when the TJS object is destroyed. */
typedef void (*tjs2_native_destroy_instance_fn)(void *engine, void *instance);

/* Tear down a payload's native resources when the TJS object is invalidated
 * (reference `iTJSNativeInstance::Invalidate`, tjsNative.h:42). Optional;
 * may be NULL. The payload is still released by
 * tjs2_native_destroy_instance_fn when the object is destroyed, so the
 * callback must leave the payload valid for the later destructor (the
 * reference keeps the C++ instance alive until `Destruct`). */
typedef void (*tjs2_native_invalidate_instance_fn)(void *engine, void *instance);

/* An instance method implemented in Rust. Same conventions as
 * tjs2_native_method_fn, plus `instance`: the opaque payload created by
 * the create callback for the object the method was called on. */
typedef int (*tjs2_native_instance_method_fn)(void *engine, void *instance,
                                              int argc, const tjs2_value *argv,
                                              tjs2_value *out, char **out_error,
                                              void *objthis);

typedef struct tjs2_native_instance_method {
    const char *name;                  /* UTF-8, method name on the class */
    tjs2_native_instance_method_fn fn; /* Rust callback */
} tjs2_native_instance_method;

/* An instance property implemented in Rust. Same conventions as the
 * static property callbacks, plus `instance`: the payload of the object
 * the property was accessed on. get/set may be NULL (Void / read-only). */
typedef int (*tjs2_native_instance_property_get_fn)(void *engine, void *instance,
                                                    tjs2_value *out,
                                                    char **out_error,
                                                    void *objthis);
typedef int (*tjs2_native_instance_property_set_fn)(void *engine, void *instance,
                                                    const tjs2_value *value,
                                                    char **out_error,
                                                    void *objthis);

typedef struct tjs2_native_instance_property {
    const char *name; /* UTF-8, property name on the class */
    tjs2_native_instance_property_get_fn get; /* may be NULL */
    tjs2_native_instance_property_set_fn set; /* may be NULL */
} tjs2_native_instance_property;

/*
 * Register a native class whose instances carry a Rust-owned payload.
 * `create_instance` is called for every `new ClassName()`; the payload is
 * passed to each method call and released with `destroy_instance` when the
 * object is destroyed. Methods are registered as instance members (not
 * static): `objthis` resolves to the payload of the object the method was
 * invoked on. Calling an instance method on an object of a different native
 * class (or on the class itself) raises a TJS error.
 *
 * Same return conventions as tjs2_register_native_class.
 */
int tjs2_register_native_class_instance(
    tjs2_engine *e, const char *class_name_utf8,
    const tjs2_native_instance_method *methods, int count,
    const tjs2_native_instance_property *properties, int property_count,
    tjs2_native_create_instance_fn create_instance,
    tjs2_native_destroy_instance_fn destroy_instance,
    tjs2_native_invalidate_instance_fn invalidate_instance);

/*
 * Attach static (class-level) members to an already-registered native class
 * (reference `TJS_END_NATIVE_STATIC_METHOD_DECL` /
 * `TJS_END_NATIVE_STATIC_PROP_DECL_OUTER`). Instance-capable classes
 * registered with tjs2_register_native_class_instance put every member on
 * their instances; this adds the members the reference declares with
 * TJS_STATICMEMBER so they live on the class object and are not copied onto
 * instances (e.g. `Bitmap.loadHeader`, `MenuItem.textToKeycode`).
 *
 * `class_name_utf8` must name a class already registered on this engine.
 * Methods use the static callback signature (no instance/objthis). Returns 0
 * on success; non-zero on failure (unknown class, invalid arguments,
 * duplicate member, or an exception while registering).
 */
int tjs2_register_native_static_members(
    tjs2_engine *e, const char *class_name_utf8,
    const tjs2_native_method *methods, int count,
    const tjs2_native_property *properties, int prop_count);

/*
 * Attach instance members **without a native payload** to an already-existing
 * class, including a TJS2 builtin such as `Array` / `Dictionary` (reference
 * `NCB_ATTACH_CLASS` / `NCB_ATTACH_FUNCTION` in the plugin Binder). Unlike
 * tjs2_native_instance_method_fn, the callbacks receive no opaque `instance`
 * pointer: only `objthis`, the object the member was invoked on.
 *
 * A `Class` registered by tjs2_register_native_class[_instance] receives the
 * members as ordinary (non-static) instance members. Any other name is looked
 * up on the VM global object as a builtin class object (the same lookup
 * `NCB_ATTACH_CLASS` performs) and the members are PropSet onto it, so they
 * are reachable from every instance of that class. Properties work the same
 * way and use the objthis get/set callbacks.
 *
 * `class_name_utf8` must name a class already reachable on this engine.
 * Returns 0 on success; non-zero on failure (unknown class, invalid
 * arguments, a class member that could not be added, or an exception while
 * registering).
 */
typedef int (*tjs2_native_objthis_method_fn)(void *engine, void *objthis,
                                             int argc, const tjs2_value *argv,
                                             tjs2_value *out,
                                             char **out_error);
typedef struct tjs2_native_objthis_method {
    const char *name;                  /* UTF-8, method name on the class */
    tjs2_native_objthis_method_fn fn;  /* Rust callback */
} tjs2_native_objthis_method;

typedef int (*tjs2_native_objthis_property_get_fn)(void *engine, void *objthis,
                                                   tjs2_value *out,
                                                   char **out_error);
typedef int (*tjs2_native_objthis_property_set_fn)(void *engine, void *objthis,
                                                   const tjs2_value *value,
                                                   char **out_error);
typedef struct tjs2_native_objthis_property {
    const char *name; /* UTF-8, property name on the class */
    tjs2_native_objthis_property_get_fn get; /* may be NULL */
    tjs2_native_objthis_property_set_fn set; /* may be NULL */
} tjs2_native_objthis_property;

int tjs2_register_native_instance_members(
    tjs2_engine *e, const char *class_name_utf8,
    const tjs2_native_objthis_method *methods, int count,
    const tjs2_native_objthis_property *properties, int prop_count);

int tjs2_register_native_builtin_static_members(
    tjs2_engine *e, const char *class_name_utf8,
    const tjs2_native_objthis_method *methods, int count,
    const tjs2_native_objthis_property *properties, int prop_count);

/* Allocate with malloc; used to build error strings on the Rust side.
 * Pair with tjs2_free_string. */
void *tjs2_malloc(size_t size);

/* ------------------------------------------------------------------------ */
/* The value layer's measurement                                             */
/* ------------------------------------------------------------------------ */
/*
 * One entry per primitive of the Rust value layer and of the vendored tree it
 * replaces. Each entry times its primitive over a corpus it builds before the
 * timed region, answers the elapsed nanoseconds of `iterations` operations
 * (the table entries take the number of keys instead), and writes the
 * checksum that loop fed through `out_checksum`. The checksum is the only
 * thing that keeps the optimiser from deleting the work, and comparing the
 * two sides' checksums proves they did the same work.
 *
 * These entries exist for the measurement only (the ignored bench in
 * crates/tjs/src/vm/runtime/bench.rs); no engine path calls them.
 */

/* Times the concatenation of two texts. */
long long tjs2_bench_string_concat(long long iterations,
                                   unsigned long long *out_checksum);
/* Times the construction of a text from a literal. */
long long tjs2_bench_string_construct(long long iterations,
                                      unsigned long long *out_checksum);
/* Times the ordinal comparison of two texts out of the member-name corpus. */
long long tjs2_bench_string_compare(long long iterations,
                                    unsigned long long *out_checksum);
/* Times the member hash over the member-name corpus. */
long long tjs2_bench_string_hash(long long iterations,
                                 unsigned long long *out_checksum);
/* Times the escape rule over a text with control units and quotes. */
long long tjs2_bench_string_escape(long long iterations,
                                   unsigned long long *out_checksum);
/* Times the number-to-text rule over the format corpus. */
long long tjs2_bench_number_format(long long iterations,
                                   unsigned long long *out_checksum);
/* Times `count` insertions into an empty member table. */
long long tjs2_bench_table_insert(long long count,
                                  unsigned long long *out_checksum);
/* Times `count` lookups in a filled member table. */
long long tjs2_bench_table_find(long long count,
                                unsigned long long *out_checksum);
/* Times `count` removals from a filled member table. */
long long tjs2_bench_table_remove(long long count,
                                  unsigned long long *out_checksum);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* TJS2_ABI_H */
