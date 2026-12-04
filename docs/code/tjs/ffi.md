# The C++ the tree still needs — every FFI entry, its callers, and the order that deletes them

Source: `crates/tjs/src/lib.rs`, `crates/tjs/cpp/` · crate `tjs` · the L4 anchor

`crates/tjs/cpp/` is the last non-Rust code in the workspace, and the only
thing that needs a C++ compiler. It is **38 148 lines**:

| part | files | lines |
|---|---|---|
| `cpp/tjs2/` sources | 29 `.cpp` | 21 003 |
| `cpp/tjs2/` headers | 35 `.h` | 9 224 |
| `cpp/tjs2_abi.cpp` | 1 | 4 505 |
| `cpp/tjs2_abi.h` | 1 | 1 072 |
| `cpp/streams.cpp` | 1 | 1 556 |
| `cpp/tjs2_codegen.h` | 1 | 331 |
| `cpp/value_bench.cpp` | 1 | 379 |
| `cpp/hash_order_test.cpp` | 1 | 120 |

This page is the census that lets it go: every entry the Rust side reaches,
who calls it, what has to exist first, and the order in which the pieces can be
removed with the tree building and the gate green at every boundary. The
handle's own narrative is [`engine.md`](engine.md); this page is its appendix
of record.

`tjs2_abi.h` says it is "mirrored manually in `crates/tjs2-sys/src/lib.rs`".
That crate is not in the tree; the declarations live in `crates/tjs/src/lib.rs`
(and one in `crates/compat/src/native_util.rs`), and the two sides have drifted:
four exports nothing calls, two header declarations with no definition, one
production entry the header describes but `lib.rs` does not declare (§2.7).

---

## 0. The counts, and how they were taken

| quantity | number |
|---|---|
| `tjs2_*` declarations in `crates/tjs/src/lib.rs` | **66** |
| … of those, production | 53 |
| … of those, compiled only for unit tests (`#[cfg(test)] extern`) | 4 |
| … of those, compiled only for the ignored value bench | 9 |
| `tjs2_*` declarations elsewhere in `crates/` | 4 (1 production, 3 in integration tests) |
| **distinct names declared from Rust** | **70** (see §2.7) |
| production entries reaching C++ | **54** (53 + `tjs2_register_native_builtin_static_members`) |
| `tjs2_*` definitions in the four shim `.cpp` files | 88 |
| … defined and declared by nothing in Rust | 18 (all C++-internal, §2.7) |
| call sites, the five heaviest wrappers | 403 (`set_member` 132, `member` 101, `retain_object_arg` 80, `duplicate_retained` 45, `call_member` 45) |

The brief that opened this page said "67 entry points"; the tree said 71 in
`lib.rs` and 75 in the workspace when the census was taken, and the table above
is after step 1. The four extra names are
`tjs2_register_native_builtin_static_members` (`crates/compat/src/native_util.rs`,
its own `extern` block), and three stream helpers declared only by integration
tests (`tjs2_read_text_stream_n`, `tjs2_test_read_binary_stream_all`,
`tjs2_free_storage_bytes`).

**How a count was taken.** A call site is `.name(` in `crates/{compat,vm,app}/src`
outside the file's `#[cfg(test)] mod`, comments excluded; a handful were then
checked by hand because the Rust object model reuses the entry's name for a
`Dispatch` method (`is_instance_of`, `class_names`, `enum_members`,
`delete_member`, `is_valid`, `add_class_name`, `operation`, `create_new` — a
`grep` of those names counts trait dispatches, not engine calls, and §2 marks
the ones that really are engine calls). `README`-style totals ("compat 158")
are not used here: this page's numbers are per file and re-derivable with

```sh
grep -rn "\.member(" crates/compat/src | grep -v "which.member" | wc -l
```

**Line numbers.** The C++ tree is stable and cited as `file:line`. `lib.rs` is
under active edit, so the Rust side is cited by **name** — the wrapper method,
or the extern declaration, which is also the C symbol. That is the stable
handle.

**This is a snapshot, not a live report.** Which wrapper reaches which entry was
verified when the page was written; a step that lands changes it, and the
command above is how the new number is taken. A step's check is written to fail
when the page's claim stops being true — that is the point of the check.

---

## 1. Two directions across one boundary

The `tjs` crate and the vendored VM call each other, and only one direction
dies with `crates/tjs/cpp/`:

**Rust → C++ (dies with the tree).** The 54 entries in §2. A call goes
`compat` → `Tjs2Engine::method` → the symbol → `tjs2_engine` → `TJS::tTJS`.
The value crossing the boundary is `tjs2_value` (`tjs2_abi.h`), a 7-field POD
with one pointer per payload kind, marshalled by `value_to_variant` /
`variant_to_value` on the C++ side and `value_to_ffi` / `take_value` on the
Rust side.

**C++ → Rust (dies with the last C++ caller).** `crates/tjs/src/vm/mod.rs`
publishes, with `#[unsafe(no_mangle)]`, the front end the C++ calls:
`tjs2_script_compile`, `tjs2_script_block_image`, `tjs2_script_status`,
`tjs2_script_error_*`, `tjs2_script_pp_values`, `tjs2_script_free`,
`tjs2_number_parse`, `tjs2_date_parse`. `cpp/tjs2/tjsScriptBlock.cpp:593`
calls `tjs2_script_compile`, and the block it builds is an image of the Rust
code generator's output (`cpp/tjs2_codegen.h`). **The C++ no longer parses
TJS**; it is an executor over a Rust-built image, which is why the two
executors answer the same on 55/55 scripts (`script_diff`).

Consequence for the order: those reverse entries cannot be deleted before the
last `.cpp` that calls them, so they are the last step, not a free one.

---

## 2. The inventory

`wrapper` is the `Tjs2Engine` method (all `lib.rs`) that reaches the entry;
"callers" are production call sites in `crates/compat/src` unless another crate
is named; `rt` counts call sites inside the Rust runtime
(`crates/tjs/src/vm/`, outside its tests) — those are what make a step hard.

### 2.1 The engine lifecycle — 7 entries

| entry | C++ | wrapper | callers | what it does |
|---|---|---|---|---|
| `tjs2_create` | `tjs2_abi.cpp:2038` | `new` | 1 (`vm/src/host.rs`) | Builds the `tjs2_engine` holder (`:51`) around a new `TJS::tTJS`, installs the console adapter (`:1838`), calls `tjs2_wire_stream_factories` |
| `tjs2_destroy` | `:2063` | `Drop for Tjs2Engine` | 1 (every engine drop) | `Shutdown`, drains the retained map, clears `last_object`, releases the native class objects, then drains again for finalizers that re-retained (`:2088`) |
| `tjs2_set_log_cb` | `:2094` | `set_log_cb` | 2 (`vm/src/host.rs`) | Stores the callback and publishes the engine in the process-wide `g_log_engine` (`:135`) so spdlog records find it |
| `tjs2_set_data_dir_checked` | `:2251` | `set_data_dir` | 1 (`compat/src/host.rs`) | `g_data_dir` in `streams.cpp:77`, the base for relative save/load paths |
| `tjs2_set_storage_read_callback` | `streams.cpp:638` | free fn `tjs::set_storage_read_callback` | 3 (`binding.rs`: set, clear ×2) | The read hook the text/binary factories consult before the local filesystem, so `archive.xp3>member` resolves |
| `tjs2_set_text_decode_callback` | `streams.cpp:659` | free fn `tjs::set_text_decode_callback` | 3 (`binding.rs`) | The charset probe for a BOM-less text payload |
| `tjs2_result_needed` | `:1828` | `result_needed` | 2 (`scripts.rs`, `window_ex/scripts.rs`) | Reads the per-call flag the dispatcher saves and restores: whether the caller wants the return value (`:109`) |

### 2.2 The executor and its services — 9 entries

| entry | C++ | wrapper | callers | what it does |
|---|---|---|---|---|
| `tjs2_eval` | `:2235` (`eval_decoded` `:2193`) | `eval_with_context_result` | **8** production sites: `eval_retained` 7 + `eval_retained_with_context` 1 (5 blocked, 3 conditional); the other expression sites call the Rust entry; plus test/example callers | `tTJS::EvalExpression` → the C++ script cache → the C++ executor, which runs the image the Rust front end built |
| `tjs2_exec_script` | `:2164` (`exec_script_decoded` `:2109`) | `exec_script_cpp_with_context` (reached by `exec_script`, `exec_script_cpp` and `exec_script_retained_cpp_with_context`), `exec_script_discard_cpp` | **8** handling scripts plus 1 discard site in `src` (the natives that run text through the handle, e.g. `dirlist`, `json`, `save_struct`), plus test/oracle files on the `_cpp` names | The compiled VM's script entry |
| `tjs2_compile_script` | `:2290` | `compile_script` | 1 (`Scripts.compileStorage`, `natives/scripts.rs`) | `tTJS::CompileScript` → `tTJSScriptBlock::Compile` + `ExportByteCode`, writing a `TJS2100` container to a storage |
| `tjs2_dump` | `:2352` | `dump` | 1 (`Scripts.dump`) | `tTJS::Dump` → `tjsDisassemble.cpp` prints every live script block |
| `tjs2_do_gc` | `:2392` | `do_gc` | 2 (`System.doCompact` at level ≥ 5, and the idle `compact_poll`) | `tTJS::DoGarbageCollection` (variant-stack compact + string-heap compact) plus an ABI-side stack compact |
| `tjs2_tjs_version_string` | `:2277` | no Rust declaration | 0 | The C++ export is unreached; `Tjs2Engine::tjs_version_string` (`lib.rs:1749`) answers the crate's version text |
| `tjs2_compile_date` | `:2286` | no Rust declaration | 0 | The C++ export is unreached; `Tjs2Engine::compile_date_time` (`lib.rs:1758`) answers a fixed stamp |
| `tjs2_compile_time` | `:2288` | no Rust declaration | 0 | The C++ export is unreached; the stamp is in `lib.rs:41-56` |

Both executor entries are on the compiled VM in this base: `exec_script` and
the eight remaining eval sites run a C++ block. `Tjs2Engine::exec_script_rust`,
`exec_script_discard_rust` and `exec_script_retained_rust_with_context` reach
the Rust executor, as do `ScriptScope::evaluate` and `Scripts.execStorage`; the
differential tools and the oracle recorders drive the `_cpp` names.

Both `tTJS::ExecScript` and `tTJS::EvalExpression` route through
`tTJSScriptCache` (`tjsScriptCache.cpp:37`, `:75`), so **the C++ script cache
dies with the later of the two**, not with `tjs2_eval`.

**The admission test for an eval site is object identity, not class.** A site
whose result is handed to a native that writes through it needs the object that
native already holds, and a lookup on the Rust evaluator answers a value of the
same class without being that object. `scripts_ex` proved it: it resolves
`Scripts` by evaluating the name, registers the `pf*` constants through
`set_member` on the result, and once that lookup moved to the Rust evaluator the
five members were written where the parity extractor cannot see them -- coverage
fell to 99.5% while a script still read them correctly, which is exactly the
kind of change a class-resolution probe cannot catch. Every migrated site's
result was checked for this; the ones whose result a native holds stayed on the
compiled VM, and the table above records them.

### 2.3 The class-object entries — 11 entries

Reference anchors: `tTJSCustomObject::CreateNew`
(`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1667`), `NativeInstanceSupport`
(`:1940`), `ClassInstanceInfo` (`:1970`).

| entry | C++ | wrapper | callers | what it does |
|---|---|---|---|---|
| `tjs2_register_native_class_ex` | `:2884` | `register_native_class` | 1 (`ctx.rs`) | Builds the class object: a `tjs2_native_method_dispatch` per method and `tjs2_native_property_dispatch` per property (`:440`–`:1033`), set on the global's class member |
| `tjs2_register_native_class_instance` | `:2977` | `register_native_class_instance` | 1 (`ctx.rs`) | A `tTJSNativeInstance` subclass carrying a `tjs2_native_instance` payload, plus an auto `finalize` and the class id in `native_instance_class_ids` (`:74`) |
| `tjs2_register_native_static_members` | `:3087` | `register_native_static_members` | 1 (`ctx.rs`) | Attaches class-level members to an already-registered class |
| `tjs2_register_native_instance_members` | `:3139` | `register_native_instance_members` | 1 (`ctx.rs`) | objthis-only members on an existing class, including a builtin such as `Array`/`Dictionary` (the `save_struct` plugin's `toStructString` path) |
| `tjs2_register_native_builtin_static_members` | `:3240` | *(declared in `crates/compat/src/native_util.rs:341`)* | 1 (`native_util.rs`) | `TJS_STATICMEMBER` objthis members on a builtin class object — the only production entry declared outside `lib.rs` |
| `tjs2_get_native_instance` | `:2440` | `native_instance_payload` | **21** | `NativeInstanceSupport(TJS_NIS_GETINSTANCE)` then `GetNativePtrForLookup()` — the invalidated-but-alive lookup the `native-instance-lookup` gate guards |
| `tjs2_make_native_function` | `:2798` | `make_native_function` | 0 `compat`, **1 rt** (`bridge/mod.rs`) | Publishes a Rust callable as a TJS function object whose destructor runs `release(host)` exactly once; a retained `objthis` id gives the value its receiver |
| `tjs2_get_class_names` | `:2472` | `class_names` | 5 | A retained TJS `Array` of the object's class names |
| `tjs2_add_class_name` | `:2544` | `add_class_name` (private) | 0 `compat`, **2 rt** (`bridge/mod.rs`: an anchor's names, and a class added to a value) | Appends one class name to a TJS object |
| `tjs2_set_class_display` | `:2590` | `set_class_display` (private) | 0 `compat`, **1 rt** (`bridge/mod.rs`: an anchor's class display) | Names the class the object's text form carries, as an instance creation names the class of the object it built |
| `tjs2_set_object_type` | `:2633` | `set_object_type` (private) | 0 `compat`, **1 rt** (`bridge/mod.rs`: a published callable's type) | Sets the object's type text verbatim; an empty text clears the bracket |
| `tjs2_enum_members` | `:2676` | `enum_members` | 4 (`kag/mod.rs`), 1 rt (`bridge/mod.rs`, an ordered walk over a handle) | A retained TJS `Array` of the object's member names, read with the `TJS_IGNOREPROP` and `TJS_ENUM_NO_VALUE` flags |
| `tjs2_set_call_missing` | `:2746` | `set_call_missing` | 1 (`Scripts.setCallMissing`) | `ClassInstanceInfo(TJS_CII_SET_MISSING, "missing")` |

### 2.4 The retained-value entries — 24 entries, and the wall

The engine holder keeps `std::unordered_map<uintptr_t, tTJSVariant> retained`
(`:117`) plus `last_object` (`:86`), the slot a `tjs2_value` with no handle
resolves against. Together they are the **identity store for every object that
crosses between a script and a native**, which is why this group is last but
one.

| entry | C++ | wrapper | callers | what it does |
|---|---|---|---|---|
| `tjs2_retain_value` | `:3312` (via `retain_variant` `:1909`) | `retain_value`, `retain_value_detached`, `retain_null`, `retain_object_arg_raw` | **101** (`retain_object_arg` 80, `retain_value_detached` 19, `retain_null` 2) | Resolves a `tjs2_value` — an OBJECT against its per-argument handle or `last_object` — and stores a copy under a new id |
| `tjs2_retain_object` | `:3410` | `retain_object_detached` | 34 | The same for a raw `iTJSDispatch2*` |
| `tjs2_get_global` | `:3431` | `global_object` | 6 | `tTJS::GetGlobal` as a retained id |
| `tjs2_retain_retained_id` | `:3449` | `duplicate_retained` | **45** | A second id for a value already held, so a consuming call does not consume the caller's |
| `tjs2_canonical_retained_id` | `:3365` | `find_retained_id` (private) | 0 `compat`, 1 rt | The id the map already holds for the same value (identity by value, `tjs2_same_value` `:3242`) |
| `tjs2_release_value` | `:3475` | `release_value`, `release_retained` | 0 direct — every release goes through it (each `DetachedValue`/`ValueId` drop, engine teardown) | Erases the id; idempotent; a release can run a script `finalize` that re-enters |
| `tjs2_invalidate_retained` | `:3491` | `invalidate_retained` | 6 (`menu_item`, `sound` ×2, `visual/window` ×3) | Runs the script `finalize` and marks the object invalid, keeping the class id |
| `tjs2_invalidate_error_message` | `:3532` | `invalidate_retained` | 6 (same sites) | The finalizer's own message |
| `tjs2_retained_count` | `:3466` | `retained_count` | 0 prod; unit-test fns only | The map's size — a leak diagnostic |
| `tjs2_call_value` | `:3642` | no Rust declaration | **0** | Calls a retained value's default member |
| `tjs2_call_value_with_objthis` | `:3649` | `call_detached_with_objthis` | 13 (`call_detached` 12 + 1) | The same with a fallback receiver |
| `tjs2_call_value_with_objthis_retained` | `:3656` | `call_value_answer` (private) | 0 `compat`, 1 rt | The same, retaining an object answer |
| `tjs2_prop_get` | `:3898` | `member`, `member_ignore_prop`, `member_read` (`member_raw`) | **101** (`member` 95, `member_ignore_prop` 1, `member_read` 5) | `PropGet` through the class chain with a TJS flag set |
| `tjs2_prop_set` | `:3963` | `set_member`, `set_member_with_flags`, `set_member_octet` | **133** (`set_member` 132 + 1) | `PropSet` with a flag set (`TJS_MEMBERENSURE` and friends) |
| `tjs2_prop_delete` | `:4291` | `delete_member` | 7 | `DeleteMember`; an absent member is `TJS_E_MEMBERNOTFOUND` |
| `tjs2_is_instance_of` | `:4345` | `is_instance_of` | 0 `compat`, **2 rt** (`bridge/mod.rs` — the `"Property"` test and a handle's class question) | `IsInstanceOf` |
| `tjs2_is_valid` | `:4396` | `is_valid` | 1 (`native_util.rs`), 2 rt (`bridge/mod.rs`) | `IsValid`: whether an invalidated object is still usable |
| `tjs2_set_arg` | `:4439` | `set_arg` | 1 (`visual/window.rs`) | Writes the caller's own out-parameter slot through `param_stack` (`:100`) |
| `tjs2_call_member` | `:3763` (`_impl` `:3675`) | `call_member` | **45** | Member lookup through the class chain, then `FuncCall` |
| `tjs2_call_member_retained` | `:3770` | `call_member_answer` (private) | 0 `compat`, 1 rt | The same, retaining an object answer |
| `tjs2_create_new_named` | `:3879` | `create_new_answer` (private) | 0 `compat`, 1 rt | `CreateNew` through a named member with a retained receiver |
| `tjs2_new_array` | `:4140` | `new_array` | 5 | A fresh TJS `Array`, retained |
| `tjs2_new_dictionary` | `:4179` | `new_dictionary` | 1 (`natives/construct.rs`) | A fresh TJS `Dictionary`, retained |
| `tjs2_array_add` | `:4220` | `array_add`, `array_add_octet` | 9 | `Array.add` |

`tjs2_result_needed` and `tjs2_set_arg` stay on the C ABI: the live executor
dispatches a native through the compiled VM's frame, whose result flag and
out-parameter slots it reads. Both entries can go when that executor fills a
script-side call context with the flag and the argument slots before it
dispatches a native.

### 2.5 The string and octet helpers — 3 entries

| entry | C++ | wrapper | callers | what it does |
|---|---|---|---|---|
| `tjs2_free_string` | `:2791` | `take_error_string`, plus `tjs::tjs2_free_string` | every error path, 1 explicit (`scripts.rs`) | `free()` on a string the ABI allocated |
| `tjs2_malloc` | `:2794` | `alloc_error_string`, plus `tjs::tjs2_malloc` | 4 (`binding.rs`, for the storage read/decode buffers) | `malloc`, for strings and payloads the ABI frees |
| `tjs2_get_stack_trace_string` | `:3395` | *(raw symbol)* | 1 (`Scripts.getTraceString`) + 1 example | The C++ script block's call stack, formatted |

The **octet** payload is not an entry of its own: it rides `tjs2_value`'s
`string`/`array_count` pair, produced by `array_add_octet` and
`set_member_octet`, and read back by `Value::octet_bytes` (`lib.rs`). An empty
octet cannot cross (a null pointer with a zero length is "absent").

### 2.6 Test and measurement entries — 13

Compiled only for tests and the ignored bench; each dies with the test that names it.

| entry | C++ | used by |
|---|---|---|
| `tjs2_read_text_stream_all` | `streams.cpp:1405` | `lib.rs` stream tests, `crates/tjs/tests/save_struct_stream.rs`, `crates/compat/tests/misc_plugins.rs` |
| `tjs2_test_binary_write_access` | `streams.cpp:1442` | `lib.rs` stream tests |
| `tjs2_test_open_binary_stream` | `streams.cpp:1454` | `lib.rs` stream tests |
| `tjs2_test_hash_order_repair` | `hash_order_test.cpp:62` | `lib.rs` hash-order test |
| `tjs2_bench_string_{concat,construct,compare,hash,escape}` | `value_bench.cpp:153` | the ignored `vm::runtime::bench` |
| `tjs2_bench_number_format` | `value_bench.cpp` | same |
| `tjs2_bench_table_{insert,find,remove}` | `value_bench.cpp` | same |

`cpp/hash_order_test.cpp` and `cpp/value_bench.cpp` exist for these only: the
first is a diagnostic switched on with `KRKR_CHECK_HASH_ORDER`, the second is
the value layer's measurement shim. Both are `build.rs` sources, so both die
with their tests, not with the ABI.

### 2.7 What the shims define and Rust never declares — 22

`tjs2_abi.cpp` defines 73 `tjs2_*` functions, `streams.cpp` 5,
`value_bench.cpp` 9, `hash_order_test.cpp` 1. The 22 Rust never declares are
C++-internal helpers, two entries one shim function calls, and the entries the
Rust engine replaces from the crate:

| group | names | why no declaration |
|---|---|---|
| the native dispatch trampolines | `tjs2_dispatch_native_{method,function,property_get,property_set}`, `tjs2_dispatch_objthis_{method,property_get,property_set}`, `tjs2_dispatch_native_instance_{method,property_get,property_set}` | installed in the C++ vtables; Rust passes the fn tables, never the trampolines |
| shared helpers | `tjs2_call_value_impl`, `tjs2_call_member_impl`, `tjs2_create_new_impl`, `tjs2_same_value`, `tjs2_level_for`, `tjs2_noop_instance_method` | `static`, file-local |
| called from C++ only | `tjs2_set_data_dir` (by `tjs2_set_data_dir_checked`), `tjs2_wire_stream_factories` (by `tjs2_create`) | one caller each, inside the shim |
| replaced from Rust | `tjs2_call_value`, `tjs2_tjs_version_string`, `tjs2_compile_date`, `tjs2_compile_time` | the C++ definitions are unreached; `lib.rs` answers the version and the stamp from crate constants, and calls use the retained-value entries that remain declared |

`tjs2_number_parse` (`tjs2_abi.h:237`) and `tjs2_date_parse` (`:253`) have no
C++ definition because they are Rust entries (`crates/tjs/src/vm/mod.rs`) that
the C++ calls through `tjsNumberParse.h:40` and `tjsDate.cpp:30`.

---

## 3. What the Rust side already answers

| group | the Rust side today | proof | what is missing |
|---|---|---|---|
| value model | `vm/runtime/variant.rs::Variant` | `tests/value_layer.rs` over `value_layer.txt` (69 rows) | — |
| object model | `vm/runtime/object.rs::Dispatch`, `CustomObject` | `tests/object_members.rs`, `tests/engine_core.rs` | nothing script-side; the identity is still the C id |
| retained ids | `vm/runtime/retained.rs::{RetainedTable, RetainedId}` — slot + generation, `RetainError::Stale` on reuse | `tests/engine_core.rs` drives `EngineCore`'s full retained API | **not on the production path**: `runtime/engine.rs` runs through `bridge::CHandle`, whose retained ids are the compiled VM's while the identity it answers is Rust-owned (`vm/runtime/identity.rs`, one table per VM); `EngineCore`'s only callers are the `tjs` tests and two benches |
| compile | `vm::compile`, `vm::compile_expression_result` (`vm/mod.rs`) | `tests/vm_pipeline.rs`, `fixtures/corpus_digest.txt` (297 rows) | — |
| execute | `vm/runtime/engine.rs::{run, run_with_members_options, eval_with_members_options}` over `runtime/exec::build::Block` and `Machine` | `tests/rust_engine.rs`, `tests/interpreter_answers.rs`; production through `Scripts.execStorage`, `ScriptScope::evaluate` and `Tjs2Engine::exec_script_rust` | the handle's `exec_script` and eight eval sites take the C++ entries |
| bytecode **writer** | — | `tests/bytecode.rs` reads and checks the container; nothing writes it | the writer `Scripts.compileStorage` needs (§4 step 3) |
| disassembler | — | `dump` prints the C++ blocks | a Rust walk over the image (`exec/decode.rs` has the layout table) |
| cycle collector | — | — | `RetainedTable` is reference-counted only |
| rehash | `runtime/member.rs::MemberMap` refiles its members when it grows (`member.rs:486`) | `tests/rehash_growth.rs::growth_rebuilds_the_member_map` | `tjs2_do_rehash` and its wrapper are deleted; `Scripts.rehash` and `rehash_poll` no longer call the engine |
| class registry | `vm/runtime/natives/registry.rs::NativeRegistry` — a fixed table, private `Class` trait | `tests/native_classes.rs` | no registration entry by name with a fn table, and no payload slot on an instance |
| native instance payload | — | — | a Rust object slot the class dispatch reads |
| streams | `vm/runtime/stream.rs` (member rules over a `StreamHost`, the `FileStreams` host and its formats), `crates/compat/src/streams.rs` (the storage-backed store), `runtime/dictionary.rs::save_struct_text` | `tests/stream_members.rs` (37 rows), `tests/save_struct_stream.rs` | the Rust host writes files and the `FE FE <mode>` container with a `flate2`/`zlib-rs` payload; `cpp/streams.cpp` still serves the compiled VM's factories |
| message table | `vm/runtime/message.rs`, `exec/throw.rs` | `tests/message_table.rs`, `fixtures/raise_messages.txt`; `krkr-gate l4-parity` | — |

---

## 4. The order

The steps below are numbered in order. Each ends with the tree building, `krkr-gate gate` green and
`krkr-gate test` green — those two commands are the integrator's (§0.4 of
`AGENTS.md`); a worker ends its turn with the diff and the exact commands.
Each step's own check is what proves the step did what it claims, and each is
written to fail if the claim is wrong.

`nm` is the load-bearing tool for "the C++ function is really gone": after a
build, the archive holds every compiled symbol.

```sh
NM=$(find target/debug/build -name libtjs2_core.a | head -1)
nm --defined-only "$NM" | grep -c ' T tjs2_'      # the entry count, by step
```

### Step 0 — the baseline, before touching anything

Record the numbers a later step compares against:

```sh
grep -c 'fn tjs2_' crates/tjs/src/lib.rs                     # 66
grep -rn 'retain_object_arg(' crates/compat/src | wc -l      # 80
grep -rn '\.set_member(' crates/compat/src | wc -l           # 132
uv run --project scripts krkr-gate surface-lock              # 74 classes / 2 543 members
cargo run -p compat --example script_diff -- --base-dir "$KRKR_TEST_GAME"   # 55/55
```

`script_diff` is the only audit that runs both executors over a whole game; it
is the measurement every later step must leave at 55/55 until the comparison
side is deleted on purpose (step 7). It is not a gate — it needs a game — so
its line goes in the change description, not in a test.

### Step 1 — the entries nothing calls — **landed**

What was removed, and the caller that was not there:

| removed | had a caller? |
|---|---|
| `tjs2_create_new`, `create_new` | no — the runtime constructs through `tjs2_create_new_named` (`create_new_answer`) |
| `tjs2_operation`, `operation`, the 16 `TJS_OP_*` codes | no — `CHandle::operation` answers `Ok(false)` and the executor does the read-modify-write |
| `tjs2_exec_script_wide`, `exec_script_wide_cpp_with_context`, `exec_script_retained_wide_cpp_with_context` | no — and no C++ caller either: the engine's own script path is `exec_script_decoded`, shared with the UTF-8 entry |
| `tjs2_eval_wide`, `eval_wide_with_context`, `eval_retained_wide_with_context` | the same |
| `tjs2_assign_message`, `tjs2_assign_message_checked` | no — `System.assignMessage` goes to `vm::runtime::message::assign`; `_checked`'s only caller was `tjs2_assign_message`, deleted with it |
| `tjs2_find_retained_id` | no — superseded by `tjs2_canonical_retained_id` |
| `tjs2_register_native_class` | no — `_ex` is the only form the builders call |
| `tjs2_do_rehash`, `Tjs2Engine::do_rehash` | no — `MemberMap::grow` (`runtime/member.rs:486`) refiles its members, and `growth_rebuilds_the_member_map` pins the order; `Scripts.rehash` and `rehash_poll` no longer call the engine |
| `tjs2_call_value`, `Tjs2Engine::call_value` | no production caller — the retained calls use `call_detached`; the C++ definition is unreached |

**Check** — the numbers §0 now carries:

```sh
grep -c 'fn tjs2_' crates/tjs/src/lib.rs                 # 66
grep -rnE 'tjs2_operation\b|tjs2_assign_message|tjs2_find_retained_id|tjs2_do_rehash' \
    crates --include='*.rs' --include='*.cpp' --include='*.h' | wc -l   # 1 (the C++ definition)
cargo build && cargo test -p tjs --lib && cargo test -p compat --lib
uv run --project scripts krkr-gate gate
```

### Step 2 — the executor entries run the Rust executor

**Dies.** `tjs2_exec_script` (`:2164`) and `tjs2_eval` (`:2249`), with
`exec_script_decoded` (`:2109`), `eval_decoded` (`:2193`) and the `last_object`
writes only an eval result made (`:2196`, `:1267`).

**First.** Both Rust entries exist and are reachable from the handle:
`runtime::engine::run_with_members_options` (behind
`exec_script_rust_with_context`) and `eval_with_members_options` (behind
`ScriptScope::evaluate`, `crates/compat/src/script.rs`). The 8 script sites and
the 28 expression sites in the table below are what still take the C++ entries:
20 sites have moved, 3 are conditional, and 5 are blocked by the value they
keep.

**The 28 expression sites, by result use.** `eval_wide` has no call site left,
and `eval_retained_cached` has no production caller. A site is safe only when
the result is a scalar or an engine object the retained bridge can duplicate;
a Rust-owned object or function the caller keeps stays on the compiled VM.

| site | snippet | result and use | verdict |
|---|---|---|---|
| `crates/compat/src/natives/plugins/fstat/mod.rs:284` | `new Date()` | A **Rust** `Date`: the executor's registry publishes `Date` ahead of the engine (`vm/runtime/natives/registry.rs:97`), and `DateClass::construct` returns a Rust `DateObject`. `setTime` goes through `call_member`, then the object is stored as `mtime`/`ctime`/`atime` in the dictionary the member returns. | **BLOCKED** — Rust `Date`; stays on C++ until step 6. |
| `crates/compat/src/natives/plugins/xp3_filter/mod.rs:192` | `BUFFER_XOR_HELPER` function literal | A Rust function; its `DetachedValue` is cached in `Xp3FilterState.buffer_xor` and attached to every marshalled buffer. | **BLOCKED** — Rust function cached across calls; stays on C++. |
| `crates/compat/src/natives/plugins/scripts_ex/mod.rs:337` | `STRICT_EQ_SRC` / `MEMBER_TYPE_SRC` function literals | A Rust function; its retained id is cached in `ScriptsExState.helpers` and reused by every `equalStruct`/`member_exists` call. | **BLOCKED** — Rust helper functions cached across calls; stays on C++. |
| `crates/compat/src/natives/plugins/scripts_ex/mod.rs:840` | `(const)[<storage text>]` | A Rust const array/dictionary (`exec/build.rs:721`, `:729`); element `0` is retained through `member` + `retain_value_detached` and returned. Scalar contents are safe; an object or function element is the bridge's anchor. | **BLOCKED** (object answers) — stays on C++. |
| `crates/compat/src/natives/visual/draw_device.rs:306` | class name (`BasicDrawDevice`, …) | Engine class object; attached under the target class and dropped. | **DONE** — `ScriptScope::evaluate` (`eval_with_members_options` + `retained_value_with_members`); class resolution compared against the C++ entry (`BasicDrawDevice`/`PassThroughDrawDevice` both `SAME`). |
| `crates/compat/src/natives/visual/font.rs:957` | `new Rect()` | Engine `Rect`; fields set and the id emitted. | **DONE** — `ScriptScope::evaluate`; `new Rect()` reports class `Rect` on both entries. |
| `crates/compat/src/natives/plugins/json/mod.rs:1093` | `NULL_HELPER_NAME` | Engine function from the C++ `exec_script` install; cached in `JsonState.null_helper`. Safe only while `exec_script` stays C++. | **CONDITIONAL** (C++-owned) — not migrated while `exec_script` stays C++. |
| `crates/compat/src/natives/kag/mod.rs:189` | `(function(v){ return '' + v; })` | Rust function literal; a local helper called through `call_detached` and dropped. | **DONE** — `ScriptScope::evaluate` (`eval_with_members_options` + `retained_value_with_members`); the helper is dropped after the call. |
| `crates/compat/src/natives/kag/mod.rs:535` | `(function(d,k){ … })` / `(function(d,k,i){ … })` | Rust function literals; local helpers used inside one `paramMacros` read. | **DONE** — `ScriptScope::evaluate`; both local helpers are dropped after one `paramMacros` read. |
| `crates/compat/src/natives/plugins/layer_ex/draw.rs:2221` | `new Bitmap(w, h)` | Engine `Bitmap`; `native_instance_id` resolves it, then the id is emitted. | **DONE** — `ScriptScope::evaluate`; `new Bitmap(w, h)` reports class `Bitmap` on both entries. |
| `crates/compat/src/natives/plugins/layer_ex/gdiplus.rs:243` | nested class name | Engine class object; attached under `GdiPlus` and dropped. | **DONE** — `ScriptScope::evaluate`; the nested class object resolves `SAME` on both entries. |
| `crates/compat/src/natives/plugins/layer_ex/gdiplus.rs:283` | `GdiPlus` | Engine `GdiPlus` class object; registration handle, dropped. | **DONE** — `ScriptScope::evaluate`; `GdiPlus` resolves `SAME` on both entries. |
| `crates/compat/src/natives/plugins/layer_ex/mod.rs:260` | generic `eval_object` | Engine `GdiPlus.PointF`/`RectF`/`Image` from `new`; passed to the native draw calls. | **DONE** — `ScriptScope::evaluate`; `new GdiPlus.PointF`/`RectF`/`Image` report classes `PointF`/`RectF`/`Image` on both entries. |
| `crates/compat/src/natives/visual/layer/mod.rs:3765` | `new Font()` | Engine `Font`; cached in `LayerInst.font_object`. | **DONE** — `ScriptScope::evaluate`; `new Font()` reports class `Font` on both entries. |
| `crates/compat/src/natives/visual/layer/util.rs:454` | `new Rect()` | Engine `Rect`; fields set and the id emitted. | **DONE** — `ScriptScope::evaluate`; `new Rect()` reports class `Rect` on both entries. |
| `crates/compat/src/natives/plugins/motion_player/helpers.rs:664` | generic `eval_object` | Engine `EmotePlayer`/`Motion.LayerGetter`/`Motion.ResourceManager`; native class instances. | **DONE** — `ScriptScope::evaluate`; `new Motion.LayerGetter()`/`ResourceManager`/`EmotePlayer` report the same native classes on both entries. |
| `crates/compat/src/natives/plugins/motion_player/mod.rs:258` | `typeof global.<name>` | String scalar. | **DONE** — `ScriptScope::evaluate`; a missing `Motion.<member>` answers `"undefined"` on both entries, so the registration attaches the class; `resource_manager_allocates_and_releases_layer_ids` covers the plugin. |
| `crates/compat/src/natives/plugins/motion_player/mod.rs:272` | `typeof global.<object>.<member>` | String scalar. | **DONE** — `ScriptScope::evaluate`; the same class-member absence now answers `"undefined"` on both entries, and the existence test no longer reports the global class as a `Motion` member. |
| `crates/compat/src/natives/plugins/motion_player/mod.rs:291` | internal class name | Engine class object; attached under `Motion` and dropped. | **DONE** — `ScriptScope::evaluate`; the internal class object resolves `SAME` on both entries. |
| `crates/compat/src/natives/plugins/motion_player/mod.rs:363` | `Motion` | Engine `Motion` class object; registration handle, dropped. | **DONE** — `ScriptScope::evaluate`; `Motion` resolves `SAME` on both entries. |
| `crates/compat/src/natives/plugins/save_struct/mod.rs:547` | `NAMESPACE_NAME` | Engine dictionary from the C++ `exec_script` install; cached in `SaveStructState.namespace`. Safe only while `exec_script` stays C++. | **CONDITIONAL** (C++-owned) — not migrated while `exec_script` stays C++. |
| `crates/compat/src/natives/plugins/save_struct/scripts_member.rs:882` | `NAMESPACE_NAME` | Engine dictionary from the C++ `exec_script` install; cached in `ScriptsState.namespace`. Safe only while `exec_script` stays C++. | **CONDITIONAL** (C++-owned) — not migrated while `exec_script` stays C++. |
| `crates/compat/src/natives/plugins/scripts_ex/mod.rs:1487` | `Scripts` | Engine `Scripts` class object; the `pf*` constants are written onto it with `set_member` after the lookup. | **BLOCKED** — the class object is resolved and written through `tjs2_eval`. |
| `crates/compat/src/natives/tree_owner.rs:230` | `new Bitmap(0, 0)` (generic helper) | Engine `Bitmap`; cached in `TreeOwnerInst.bitmap`. | **DONE** — `ScriptScope::evaluate`; `new Bitmap(0, 0)` reports class `Bitmap` on both entries. |
| `crates/compat/src/natives/plugins/win32_dialog/mod.rs:190` | `System` | Engine `System` class object; `call_member("inform")`. | **DONE** — `ScriptScope::evaluate`; `System` resolves `SAME` on both entries. |
| `crates/compat/src/natives/plugins/window_ex/system.rs:75` | `System.metrics` | Engine dictionary/member; read and written in place. | **DONE** — `ScriptScope::evaluate`; the absent member raises on both entries and the present dictionary is read in place. |
| `crates/compat/src/natives/plugins/window_ex/system.rs:82` | `System` | Engine `System` class object; `metrics` dictionary attached. | **DONE** — `ScriptScope::evaluate`; `System` resolves `SAME` on both entries. |
| `crates/compat/src/natives/plugins/window_ex/window.rs:865` | `Window` | Engine `Window` class object; `_Notifications` attached. | **DONE** — `ScriptScope::evaluate`; `Window` resolves `SAME` on both entries. |

**On the Rust entry.** The 20 migrated sites are: `kag` 2, `visual/draw_device`
1, `layer_ex` 4, `motion_player` 5, `tree_owner` 1, `win32_dialog` 1,
`window_ex` 3, `visual/font` 1 and `visual/layer` 2. The three conditional
helpers and the five blocked sites stay on the C++ entry.

The `json` and `save_struct` rows are safe only while `exec_script` stays on
the compiled VM; a change that flips both executor entries adds those stored
helpers to the blocked set with the five above.

`crates/tjs/src/vm/runtime/member.rs:789` is inside `#[cfg(test)]`; the
`.eval(` calls in `fstat`, `sound`, `layer_ex/movie`, `text_render` and
`motion_player/player` are test code, and `eval_retained_cached` has only
`tests/cached_expression.rs`. None is a production site.

**Conclusion.** Step 2 moved **20** of the 28 sites in the table. Each calls
`ScriptScope::evaluate`, which is
`runtime::engine::eval_with_members_options` plus
`runtime::engine::retained_value_with_members` for the answer. The three that
did not move are the **conditional** C++-owned helpers (`json`,
`save_struct` ×2). The five **blocked** sites stay on the compiled VM until the
value they keep has a Rust identity. The eight production sites still on
`tjs2_eval` are therefore 7 `eval_retained` (4 blocked + 3 conditional) and 1
`eval_retained_with_context` (blocked).

Two consequences to decide in the same change:

* `eval_retained_cached` (`tests/cached_expression.rs`) is the only caller of
  the C++ script cache by name. With `tjs2_eval` gone, `tests/cached_expression.rs`
  is deleted; the cache's block reuse is a C++ property, and the Rust
  `EngineCore` keeps its own blocks.
* The 16 `*_oracle.rs` examples record their fixtures through `.eval(`. They
  record from the compiled VM while the handle's eval entry stays on it, so a
  re-recording now is still an independent reference measurement.

**Check.**

```sh
grep -c 'tjs2_eval\b' crates/tjs/src/lib.rs        # 1 (the extern declaration) — 0 only after step 6
grep -rn 'eval_retained(' crates/compat/src | wc -l # 7, all on the C++ entry (4 blocked + 3 conditional)
grep -rn 'eval_retained_with_context(' crates/compat/src | wc -l # 1, blocked
nm --defined-only "$NM" | grep ' T tjs2_eval$'      # no output only after step 6
uv run --project scripts krkr-gate gate
uv run --project scripts krkr-gate test
cargo run -p compat --example script_diff -- --base-dir "$KRKR_TEST_GAME"   # 55/55
```

### Step 3 — the services

Six entries in four independent sub-steps; they share a step because none of
them blocks another.

**A. `dump`** (`:2352`, `Scripts.dump`). **First:** a Rust disassembler over the
image the front end produced — `tests/bytecode.rs` already walks every
instruction with `exec/decode.rs`'s layout table, so the walk exists in a test
and has to move into the library. **Dies:** `tjsDisassemble.cpp`.

**B. `compile_script`** (`:2290`, `Scripts.compileStorage`). **First:** a
bytecode **writer**. There is none: `tests/bytecode.rs` parses the container and
`fixtures/bytecode.txt` is the only specification this tree owns, with the
reference's loader (`reference/krkr2/cpp/core/tjs2/tjsByteCodeLoader.cpp:387`)
as the other. `tjs2_compile_script` must become
`vm::codegen::Image → TJS2100` bytes, and `Scripts.compileStorage` must not
become a silent no-op. **Dies:** `tjsScriptBlock::Compile`/`ExportByteCode`
(`tjsScriptBlock.cpp:594`, `:537`), `tjsBinarySerializer.cpp` if the export
shares it.

**C. `do_gc`** (`:2392`). **First:** a decision. `RetainedTable` is refcounted
and has no cycle collector; `System.doCompact`'s idle half is a call that must
not fail. Either a Rust collector lands or the call becomes a documented no-op
that answers the same value. **Dies:** `DoGarbageCollection`
(`reference/krkr2/cpp/core/tjs2/tjs.cpp:495`) and the ABI-side stack compact.

**D. `tjs_version_string`, `compile_date`, `compile_time`** (`:2277`–`:2288`,
`System.getAboutString`). The Rust engine answers a fixed version and stamp
(`lib.rs:41-56`); the C++ exports have no Rust declaration and go with the ABI.

The member map needs no rehash entry: `MemberMap::grow` (`runtime/member.rs:486`)
refiles its members on insertion, and `growth_rebuilds_the_member_map`
(`crates/tjs/tests/rehash_growth.rs:16`) pins the enumeration order across it.
`Scripts.rehash` and `rehash_poll` answer without calling the engine.

**Check.** Per sub-step: the entry's grep count is 0, the named `.cpp` is
gone from `build.rs`'s `TJS_SOURCES`, `System.getAboutString` / `Scripts.dump` /
`System.doCompact` still answer, plus gate and tests. `tests/bytecode.rs` and
`fixtures/bytecode.txt` are the writer's proof and must stay green.

### Step 4 — the streams

**Dies.** `cpp/streams.cpp` (1 556 lines) entirely: the factories, the `FE FE`
container, the cipher modes, the case-insensitive path resolution, and the
read/decode hooks. Plus the three stream entries of §2.1
(`set_data_dir_checked` and the two callbacks), and the five stream entries of
§2.6 (three in `lib.rs`, two declared only by the integration tests).

**On the Rust side.** `runtime/stream.rs` holds the member rules and
`compat/src/streams.rs` is the installed host: it resolves names through the
attached storage, writes files through the file system, and emits the
`FE FE 02` container over `flate2`/`zlib-rs` — already a workspace dependency,
so no C zlib stays. The save path is script-driven (`save_struct` installs a
serializer through a script entry and keeps its namespace retained on the
global), so deleting the C++ factories has to keep that serializer working.

**Check.**

```sh
ls crates/tjs/cpp/streams.cpp          # gone
grep -c 'tjs2_set_storage_read_callback\|tjs2_set_text_decode_callback' \
    crates/tjs/src/lib.rs              # 0
cargo test -p tjs --test save_struct_stream --test stream_members
cargo test -p compat --test streams --test save_struct
uv run --project scripts krkr-gate gate
```

### Step 5 — the class objects

**Dies.** The native-dispatch block of `tjs2_abi.cpp` (`:440`–`:1660`), the
five registration entries, `tjs2_get_native_instance`, `tjs2_make_native_function`
and `tjs2_set_call_missing`, plus the `NativeInstanceSupport` /
`ClassInstanceInfo` halves of `tjsObject.cpp` and all of `tjsNative.cpp`.

**First.** `NativeRegistry` needs a registration entry by name with a fn table
(it has a fixed table and a private `Class` trait today), a class instance needs
a Rust payload slot, and a Rust callable needs a value shape that survives a
script call without an engine fn object.

**The gate changes in this step.** `native-instance-lookup`
(`scripts/krkr_gates/checks/native_instance_lookup.py`) targets
`crates/tjs/cpp/tjs2_abi.cpp` by path; it is deleted in the same change as the
file it guards, together with its entry in `GATE_SEQUENCE`
(`scripts/krkr_gates/cli.py`), the two tables that mirror the sequence
(`docs/rules/gates.md` §1, `docs/rules/code_styles.md` §10) and the prose in
`scripts/README.md` — `krkr-gate doc-lists` fails if they drift. The
`GetNativePtr` vs `GetNativePtrForLookup` distinction the check enforces must
land in the Rust dispatch first: an argument lookup has to recognize a
finalized instance while a call must refuse it.

**Check.**

```sh
grep -c 'tjs2_register_native\|tjs2_get_native_instance\|tjs2_make_native_function' \
    crates/tjs/src/lib.rs                          # 0
uv run --project scripts krkr-gate surface-lock --no-regen   # byte-identical: 74 classes, 2 543 members
uv run --project scripts krkr-gate doc-lists --self-test
cargo test -p compat --test layer_behaviour --test extend_dispatch
cargo test -p tjs --test native_instance_lookup
uv run --project scripts krkr-gate gate
uv run --project scripts krkr-gate test
```

The surface lock is the review here: a class that registers from the Rust side
must publish the same names, the same nesting and the same constructibility, or
the dump changes and the step is rejected.

### Step 6 — the retained ids, and object identity

This is the wall. **Dies.** Everything in §2.4 that is left: the map (`:117`),
`last_object` (`:86`), `param_stack` (`:100`), `resolve_value_variant`
(`:1876`), `retain_variant` (`:1909`), `drain_retained` (`:1936`),
`variant_to_retained_value` (`:1967`), and with them `tjs2_retain_value`,
`release`, `retain_object`, `retain_retained_id`, `canonical_retained_id`,
`get_global`, `invalidate*`, `retained_count`, `call_value_with_objthis*`,
`call_member*`, `create_new_named`, `prop_get/set/delete`, `is_instance_of`,
`is_valid`, `set_arg`, `result_needed`, `new_array`, `new_dictionary`,
`array_add`. The C++ object model goes with them: `tjsObject.cpp`,
`tjsObjectExtendable.cpp`,
`tjsArray.cpp`, `tjsDictionary.cpp`, `tjsString.cpp`, `tjsVariant*.cpp`,
`tjsOctPack.cpp`, `tjsConstArrayData.cpp`.

**First — and this is the one that decides the whole migration.** A Rust
object has to have a script-visible identity of its own. Today it does not:
`bridge::retain_host_object` publishes it as an **anchor** — a C++ dictionary
whose members mirror the object's, keyed in a side table by the object's
*address* (`bridge/mod.rs`, `anchors: HashMap<*const (), …>`), and the value's
identity is the anchor's retained id. The parts of the replacement exist and
are proven but are not the production path:

| needed | exists? | where |
|---|---|---|
| a retained table with generation-checked ids | **yes**, tested | `vm/runtime/retained.rs`, driven by `engine_core.rs::EngineCore` |
| an engine object that owns that table, the global and the blocks | **yes**, tested; no caller in `compat`/`vm`/`app` (tests and two benches only) | `vm/runtime/engine_core.rs` |
| the production path using it | **no** | `runtime/engine.rs` uses `bridge::CHandle` |
| the compat surface's id being that id | **no** | `compat` holds `Tjs2ValueId` / `DetachedValue`, a C id and a C engine pointer |
| a call frame that exposes the caller's out-params | **no** | `tjs2_set_arg` is the only path (`param_stack`) |

So the step is: make `EngineCore` the engine the executor runs against, make
`RetainedId` the id `compat` holds, and delete `bridge`'s anchor. That is not a
mechanical change — it is the migration the rest of this page has been clearing
the way for. Two properties must survive it:

* a release can run a script `finalize` that calls a native that retains again,
  so a release mutates the registry it is walking — the C++ copies the map out
  first (`drain_retained`, `:1936`) and the Rust table needs the same care;
* `tjs2_set_arg` writes the caller's own argument slot; a Rust call frame must
  offer the equivalent, or a by-reference native parameter loses its write.

**Check.**

```sh
grep -rn 'tjs2_retain\|tjs2_prop_\|tjs2_call_' crates --include='*.rs' | wc -l   # 0
nm --defined-only "$NM" | grep -c ' T tjs2_'    # only the reverse entries remain
cargo test -p tjs --test retained_teardown --test invalidate_retained
cargo test -p tjs --test engine_core --test native_instance_lookup
cargo test -p tjs --test member_read --test object_members --test call_members
uv run --project scripts krkr-gate surface-lock --no-regen
uv run --project scripts krkr-gate gate
uv run --project scripts krkr-gate test
cargo run -p compat --example script_diff -- --base-dir "$KRKR_TEST_GAME"   # 55/55
```

### Step 7 — the differential path, the remaining C++, and the ABI

**Dies.** `tjs2_exec_script` (`:2164`) — its last caller is `script_diff`'s
comparison side — and with it `exec_script_decoded`, `tjsScriptCache.cpp`,
`tjsScriptBlock.cpp`, `tjsInterCodeContext.cpp`, `tjsInterCodeExec.cpp`,
`tjs.cpp`'s `ExecScript`/`EvalExpression`/`Dump`/`CompileScript`, the whole
`tjs2_abi.cpp` (which by now holds only `tjs2_create`/`destroy`/`set_log_cb`,
the free/malloc pair and the stack-trace helper), `tjs2_abi.h`,
`tjs2_codegen.h`, `value_bench.cpp`,
`hash_order_test.cpp`, and the last builtin class files
(`tjsMath.cpp`, `tjsDate.cpp`, `tjsRegExp.cpp`, `tjsRandomGenerator.cpp`,
`tjsDebug.cpp`, `tjsError.cpp`, `tjsException.cpp`, `tjsMessage.cpp`,
`tjsConfig.cpp`, `tjsUtils.cpp`, `tjsGlobalStringMap.cpp`,
`tjsMT19937ar-cok.cpp`, `tjsErrorDefs.h`).

**First.**

* `script_diff` must stop comparing twice. Its Rust side is the production
  executor; its C++ side is the oracle. When the oracle is deleted the audit
  becomes "the production executor still answers what the recorded rows say",
  which is what `tests/interpreter_answers.rs` and the `*_oracle` fixtures
  already do. Delete the comparison, keep the fixture replay, and say in the
  example header that from here the record is frozen.
* `boot_diff` (`crates/compat/examples/boot_diff.rs`) has the same shape and the
  same answer.
* The reverse entries (`tjs2_script_*`, `tjs2_number_parse`, `tjs2_date_parse`)
  lose their last C++ caller in this step and are deleted with it — they are
  `#[unsafe(no_mangle)]` Rust, so leaving them would be dead public ABI.
* `tjs2_free_string` / `tjs2_malloc` go with `tjs2_abi.cpp`; every Rust caller
  becomes an ordinary `CString`/`String`.

**Check.**

```sh
grep -rn 'tjs2_' crates --include='*.rs' | wc -l      # 0
grep -rn 'no_mangle' crates/tjs/src/vm/mod.rs | wc -l # 0
nm --defined-only "$NM" | grep -c ' T tjs2_'          # 0, or the archive is gone
uv run --project scripts krkr-gate gate
uv run --project scripts krkr-gate test
cargo test -p tjs --test interpreter_answers --test rust_engine --test engine_core
```

### Step 8 — the tree and the build chain

**Dies.** `crates/tjs/cpp/` and everything that exists to compile it:
`build.rs`'s C++ compile, its `TJS2_SOURCES`/`ONIG_SOURCES` lists, the
architecture guard, the `zig build` call for `fmt`/`spdlog`/`boost`/oniguruma,
`crates/tjs/Cargo.toml`'s `links = "tjs2"`, the `#[link(name = "z")]` in
`lib.rs` (the container it served is the Rust one by then), and `deps/`
(the zig project that stages the headers and builds libonig). The
`crates/tjs/cpp/tjs2/LICENSE.krkr2` goes with the code it attributes — check
whether the attribution is still owed anywhere before deleting it.

`tjsRegExp.cpp` is the only file that links Oniguruma; the Rust `RegExp` is
`fancy-regex` and already answers all 102 recorded rows, so the C library and
the zig oniguruma build go in this step, not earlier.

**First.** Nothing on the Rust side — by step 7 every entry is gone. The docs
that describe the C++ (`docs/arch/l4.md`, `docs/perf.md`, `README`'s toolchain
section, `AGENTS.md` §1.2's "C++17 compiler and Zig 0.17") must change **in
this step**, or the tree documents a build that no longer exists.

**Check.**

```sh
ls crates/tjs/cpp                                  # no such directory
grep -rn 'zig\|libonig\|tjs2' crates/tjs/build.rs  # no such file, or no such line
cargo build                                        # no C++ compiler, no zig
uv run --project scripts krkr-gate gate
uv run --project scripts krkr-gate test
cargo run -p compat --example script_diff -- --base-dir "$KRKR_TEST_GAME"   # the frozen replay
```

---

## 5. What is genuinely blocked, and why

| blocked | the evidence | what it must become |
|---|---|---|
| **`tjs2_retain_value` and the whole §2.4 group** | a Rust object has no script-visible identity: `bridge::retain_host_object` anchors it on a C++ dictionary and keys the Rust object by its *address*; `Tjs2ValueId` is a C id, `DetachedValue` holds a C engine pointer | the Rust engine owns value identity first: `RetainedTable`/`RetainedId` on the production path, `EngineCore` as the engine, `compat` holding `RetainedId`. Until then the bridge cannot go — and the bridge is what every `Dispatch` call crosses |
| **`tjs2_compile_script`** | a **bytecode writer** does not exist; `tests/bytecode.rs` is a reader, `bytecode_oracle.rs` records through this entry, and `Scripts.compileStorage` is its only caller | `vm::codegen::Image → TJS2100` writer in the library, checked against the committed `fixtures/bytecode.txt` and the reference loader (`tjsByteCodeLoader.cpp:387`). It must not become a no-op |
| **`tjs2_dump`** | no Rust disassembler; the walk exists only in `tests/bytecode.rs` | the walk promoted from the test into the library, over the same layout table |
| **`tjs2_do_gc`** | `RetainedTable` is refcounted; there is no cycle collector, and `System.doCompact` must not fail | a Rust collector, or a documented no-op with the same script answer |
| **the native instance payload** (`tjs2_get_native_instance`, 21 sites) | a class instance's payload lives in a C++ `tjs2_native_instance`; `NativeRegistry` has no payload slot | a Rust instance object with a payload, and the `GetNativePtr`/`GetNativePtrForLookup` split ported into the dispatch |
| **`tjs2_make_native_function`** | a Rust callable is published as a C++ fn object; its destructor is the release path for the host pointer | a Rust callable value the object model can hold, with the same exactly-once release |
| **`tjs2_set_arg`** | the caller's out-parameter slots exist only in the C++ `param_stack` | a Rust call frame that exposes the argument slots to the native |
| **the C++ stream factories** | `cpp/streams.cpp` still supplies the read factories and the data directory the compiled VM calls; the Rust host and container already exist in `compat/src/streams.rs` | the read and decode hooks move to the Rust host, which then carries both paths' names and modes |

`tjs2_eval` is **not blocked wholesale**: `ScriptScope::evaluate` is the
production entry for 20 of the 28 expression sites. Three are conditional on
C++-owned helpers, and five (the Rust `Date`, the three kept helper functions
and `safeEvalStorage`'s object answer) keep values whose Rust identity the
caller holds across calls.

---

## 6. What could not be attributed

*Nothing in §2 is unattributed*: every production entry has a named caller or
an explicit "0". The C++-only helpers of §2.7 are called inside the shim, so
they are listed by caller there rather than in the inventory.

Two entries are worth a sentence because their count is misleading rather than
missing:

* `tjs2_release_value` shows 0 direct call sites and is reached by *every*
  release — `ValueId`/`DetachedValue` drop, `Tjs2Engine` drop, and the
  `release_retained` helper. A grep for it undercounts it by the whole
  retention traffic of the tree.
* `tjs2_exec_script` is the exception the other way: it has 8 production call
  sites and 42 test/oracle files on its `_cpp` aliases, so it is the *last*
  entry to go, not a step-1 candidate.

---

## 7. Related documents

| topic | document |
|---|---|
| the handle, its methods and the migration narrative | [`engine.md`](engine.md) |
| the crate and the ABI groups | [`../tjs.md`](../tjs.md) |
| the compile seam and the script-block image | [`seam.md`](seam.md), [`seam-fields.md`](seam-fields.md) |
| the Rust runtime that replaces the object model | [`runtime.md`](runtime.md), [`interpreter.md`](interpreter.md) |
| the L4 layer and the columns | [`../../arch/l4.md`](../../arch/l4.md) §8 |
| the gate, and the check this tree deletes in step 5 | [`../../rules/gates.md`](../../rules/gates.md) |
| the surface baseline | [`../../surface/runtime_surface.json`](../../surface/runtime_surface.json) |
| the work left | `TODO.md` §12 |
