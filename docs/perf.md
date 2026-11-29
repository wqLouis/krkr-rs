# The load-time measurements

**What this page is:** the measured cost of the two loads a game performs —
the **engine load** (process start → the first frame) and the **scene load**
(a scenario's assets → the objects a script sees) — with the profile that
names the hotspot in each, and the changes that took the scene load from
~370 ms to ~80 ms and a packed image's tiles from ~955 ms to ~3 ms.

It is a **measurement record**, not a contract: the numbers are one host,
one game and one build (see §1), and they are here so the next change can be
compared against them. The behaviour the engine keeps is stated in
[`arch/`](arch/overall.md) and [`code/`](code/README.md); this page only
says how long the paths take and where the time goes.

It also carries the **later measurements**: the test sweep on the committed
tree (§5), the **script columns** — the lexer, the parser, the code
generator (§6) — the **render path** (§7), the workload the pixel audit
measured (§8), and the **GPU path**, one part of which has landed and one
of which has not (§9). Each of those names its method and its date, and
keeps what was measured apart from what was inferred. A number here is an
observation of one build on one host; it is not a property of the engine.

---

## 1. The measurement setup

| | |
|---|---|
| Host | x86-64 Linux, 12 cores, 31 GB RAM; the game directory is on the in-kernel NTFS driver (Linux 7.2), not a FUSE mount |
| Game | `【KRKR】魔女的夜宴` — 8 archives, 46 239 members, 1.16 GB; the scenarios are 101 PSB containers (`*.ks.scn`, ~1 MB each) |
| Build | `cargo build --release` (opt-level 3, thin LTO, one codegen unit); the profile binary is the same build with symbols and line tables |
| Engine load | `krkr --headless --frames 200 --base-dir <game>` — the whole startup, then 200 frames. The headless loop paces every frame at the frame-rate limit (60 fps by default), so the frame count adds a sleep per frame: measure the startup with `--frames 1`, and read a longer run as the startup plus that sleep. |
| Scene load | the engine's own path for one scenario: the archive member is read, the PSB container is parsed, and the value tree is converted into the TJS objects a script sees |

**The three instruments.**

* **Phase timers** — the engine's own: the startup counters
  (`app::game`: archives mounted, images decoded, entry scripts), the
  per-script timer (`compat::natives::scripts`, at `debug` log level) and
  the per-native timer (`compat::natives`). They answer *where the wall
  time goes*, with the nesting the script tree has.
* **A CPU profile** — `perf record -F 999 -g --call-graph=dwarf`, on a
  build with symbols and line tables
  (`CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=1
  TJS2_EXTRA_CXXFLAGS=-g cargo build --release`). The host refused every
  event until `kernel.perf_event_paranoid` was lowered to 1; with that,
  `perf` gives the self time *and* the call chain. The profiles in this
  page were taken that way.
* **A call-stack profile** — `gprofng collect app` (Oracle's profiler,
  which samples on its own signal and needs neither `perf_event` nor
  `ptrace`). It samples coarser than the in-process timer — about one
  sample per 20 ms of CPU — so it is used where there is enough CPU to
  sample (the conversion, §3.5) and where the *inclusive* time is the
  answer.

**Comparing the two executors (`bench`, driven by `krkr-gate bench`).**
The harness (`crates/tjs/examples/bench.rs`) measures the same script on the
Rust executor and on the vendored one and records both times with their ratio.
Everything a single run cannot see is now enforced by the check rather than
remembered by the person:

* **Pinning.** `--pin` re-executes the harness through `taskset` and then
  verifies `Cpus_allowed_list`, so a pin that did not take fails instead of
  being reported as pinned. Unpinned runs of the same binary spread 30% on this
  host.
* **Repetition.** `--runs` (five by default) is a separate harness process per
  repetition, and the reported value is the minimum: with the pin the spread is
  ±2%, and only the minimum is comparable across commits — a higher run is a
  busier machine, not a slower executor.
* **Load.** `krkr-gate bench` refuses to measure when the 1-minute load average
  is above `--load-max` (2.0 by default). A number taken above it is not a
  result, and a measurement running beside `cargo` is not one either. The
  governor is `powersave` on this host and the frequency sits near its maximum,
  so the load, not the scaling, is what moves.
* **Sides alternate.** Both executors run alternately in every repetition, so a
  slow patch of machine time cannot land on one of them.
* **The baseline is committed.** `scripts/fixtures/bench/baseline.json` holds the
  last accepted run, and `krkr-gate bench` compares every row with it — a row
  fails only when `rust_ns` *and* the ratio are both worse past the tolerance,
  because either alone is noise on this machine. `--update` moves the baseline
  deliberately; `--report` writes the table as markdown, so the report is
  generated rather than typed.

Our own scripts can be measured beside the corpora: `--script PATH` takes any
`.tjs` that declares a global `function vmTarget()` answering a number, runs its
top level outside the clock on both executors, then times one call.

**What the profiles can and cannot say.** `perf` answers both the self
time and the call chain; the addresses outside the binary are the C
library — almost all of them `malloc`/`free` — and are reported as
"C library" rather than as an unknown. `gprofng` answers the same
questions, but with fewer samples (about one per 20 ms of CPU), so it is
used where there is enough CPU to sample (the conversion, §3.5).

---

## 2. The engine load

### 2.1 The phases

One headless run of the game (release build):

| phase | cost | what it is |
|---|---|---|
| archives mounted | 36.7 ms | 8 archives, 46 239 members, 1.16 GB — the index of each archive is parsed, the members are not read |
| system fonts | ~30 ms, deferred to the first font use | the font registry scans the host's font directories (1 800 faces); the scan is no longer on the startup's critical path |
| entry scripts | 677.0 ms | the startup sequence: `patch.tjs`, `startup.tjs`, `system/Initialize.tjs` |
| images decoded | 22.2 ms | 63 images the startup reads |
| first frame | 804.4 ms after open | the whole run, process start to the first presented frame |

The mount time is the one number that moves between runs (32 ms – 135 ms
on the same build): the index read waits on the filesystem. Everything else
is stable. The same 1.16 GB read from a tmpfs saves at most 17 ms of the
startup, so the filesystem is not the startup's cost.

### 2.2 The startup is script-bound

The per-script timer (at `debug` log level) attributes the entry scripts:

| script | cost | inside it |
|---|---|---|
| `startup.tjs` → `system/Initialize.tjs` | 770.8 ms¹ | the whole sequence |
| ↳ `AfterInit.tjs` | 279.4 ms | `embFontLoader.tjs` 128.3 ms, `custom.tjs` 52.7 ms |
| ↳ `Override.tjs` | 211.9 ms | |
| ↳ `MainWindow.tjs` | 29.7 ms | |
| ↳ `world.tjs` | 26.6 ms | |

¹ the `debug` run is slower than the release run above (logging is on).

The per-native timer says where the time is **not**:

```
startup: native time (top 10): Scripts.execStorage=1538.5ms/115;
Scripts.evalStorage=9.0ms/6; Font.mapPrerenderedFont=0.5ms/13; Scripts.exec=0.0ms/3
```

Every native the engine exposes costs less than a millisecond in total.
The `Scripts.execStorage` figure is inclusive (it contains the scripts it
runs), so the engine's own work during the startup is the image decode
(22 ms), the font scan (30 ms) and the archive mount (37 ms) — about 10 % of
the startup. **The other 90 % is the game's own TJS source being compiled
and executed by the vendored VM.**

### 2.3 The profile

The startup — process to first frame — is **0.70 s**. A longer run adds a paced
sleep per frame (60 fps by default), so `--frames 30` measures 1.22–1.25 s of
which 0.48 s is that sleep; the startup itself is the 0.70 s.

The flat profile of the startup (the flat profile is the honest one: a
call-graph profile truncates every chain inside the inflate and reports the
inflate as far smaller than it is):

| self time | what |
|---|---|
| 36 % | the C library — `malloc`/`free` under the VM's allocation churn |
| 11.4 % | the zlib inflate — the six embedded fonts (`sysscn/sourcehansansjp-*.otf`, 27.3 MB, 98.7 ms), not the scripts |
| ~13 % inclusive | `TJS::parser::parse` — the TJS **compiler** (6.2 % self) |
| ~11 % inclusive | `tTJSScriptBlock::SetText` — the materialisation and the parse |
| the rest | the interpreter, the engine's projection and the audio resampler |

The shape is the same as the reference engine's: a KiriKiri game's startup
is dominated by compiling and running its scripts. The reference pays the
same font cost (`reference/krkr2/cpp/core/visual/FontImpl.cpp:142-158` reads
the whole font file).

### 2.4 What is left to win here

The floor, measured: with every read and inflate free the startup is 0.57 s.
The storage is therefore not the whole story, and prefetching the script
reads is worth at most 8 ms of a 630 ms phase — it is not worth doing.

| lever | state |
|---|---|
| the six embedded fonts | 98.7 ms; one contiguous 23.3 MB run in the archive's data area, so they can be decoded in parallel |
| the host font scan | 47 ms, and it runs *inside* the first `System.addFont`, so a lazy registry does not take it off the critical path |
| the VM's page faults | 55 366 faults and 377 MB of RSS — ~50–110 ms |
| the storage namespace | an index by the first path component would save ~20–30 ms |
| the archive mount | eight independent index parses, ~15–18 ms, parallelisable |
| the read pool | dead while the XP3 filter seam is installed (`crates/engine/src/storage.rs:2160-2164`), so every read runs on the calling thread; the reference filters the *decoded* bytes, so only the filter needs the script's thread |
| the TJS2 C++ flags | **measured, no effect**: `-O2` gives 1.232–1.242 s and `-O3` gives 1.238–1.251 s on the same workload. The `-flto` arm still needs a device A/B (`TODO.md` §16) |
| the allocator (`mimalloc`) | measured and rejected (`TODO.md` §16) |
| the zlib backend | `flate2` inflates with `zlib-rs`; the system zlib measures 277 MB/s against it and would save ~45 ms, but the feature links the C library, which the Android target would then need |
| compiling the scripts ahead of time | measured on the game's own 742 KB `mainwindow.tjs`: compile 45.4 ms, bytecode run 6.1 ms, source run 28.9 ms — so ~65–70 ms of the startup, but the bytecode round trip is broken today (`x += 2` and `x++` fail when a script comes from bytecode), and the reference's round trip is broken the same way |

### 2.5 The startup after the performance batch

**2026-11-11.** The tree at `313ed28`, release build, the game's own
directory.

**Method.** A monotonic clock around the **whole process**: `time.monotonic()`
→ `subprocess.run(["./target/release/krkr", "--headless", "--frames", "1",
"--base-dir", <game>])` → the clock again, the process's own output
discarded, three runs in a row. `--frames 1` is the frame count §1 asks
for: the headless loop paces every frame, so one frame is the startup and
nothing else.

| run | wall |
|---|---|
| 1 | 1.096 s |
| 2 | 0.816 s |
| 3 | 0.790 s |

**min 0.790 s, median 0.816 s, max 1.096 s.** The first run is the one
directly after the build, with the archive's 1.16 GB cold in the page
cache; the two after it are the same binary on a warm cache. The 1.096 s
is a cold-cache outlier, not a mode of the startup.

Against the baseline recorded before the performance batch — **0.763 s to
0.799 s**, the same instrument and the same game — **the batch did not move
the startup**. The new minimum (0.790 s) is inside the old band, the
median (0.816 s) is 2 % above its top, and both differences are inside the
run-to-run spread of a process that reads 1.16 GB over NTFS.

This is the **process** wall time, start to exit. The phase timers of §2.1
and the profile of §2.3 measure the interior of the same run (0.70 s from
open to the first presented frame); the two are different instruments and
are not comparable with each other.

**Inferred, and partly wrong.** The batch took two of the levers §2.4 names
— the six embedded fonts and the read pool, which were believed to read the
fonts in parallel — and the total did not move. The fonts lever did not
fire at all: the parallel read was blocked by a guard that §2.6 removes.

### 2.6 The startup after the shared read was unblocked

**2026-11-12.** The tree at `c354af0`, release build, the game's own
directory.

**Method.** The same instrument as §2.5: a monotonic clock around the whole
process, `time.monotonic()` → `subprocess.run([...])` → the clock again,
seven runs in a row, plus the children's user and system time and the peak
RSS.

| | before | after |
|---|---|---|
| wall, min | 0.771 s | **0.671 s** |
| wall, median | 0.777 s | **0.675 s** |
| wall, max | 0.781 s | 0.682 s |
| CPU, median | 0.815 s | 0.857 s |
| peak RSS | 463 MB | 461 MB |

**102 ms off the startup, 13.1 % of the median**, for one deleted guard.

**The cause.** `read_entries_together` returned early whenever an extraction
filter was installed, so the shared read of the eight embedded fonts did
nothing and each font was decoded on its own, on the thread that asked for
it. The guard was a leftover: it belonged to a shape in which the filter was
fused into the decode, and 2181ac5 split the read into two stages — the
decode may run on a worker, and the filter applies to the decoded bytes on
the caller's thread. The shared read was written in that same commit with
the old guard copied into it.

The instrument that found it was a trace line in the real game: the shared
read was called with eight names and returned at once. The game carries an
xp3 filter, so it always took the early return — the parallel font read was
inert for this title, and §2.5's inference that it was parallel was wrong.

The CPU time rose by 42 ms while the wall time fell by 102 ms, which is what
eight decodes running at once on ten workers looks like: the same work, more
of it on other cores.

## 3. The scene load

### 3.1 What a scene load is

This game's scenarios are **PSB containers**, not KAG text: the archive holds
`001.共通－オナニーマスター.ks.scn` and its siblings (101 files, ~1 MB
each), and the game reads them through the `psbfile.dll` plugin
(`new PSBFile(name + ".scn")`, then `data.root`). The engine's share of
one scene load is therefore:

1. **read** — the archive member (the XP3 index, then the member's bytes);
2. **parse** — the PSB container: the header, the name and string tables, the
   typed value tree (`psd::container::parse_stream`);
3. **convert** — the value tree into the TJS objects the script sees (the
   `PSBFile.root` getter).

Step 3 is the port's own work: the tree is handed to the script as real
TJS `Array`/`Dictionary` objects.

### 3.2 The measurement

One scene (`001.共通－オナニーマスター.ks.scn`, 1 023 542 bytes), through
the engine's own code path, release build:

| step | the script-built containers | the native constructors | the shared class members |
|---|---|---|---|
| the XP3 index | 0.65 ms | 0.67 ms | — |
| the member read | 1.72 ms | 2.21 ms | — |
| the PSB parse | 22.9 ms | 24.7 ms | — |
| **the conversion** | **403.3 ms** (cold) / **340.6 ms** (warm) | **209.9 ms** (cold) / **134.0 ms** (warm) | **~52 ms** (warm) |
| **the scene load** | **~428 ms** (cold) / **~367 ms** (warm) | **~237 ms** (cold) / **~162 ms** (warm) | **~79 ms** (warm) |

"Cold" is the first conversion in the process (the allocator has not grown
its arenas yet); "warm" is the second and third. The read and the parse are
the same code in every column — the difference between them is the
measurement noise. The three columns are the three steps of §3.4 and §3.6.

The tree the conversion walks:

| | |
|---|---|
| dictionaries | 26 373 |
| lists | 37 506 |
| strings | 74 004 |
| dictionary members | 91 220 |
| list items | 106 538 |


### 3.2a The scene load on the final tree

**2026-11-12.** The tree at `c354af0`, release build, the game's own
directory, the same scenario.

**Method.** The game is opened through the app's own composition root, and
the scenario is loaded through the plugin, so the conversion is the
production path. The member read is timed through the engine's own storage;
the load is the plugin's `load` (the read and the parse), and the conversion
is the `root` getter. The plugin's own slow-step report
(`psb: the root dictionary of ... took ...`) agrees with the timer to the
tenth of a millisecond.

| step | cold | warm |
|---|---|---|
| the member read | 1.15 ms | 0.51 ms |
| the load (the read and the parse) | 23.9 ms | 24.2 ms |
| **the conversion** | **64.6 ms** | **53.5 ms** |
| **the scene load** | **89.7 ms** | **79.1 ms** |

Two runs, the second the same within 0.5 ms. The warm scene load is 79.1 ms
and 78.6 ms — the **79 ms** the third column of §3.2 predicted. The parse is
24 ms, inside the 22.9 ms and 24.7 ms §3.2 recorded.

**The conversion is still the hotspot**: 53.5 ms of the 79.1 ms warm scene
load. Against the shape this section opened with, it is 53.5 ms where the
script-built containers took 340.6 ms — a sixth of the time — and the whole
scene load is 79 ms where it was ~367 ms.
### 3.3 The hotspot

The call-stack profile of the conversion **before** the change (`gprofng`,
100 conversions, 41.1 s of CPU) puts the time in the **TJS script
compiler**:

| inclusive time | what |
|---|---|
| 84.9 % | `build_value` — the conversion itself |
| ↳ 70.8 % | `eval_decoded` — the script evaluation the conversion took for every container |
| ↳ 63.6 % | `tTJSScriptCache::EvalExpression` |
| ↳ 24.3 % | `TJS::parser::parse` — the compiler proper |
| ↳ 29.3 % | `tTJSInterCodeContext::ExecuteCode` — running the compiled literal |
| ↳ 23.4 % | the container creation (the same cost as after the change) |

The conversion created every container by *evaluating a script* — `[]` for
an array and `%[]` for a dictionary — so a 1 MB scene file compiled and ran
**63 879 little scripts**, one per container, at ~5.3 µs each (1 000
evaluations of `[]` measured 5.3 ms). That is the ~340 ms.

The shape behind it: the L3↔L4 bridge had no way to ask the VM for a
container, so it reached for the one it had — the script compiler. The
reference builds the same objects with the VM's own array and dictionary
classes (`TJSCreateArrayObject()`, `TJSCreateDictionaryObject()`), so
the port was paying a compiler where the reference pays a constructor.

### 3.4 The change

The VM's own constructors are now reachable from L4, and the conversion
builds its tree through them:

* `crates/tjs/cpp/tjs2_abi.h`, `crates/tjs/cpp/tjs2_abi.cpp` — three ABI
  entry points: `tjs2_new_array`, `tjs2_new_dictionary` (both create the
  VM's own class and retain it) and `tjs2_array_add` (the array's `add`,
  which is what the reference's list conversion calls);
* `crates/tjs/src/lib.rs` — the safe wrappers `Tjs2Engine::new_array`,
  `new_dictionary`, `array_add` and `array_add_octet`;
* `crates/compat/src/natives/plugins/psb_file/mod.rs` — `build_value`
  creates a container with the constructor and appends to it with `add`,
  instead of evaluating a literal per container.

The A/B in one process, same document, same engine:

| round | before | after | |
|---|---|---|---|
| 1 | 395.0 ms | 135.0 ms | 2.93× |
| 2 | 337.5 ms | 139.7 ms | 2.42× |
| 3 | 335.6 ms | 138.5 ms | 2.42× |

**The conversion is 2.4–2.9× faster**, and the whole engine-side scene load
drops from ~370 ms to ~160 ms.

Nothing script-visible changed: the objects are the same kinds (the VM's
own array and dictionary classes), the values are the same, and the
`psb_file` tests — which pin the value shapes, the octet members and the
`psb://` registrations — pass unchanged.

### 3.5 The next hotspot: the VM copies the class members into every instance

With the conversion at 134 ms, the profile no longer shows the script
compiler: the time is in the VM's object machinery.

| self time | what |
|---|---|
| 16 % | the C library — the allocator under the VM's allocations |
| ~15 % | the VM's reference counting (`AddRef`, `Release`, the variant's content release) |
| ~10 % | the member tables (the name hash, the member lookup, the member insert) |
| ~5 % | the destruction of the tree (the member tables are deleted with it) |
| the rest | the conversion walk, the string marshalling, the variant copies |

The call-stack profile (`gprofng`, 100 conversions, 19.9 s of CPU) says
where the *inclusive* time goes:

| inclusive time | what |
|---|---|
| 72.7 % | `build_value` — the conversion itself |
| ↳ 45.9 % | `tjs2_new_array` — creating the arrays |
| ↳ 5.4 % | `tjs2_new_dictionary` — creating the dictionaries |
| ↳ 7.4 % | `tjs2_array_add` — appending the list items |
| ↳ 21.9 % | the dictionary member writes (`PropSetByVS`) |
| the rest | the teardown of the tree and the walk |

**Creating the arrays is the cost**: 45.9 % of the whole conversion, and
63 % of the conversion proper. The measured cost of one container
creation (a standalone driver over the vendored VM):

| | time | allocations | bytes |
|---|---|---|---|
| `TJSCreateArrayObject()` | 2.61 µs | 20 | 3 520 |
| `TJSCreateDictionaryObject()` | 0.32 µs | 4 | 568 |

**The reason is the VM's object model**: `tTJSNativeClass::FuncCall` copies
the class's native methods and properties into every instance it creates —
one member at a time, into a hash table that starts with eight buckets and
grows to 32 as the members go in. The `Array` class has 24 instance
members; the `Dictionary` class has none (all eight of its members are
static), which is why a dictionary is eight times cheaper than an array.

The reference's VM does the same: the vendored `tjsObject.cpp` and
`tjsNative.cpp` are identical to the reference's. So this cost is the
reference's own cost, and the scene load pays it 63 879 times.

### 3.6 The change: the instances share the class members

The VM now keeps the class's instance members in one place — the class's
*template* — and the instances share it:

* `tTJSNativeClass` builds the template once (the first time an instance
  is created) and hands it to every instance it creates;
* an instance looks a member up in its own table first and in the template
  second, and copies the template's members into its own table when it
  modifies its own members (`Add`, `PropSet`, `DeleteMember`);
* a shared member is handed out with **the object that uses it** as its
  "objthis", the way the per-instance copies had it: the call and the
  property read pass the object, and a value the script keeps carries it;
* an object's member table is created with its first member, so an object
  that only shares its class's members has no table of its own.

The result, measured with the same driver:

| | before | after |
|---|---|---|
| the array creation | 2.61 µs, 20 allocations, 3 520 B | **0.13 µs, 3 allocations, 216 B** |
| the dictionary creation | 0.32 µs, 4 allocations, 568 B | **0.12 µs, 3 allocations, 200 B** |

and on the real scene (the same machine, back to back; the host was
busy during this A/B, so both numbers are above the idle ones):

| | before | after |
|---|---|---|
| the conversion | 239 ms | **73 ms** (3.2×) |
| the allocations per scene | 1.44 M / 169 MB | **0.80 M / 46 MB** |

The script-visible behaviour is unchanged: the same classes, the same
members, the same values, and a member a script reads or calls still sees
its own object as the "objthis" — the VM's own test suite and the
`psb_file` tests pass unchanged.

**The scene load is now ~80 ms**: ~54 ms of conversion, ~25 ms of parse and
~2 ms of archive read. The two changes together took it from ~370 ms: the
first (the native constructors) from ~370 ms to ~160 ms, the second (the
shared class members) from ~160 ms to ~80 ms.

### 3.7 The packed image's tiles

A scene change's heaviest asset is a packed image: a `.pimg` file that is a
PSB container, read through the `var://` media. The game's own
`system/packimage.tjs` holds each container in a `PackImageInfo`, and the
script reads a tile through `var://./packImageMap/<name>/root/<tile>`.

The `var://` media has no storage of its own — its whole state is a
refcount (`reference/cpp/plugins/varfile.cpp:364-365`) — so it answers a
read by **walking the script object graph**: from the global object, every
path segment is a member of the object the previous segment named
(`reference/cpp/plugins/varfile.cpp:291-340`). Nothing caches the walk, so
every read walks again.

The segment that costs is `root`. It is `PSBFile.root`, a native property
read, so the VM invokes its getter on every read
(`reference/cpp/plugins/psbfile/main.cpp:137`, `main.cpp:29-44`): it builds
a **fresh** object from the container's whole parsed tree, and every
resource in it is **copied** into a fresh octet
(`reference/cpp/plugins/psbfile/PSBValue.cpp:201-204`; the copy itself at
`reference/cpp/core/tjs2/tjsVariant.cpp:27-28`). The parse is not repeated
— the reference caches it in the `PSBFile` instance
(`reference/cpp/plugins/psbfile/PSBFile.h:132,31-33`) — but the projection
is, so **one tile read cost the whole container**, and a packed image with N
visible layers paid that N times over.

The media now answers a tile from the container itself: a load publishes the
container under the path the script reads it through, and the media looks
the path up there first — a name lookup, a chunk lookup, and a copy of that
one resource's bytes. The graph walk stays as the fallback for anything
that is not published.

Measured on the game's largest packed image (`ev122a.pimg`, 12 558 815
bytes, 147 members), through the storage's media API:

| | cost |
|---|---|
| the load (the parse), once per container | 8.7 ms |
| the projection of the whole container — the old cost of every tile | 6.5 ms |
| one tile read through the media | 4.9 µs |
| **all 147 tiles, the old path** | **955 ms** |
| **all 147 tiles, the new path** | **3.0 ms** |

**~320×, and the whole packed image now costs about the time one of its
tiles used to.** The old path copied the container 147 times — about 1.8 GB
of memcpy and 21 609 VM objects — to deliver 12.5 MB of tiles; the new path
copies each tile's own bytes once and builds no VM objects at all.

What is left of the quadratic is the two lookups a tile read still does — a
linear scan of the container's members and of its chunk table — 0.24 µs and
0.03 µs per tile. Replacing them with hash maps would buy 0.3 µs per tile;
it is not worth the shape.

This is a performance divergence and not a behaviour change: the bytes, the
names, the path grammar and the failures are the same, and the reference
still pays the quadratic. The reference's own async graphic loader does the
read and the decode on a worker, so its tile reads overlap where ours now
do too.

### 3.8 The scene change in the real game: where the time goes

**Method.** The gameplay harness (`crates/app/examples/gameplay_frames.rs`)
drives the real title into a scenario and drives the frames as fast as the
host runs them. One 6 000-frame run, 2026-11-13, release build, the game's
own directory, the null backend. The run's own slow-frame report is the
instrument; the tree's own slow-step reports are the second one.

Of the run's 2 941 slow frames, 2 919 are the run idling at the end (every
phase zero). **Two did real work**, and both are a scene change — the
`title.ks` scenario and the `custom.ks` scenario after it:

| the frame | the script (the async poll) | the pool's decodes | the upload | the host |
|---|---:|---:|---:|---:|
| 72 | **168.5 ms** | 6 jobs / 12.8 ms | 1.9 ms | 1.9 ms |
| 73 | **210.0 ms** | 2 jobs / 10.7 ms | 3.6 ms | 3.6 ms |

**What the scene change is not.** Three things a reader would guess, and the
run's own reports say otherwise:

* **the PSB container's parse and the root dictionary's build.** The plugin's
  slow-step report names both — `psb: the load of … took … ms
  (storage_read=… parse=…)` and `psb: the root dictionary of … took … ms` —
  and **neither line appears in the run's 6 121 lines.** Both steps are below
  the report's 50 ms threshold, so the container is not the scene change's
  cost.
* **the image decodes.** The pool's own counters name its work: six jobs and
  two jobs, 12.8 ms and 10.7 ms of pool time, in frames whose script ran
  168.5 ms and 210.0 ms. The decodes run concurrently on the pool's workers,
  so they are a small part of the frame, not the frame.
* **the pools' limits.** No `the decode pool refused` and no `the read pool
  refused` line appears in the run: neither the queue limit nor the memory
  limit turned a burst into work on the frame's thread.

The upload is 1.9 ms and 3.6 ms in the two frames (the null backend; the
Vulkan path's upload is the same batch, over the same bitmaps).

**What it is.** The scene change is the script's own work: the scenario's
read and parse, the walk that hands every tag to the script as an object, and
the game's own TJS. The reference does the same work in the same place — its
`tTJSNI_KAGParser::LoadScenario` reads the scenario through `TVPGetScenario`,
which parses it once and caches it, and the walk hands each tag to the script
— so this half cannot be skipped; only the engine's share of it can be made
cheaper.

**Two shapes in the engine's share, and what changed.**

* **The container's chunk lookup.** A chunk is asked for by its reference, and
  the conversion asks for one per resource node. The document found one by
  walking its chunk table, so the conversion was quadratic in the number of
  chunks. **The container holds the index of its chunks now**, built once when
  the container is, and a chunk is a hash hit. The reference holds the bytes
  in the tree node itself (`PSBResource::data`), so its conversion is linear;
  the index is the port's way of reaching the same shape. The document and
  the index have one owner: the container the media holds is the one the
  instance converts.
* **The storage's read.** The pool produced the bytes and the caller copied
  them (`payload.as_ref().clone()`), so every entry a scene change read was
  copied on the frame's thread — the scenario and every image. **The bytes
  move out of the pool's result now** when the caller is its last owner, and
  are copied only when the pool still holds a reference to them.

**What is left, and it is not in this layer.** The upload's volume — a scene
change's bitmaps are uploaded at the frame's end, in one batch — and the
scenario's parse and walk, which are the KAG's own work.

---

## 4. The reports that name a slow step

Two reports name where a slow step went: the slow frame and the slow load.
The slow frame has two forms — a one-line summary and, at `debug` level, a
detailed report. Both are **observations**: neither changes what a load, a
decode, a container or a frame does. A third report, the **frame-time
distribution** (§4.3), names the run's frame times as a whole; it is the
run's last line, and it is where the 1% low is read.

### 4.1 The slow frame

A frame whose gap reaches 250 ms (`SLOW_FRAME_MS`) logs one line that
attributes the gap. The line names the **previous** frame's phases (the
five polls), the VM tick's segments, the host's costs and the GPU's costs.

The line also names the **decode pool's own work** over that frame:

| field | meaning |
|---|---|
| `pool_jobs` | the number of jobs the decode pool completed during the frame |
| `pool_ms` | the time the pool spent running them |

The pool's counters are cumulative for the pool's whole life, so the report
takes the difference between the counters at the end of the frame and the
counters at its start: a frame that waited for decodes is told apart from a
frame that ran script. A frame in which the pool ran nothing reports zero. A
job is counted when it **completes**, so a decode that finishes during the
next frame is counted there — the numbers name the pool's work, not the frame
that waited for it.

#### The detailed report

The summary is one line, and it is the same line every time. A second form
answers the question the line leaves open — **which single cost dominates
the frame** — and it is logged at `debug` level (`RUST_LOG=debug`), beside
the summary and not instead of it. The threshold is the same 250 ms: a
frame whose gap reaches it produces both forms.

The detailed report lists **every measured cost of the frame, ranked largest
first**. Each entry names its cost and the section it was measured in —
`phases`, `vm`, `pool`, `host`, `gpu` or `wait` — so the ranking stays
readable as the breakdown it came from. The ranking holds the parts that do
not overlap each other; the totals those parts add up to are in the report's
own totals line, so the largest entry names a cause rather than a sum. The residuals (the part of the VM
tick no segment covers, the part of the engine frame no stage covers, and
the part of the gap neither the frame nor the event poll covers) are in the
report as well, and so is the decode pool's job count.

Its first line names the frame, the gap and the dominant cost; the ranked
entries below it are the detail behind that one line.

#### The report budget

Reporting is not free: the summary is a formatted line and the detailed
report is a formatted list, and both are produced while the frame loop
runs. `--slow-report-ms N` bounds that — **N is the total wall-clock time
the run may spend producing slow-frame reports**, the one-line summary and
the detailed report alike.

| value | the run's reporting |
|---|---|
| the option is absent | unbounded — every slow frame is reported |
| `0` | none — no slow frame is reported |
| `N > 0` | the run reports until the budget is spent |

When the budget is spent the run stops reporting, and it says so once: a
single note names the budget and the number of reports it had already
emitted, so a run whose reporting was cut short is told apart from a run in
which no frame was slow.

### 4.2 The slow load

A single step that took longer than 50 ms is reported with its phase times:

| report | phases |
|---|---|
| the image load (the deferred path) | `resolve` (the name lookup and the scheduling of the read), `storage_read` (the bytes the scheduled read produced), `header_probe` (the decoder's look at the header, which yields the size) |
| the image load (the synchronous path) | `storage_read`, `decode` — the decode runs on the calling thread on that path |
| the container load | `storage_read`, `parse` — the container's parse |
| the root dictionary's build | the build's own duration |
| the `psb://` read | `lookup`, `copy` |

Every report is bounded: a step below the threshold is never reported, and a
step above it is reported at most once every five seconds, so a step that is
slow in every frame does not report in every frame.

### 4.3 The frame-time distribution

The slow frame names **one** frame that ran long. The frame-time
distribution names the run's frame times as a whole, and it is the run's
**last line**: the number of frames, the fastest and the slowest frame, the
percentiles, and the **1% low** — the rate the slowest 1% of the frames run
at.

```
frame times: frames=600 gaps=599 kept=599 paced=yes(16.7ms) startup=3959.3ms fastest=16.7ms/60.0fps p50=16.7ms/60.0fps p90=16.7ms/60.0fps p99=16.7ms/59.9fps slowest=579.3ms/1.7fps 1%low=7.4fps(134.8ms)
```

That line is a real run: 600 headless frames of 【KRKR】魔女的夜宴 at 60 fps,
where the engine load took 3 959 ms and one frame took 579 ms.

| field | meaning |
|---|---|
| `frames` | the frames the run stepped |
| `gaps` | the frame-to-frame gaps the run measured |
| `kept` | the gaps the percentiles cover |
| `paced` | whether the run waited for a frame deadline between the frames, and the period it paced at |
| `startup` | the gap from the run's start to its first frame — the engine load, and not a frame |
| `fastest`, `slowest` | the extremes of the run's frame-to-frame gaps |
| `p50`, `p90`, `p99` | the percentiles of the kept gaps, by nearest rank |
| `1%low` | the rate the slowest 1% of the kept frames run at, and their mean frame time |

Every number in it is **measured**: the gaps the run read from its clock.
The percentiles are the nearest ranks of the kept gaps (the smallest value at
least that share of the gaps is at or below it), and the 1% low is the mean
frame time of the slowest 1% of them, inverted — the same definition the
debug panel's `1%` uses. The two answer different questions: `p99` is one
frame's time, and the 1% low is the mean of the slowest frames — so a run
with one very slow frame has a `p99` next to its neighbours and a 1% low
that names the dip.

**The history is bounded.** The run keeps the recent gaps in a fixed ring of
65 536 entries (half a megabyte), so a run of any length reports the
distribution of its most recent frames: a run longer than the ring reports
its last 65 536 gaps, and `kept` says how many of them the percentiles
cover.

**A paced run's gaps include the wait.** The headless loop waits for the
frame's deadline and the windowed loop waits for the platform's ticker, so
every gap is the frame's cost plus the wait for the deadline: the
distribution names the presentation cadence, and not the engine's cost
alone. That is what `paced=yes(16.7ms)` says.

The report is on by default; `--no-frame-report` leaves the run without it,
and the run then measures no history at all. The option is in
[code/app/main.md](code/app/main.md).

---

## 5. The test sweep on the committed tree

**2026-11-11.** The tree at `313ed28`.

**Method.** One `cargo test` per crate, the counts read from the `test
result:` lines of each run.

| crate | passed | failed |
|---|---|---|
| api | 52 | 0 |
| fs | 62 | 0 |
| media | 93 | 0 |
| psd | 27 | 0 |
| render | 96 | 0 |
| engine | 437 | 0 |
| compat | 1 707 | 0 |
| vm | 6 | 0 |
| script | 31 | 0 |
| tjs | 152 | 0 |
| devtools | 25 | 0 |
| testkit | 0 | 0 |
| **total** | **2 688** | **0** |

`testkit` is the shared test helper and carries no test of its own.

Two crates reported **no result**, and the two have different causes:

* **`platform`** — the crate has **no default feature** and refuses to
  compile without exactly one of `platform-linux` / `platform-android`
  (`crates/platform/platform/src/lib.rs:71-72` is a `compile_error!`). A
  `cargo test -p platform` on its own is therefore a compile error, and it
  produces no test line at all: the crate is only testable through a
  consumer that selects the platform, which is the app.
* **`app`** — the app's test binaries need the `render` lib, and the log's
  only build diagnostic is a compile error in that crate — "could not
  compile `render` (lib) due to 8 previous errors". The tree carried the
  in-flight headless-Vulkan render change while the sweep ran — that
  change's own gate failed on clippy, which is where the same compile
  error in `render` shows up — so the render lib did not compile and the
  app's tests were never built. **Inferred** from the order of the sweep:
  `app` is the last crate in it that needs `render`, and every crate
  before it that needs `render` passed, so the change landed between them.

Neither is a failing test: nothing failed. The 2 688 that ran are the whole
of the suite that could run, and the two crates above are the two that did
not run.

---

## 6. The script columns

The TJS2 VM is being reimplemented in Rust one column at a time: the
**lexer** (C1), the **parser** (C2) and the **code generator** (C3). The
corpus is the game's own scripts — 175 `.tjs` files, 6.5 MB, 3 206 523 code
units, 628 254 tokens — extracted from the title's archives. The code is in
`crates/tjs/src/vm/`, as the module `tjs::vm`; the design record is
[`code/tjs/columns.md`](code/tjs/columns.md).

**The order the columns are wired in.** The three are wired to each other in
Rust first — the Rust lexer drives the Rust parser, which drives the Rust
generator, over native calls, with no C ABI between them. The C ABI comes
last, at the generator's end: the C++ VM calls one entry that compiles
script text and hands back the script block the C++ executor consumes. The
C++ grammar is replaced wholesale rather than adapted, so the C++ never
calls the lexer or the parser separately.

**What the figures below are.** The comparisons ran in scratch harnesses
under `/tmp`, and the environment's cleanup did not preserve them. Each
column states whether its figures have been re-established since. A figure
that has not is a record of the run that produced it, not a current result.

### 6.1 The lexer (C1) — the tokens are identical

**Method.** The corpus above, the tree's own C++ `tTJSLexicalAnalyzer` and
the tree's own Rust `Lexer`, over the same flags: every token compared one
by one — kind, value and position — and every failure compared by its
message and its position. The C ABI was compared against the same corpus as
a third side, so the native API, the C interface and the C++ analyser all
agree. The C interface is gone now — the tree ships one C ABI, the compile
entry — and the numbers below are the ones that comparison produced.

**The result: identical on every script.**

| | |
|---|---|
| scripts | 175 |
| tokens compared | **609 242** |
| scripts that agree | **175** |
| scripts that differ | **0** |

Six of the 175 scripts are not valid TJS, and **both** analysers stop at the
same token with the same message at the same position — for instance
`system/yaml.tjs` at 8871 with *"Cannot be parsed as a number"*, and
`system/action.tjs` at 986 with *"Invalid character '@'"*. That is why the
token count is 609 242 rather than the corpus's 628 254: the invalid scripts
stop early, on both sides, at the same place.

**The instrument is sensitive.** A self-test proves that a changed kind, a
changed position, a changed value and a changed failure are each caught. A
build against a deliberately mutated analyser — `>>=` turned into `>>` —
was caught at token 2800 of `system/world.tjs`, where the two sides
disagreed on the kind.

**The speed.** Both sides at **-O2** — the C++ archive at the tree's own
`-O2` default, the Rust at the harness's release profile with
`opt-level = 2` — fifteen rounds alternating, the machine idle. The timed
region is the token-reading loop; the analyser's construction is excluded,
because the C++ side's construction in that harness also creates the script
engine, and its total is noisy (75–239 ms).

| | median | range |
|---|---|---|
| the C++ analyser | 52.03 ms | 50.21–53.26 ms |
| the Rust analyser | **31.40 ms** | 30.81–32.29 ms |

**1.66× the C++ analyser** — 19 403 146 tokens/s against 11 708 966 — and
three runs of the comparison gave 0.618, 0.606 and 0.603 for the C++'s
share of the Rust's time. The lexing is therefore no longer a factor in the
script path: the corpus costs about a third less to lex than it does in the
C++ tree.

**Two defects the corpus did not reach.**

* The **escaping rule** for an invalid character was the reference's
  one-code-unit case rather than the reference's rule. The rule carries a
  flag: a control character with no named escape sets it and is written
  `\xNN`, the named escapes clear it, and while the flag is set a hex
  digit is written `\xNN` too; the text ends at the first NUL. The
  analyser escapes one code unit at a time, so a message never holds two
  characters and the flag branch is unreachable there — but the rule is now
  the reference's rule, and a direct comparison of the two escape functions
  over 97 inputs reports **0 differences with the fix and 25 without it**.
* The **regular-expression literal lost its pattern** when the closing slash
  ended the script. The reference keeps the pattern alone
  (`reference/krkr2/cpp/core/tjs2/tjsLex.cpp:846-854`). The corpus never
  saw it, because the corpus never sends the notification that starts a
  regular expression.

**The two notifications and the expression mode** are covered by twenty
crafted scripts, driven with the grammar's own schedule — a bare word after
a dot, a regular expression after a slash read in a factor position
(`reference/krkr2/cpp/core/tjs2/bison/tjs.y:681`, `:688`, `:710`,
`:713`) — and all twenty agree; the token kinds prove the notifications
took effect. The expression mode agrees on five crafted scripts and on the
three game expression files, 14 399 tokens, with `result_needed` both ways.

### 6.2 The parser (C2) — the trees are identical, and what is left is the generator's

**Status: landed.** The parser is `crates/tjs/src/vm/parser/`, and it
drives the Rust lexer natively — no C ABI between the columns.

**Method.** The corpus of 172 comparable scripts (the three expression files
are excluded on **both** sides — the Rust parser rejects them too, at the
same place), the C++ grammar's tree against the Rust parser's tree, compared
node for node: the kind, the value, the place in the script, the children and
their order. The harness is shared with the generator's column, and the C++
side patches a copy of the vendored tree under `/tmp`.

**The trees are identical in 171 of the 172 scripts** — 351 997 nodes, with
no differing node in those scripts.

The one that differs is `system/mainwindow.tjs`, and the difference is the
**`(const)` form** — a constant inline array, which the reference builds as
a live runtime object; see §6.3.

**The comparison reached 171 only after the generator's constant folding was
fixed.** It was 101 of 172 before, and every one of the 71 differences was the
folding — 68 folding to `int` in the C++ and to `real` in the Rust, and 3
folding a string concatenation in the C++ and not at all. That is the
generator's folding, not the parser's: the parser calls the generator's
folding rules.

**The error path.** The tree comparison compares trees, and a script with a
syntax error produces an error rather than a tree — so the error path was
described but not proven. It is script-visible: the message, the position,
the count, and whether the parse recovers.

Crafted scripts drive both sides — the C++ against a copy of the vendored
tree, the Rust against the repository's parser — and the comparison is against
the reference's own behaviour, including the count the grammar's
`CompileErrorCount>20` rule and the script block's raise require.

| script | message | place | count | recovery |
|---|---|---|---|---|
| a missing `;` | `Syntax error (syntax error)` | 7 | 1 | skips to the `;` |
| `x = 1 + ;` | the same | 9 | 1 | — |
| a stray `}` | the same | 8 | 1 | no `;` → the end |
| an error in a block | the same | 20 | 1 | resumes at 24 |
| 25 failures | the same | 9 | **21 = 21** | aborts at more than 20 |
| an unterminated comment | `Un-terminated comment` | 21 | 1 | — |
| an unterminated string | `Un-terminated string/...` | 10 | 2 | — |

**The error path found a defect the tree comparison could not see:** the
`do ... while` production was missing its `)`, so every `do...while` was a
syntax failure — and **8 of the 172 corpus scripts use one**. The trees came
out the same length, so the comparison never saw it; only the error path did.
Three more fixes came out of it: the message was not the reference's, the
abort was counted as a failure when the reference's `YYABORT` is not one the
count sees, and the program did not require the end of the script, so a
stray `}` was accepted.

Over the corpus, the reference reports no failure in any of the 172, and
neither does the Rust — after the fix. Before it, 8 scripts failed.

One script is open, with its cause: `sysscn/embfontlist.tjs` starts with
`(const)[`, and the constant inline array and dictionary productions are the
object model's. The Rust rejects it at 6 and the reference at 928. That is
deliberate: a parser that accepted the production but dropped the array's
elements would be a silent wrong value.

**The speed.** One corpus, one optimisation level on both sides (`-O2`
against `rustc -O`), the sides alternated, seven rounds.

| | best | median | spread |
|---|---|---|---|
| the reference's whole pipeline | 0.266628 s | 0.269762 s | 1.9 % |
| the Rust analyser | 0.027378 s | 0.027693 s | 3.5 % |
| the Rust analyser + parser | 0.101334 s | 0.102359 s | 2.4 % |
| the Rust analyser + parser + generator | 0.158092 s | 0.158517 s | 3.0 % |

The parser's own share is **0.074666 s**, and the whole native pipeline is
**1.70× the reference's**. §6.4 re-measures the same pipeline on the
shipped path and finds that the absolute Rust figure does not reproduce on
this machine: the ratio carries over, the number does not.

**The withdrawn figure.** This section reported **19.7×** for the parse and
**29×** for the parser's own share. Both are withdrawn. The C++ side of that
measurement was built with `-O0 -D_DEBUG` while the Rust side was built
with `rustc -O`, so the ratio measured the two builds rather than the
parser.

### 6.3 The code generator (C3) — the trees agree; the code does not yet

**Status: in progress.** The generator is `crates/tjs/src/vm/codegen/`, and
the front end ships **one** C ABI: the compile entry's nine functions and
the image's records. The generator's own C interface — the image builder
and the node-building driver — is gone; nothing in the tree called it, and
the corpus comparison drives the generator over its Rust API. The image's
own tests are in the crate.

**The first comparison was measuring a broken seam.** The harness's helper —
its copy of a `tTJSVariant` in the interface's shape — ended at its
`switch` with no `return`. A non-void function with no return is undefined
behaviour, and clang acted on it: it deleted the **whole call** to
`tjs2_codegen_make_const`, the call that handed each constant to the Rust
generator. The evidence was in the object file: the undefined-symbol list
named 41 `tjs2_codegen_*` symbols and not `make_const`, and the relocation
table had no entry for it. So the Rust generator received **no constant
values at all** — its area held 4 entries where the reference's held 34, and
every constant index was wrong. **The 0-of-172 was measured through a seam
that was not running.**

The instrument that seam belonged to is gone: the tree ships one C ABI,
the compile entry, and the corpus comparison drives the generator over its
Rust API. The paragraph above is the record of the measurement that
followed.

The instrument was replaced rather than repaired: it now compares the two
generators, each driven by its own front end — the reference's analyser,
grammar and generator against the Rust's analyser, parser and generator —
with no patching of the reference's generator and no shared state.

**The trees.** The constant folding is fixed, and with it the parser's tree
comparison moved from **101 of 172 to 171 of 172** over 351 997 nodes. The
folding had five defects, all of them in the generator's own files: `+`,
`-` and `*` always produced a real where the reference keeps two integers
an integer; the unary minus always produced a real; `+` never concatenated
strings; `===` and `!==` used the loose comparison; and the conversions did
not match `AsInteger`, `AsReal` and `AsNumber`. The reference folds with
its variant operators, so the folded value keeps their kind.

**The code.** **150 of the 172 scripts agree**, up from 21. Four defects
were in the way, and all of them were in the generator's own files: the
parser's function expression minted an object identity where the reference
holds the context object (94 scripts by themselves); the void constants, whose
children were in the wrong order; the parse errors the Rust reported and the
reference did not; and the constant inline array and dictionary, the `(const)`
form, which is the one a live object is built for. The generator cannot
build a live object, so the image carries the kind, the element count and the
element values, and the side that has the object builds it.

The 22 that still differ do so in the code words, and the proof's residue is
the source positions.

**The proof instrument** — the one that compares the two paths' script
blocks in the real tree, field by field — went from **2 identical, 75
differing and 95 failing** contexts to **2 identical, 170 differing and 0
failing**, and the differing contexts on the scripts it could compare fell
from 5 499 to 2 017.

Three more defects came out of the same shape family. The **sub-type
numbering**: the reference's sub-types *are* the opcodes, and the Rust had
two conflicting numberings, so a member's compound assignment emitted the
wrong opcode and `*=`, `||=`, `++` and `delete` were dropped entirely. The
**image's argument count**, which was the transient call-argument count
rather than the declared one. And the **class's super-class proxy**, which
the class never held, so the image's `super_class_getter` was always -1 and
the proxy was never committed.

And the **buffer overrun** is gone: the namespace committed its count
*after* popping the level, so the frame was too small; it commits before the
pop now.

**The places of the instructions.** The reference's generator passes the
analyser's **read cursor** to every instruction it writes — the place just
past the last token the parser read, not the node's place. The Rust wrote
"no place of its own" for a variable's assignment and for the epilogue a
context's commit adds, and the cause was the shape between the columns: the
`Commands` contract carried no place, so the place the parser was at could
not reach the generator at all.

The shape now: the generator holds the analyser's place as a field, and the
`Commands` contract has one seam for it, which the parser refreshes in the
one function that reads a token. The other direction — the trait's methods
carrying the place — was rejected: it would thread a place through five
calls for one site, where the reference has 61 sites, most of them inside
generator methods, each of which is now a one-word change.

**The end-to-end test.** `crates/tjs/tests/vm_pipeline.rs` runs the lexer,
the parser and the generator over one script and reads the image back
through the shipped compile entry, and compares it with the reference's own
output: the code streams, the constants, the context kinds, the source
positions, and the whole error path — the message, the place and the count
for a missing semicolon and for an unterminated comment. **Eleven tests,
all passing.** The expected values are the reference's, written out literally;
when the Rust disagreed, the test was left red rather than weakened.

**The inline array.** The reference has two forms, and the ordinary one was
never the problem it was taken to be. An ordinary inline array `[a,b,c]`
(`reference/krkr2/cpp/core/tjs2/bison/tjs.y:740-747`) compiles to **runtime
code** (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2553-2596`): the
constant area gets exactly two entries whatever N is — the string `"Array"`
and the integer `0` — and the elements live in the code stream. The Rust
already matched that, and the 171 of 172 proves it.

The **constant** inline array `(const)[a,b]`
(`reference/krkr2/cpp/core/tjs2/bison/tjs.y:796-805`) is different: it
creates a live runtime object and adds the elements through the runtime's
own `add` (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:118-126`),
and the node is a `T_CONSTVAL`, so the constant area holds one entry of kind
object whose value is that live object. **That form needs the object model**,
and it is one script of the corpus.

**The speed.** The generator's own share is **0.0562 s** against the
reference's emission budget of 0.114390 s — **49 %** of it. The whole native
pipeline is 1.70× the reference's (§6.2); §6.4 measures the shipped path
against the reference's own compile path.


### 6.4 The shipped front end, measured against the reference's own

**This is the measurement the port exists to produce**: the shipped entry
against the reference's own compile path, over the same corpus, in one
harness, with the two sides alternating and both at `-O2`. The measured
state is the tree at `c600b0e`; the tree moved to `bcff290` while the run
was in flight, and the change between them is the place fix.

| | median | spread |
|---|---|---|
| the shipped Rust front end — `tjs2_script_compile` and `tjs2_script_free` | **0.193073 s** | 12.9 % |
| the reference's own compile path — `tTJSScriptBlock`, `SetSourceText`, `Parse`, destruction | **0.262668 s** | 8.5 % |

**1.356× — the shipped Rust front end is faster than the reference's own.**
Two quiet ten-round runs gave 1.3563 and 1.3605, with the per-round ratios
between 1.33 and 1.39. Two further runs were disturbed by load from another
build on the host; their ratios (1.3525 and 1.1168) are recorded in the
report rather than dropped.

**What this comparison can no longer be made against.** The reference's own
compile path was a C++ lexer, parser and code generator; that code is gone from
this tree (the C1–C3 columns deleted it), and `tTJSScriptBlock::Parse` now calls
`BuildFromRustImage` (`crates/tjs/cpp/tjs2/tjsScriptBlock.cpp:560`, `:824`),
which compiles with the Rust front end (`tjs2_script_compile`) and then adapts
the image and writes bytecode. So the two numbers above are the record of a state
this tree no longer has, and the 1.356× cannot be re-measured or refuted here.

What can be measured now is the cost of the adapter: `crates/tjs/examples/front_end.rs`
compiles the same decoded text with the bare Rust front end (`tjs::vm::compile`)
and through the compiled VM's entry (`Tjs2Engine::compile_script`, which is Rust
front end + image adaptation + bytecode export). Over the game's 54 scripts
(61 789 lines, 1 722 549 bytes of UTF-8): **89.8 ms against 140.2 ms, 1.56×
(bare : adapted; geometric mean over the 50 rows whose spread admitted a ratio:
1.615, replicated at 1.534 and 1.562)**. That is the price of the export path, not
a front-end comparison — there is only one front end left.**Where the time goes on the Rust side.**

| | share |
|---|---|
| the analyser | 14.9 % |
| the parser | 49.2 % |
| the generator | 31.0 % |
| the image and the line table the shipped entry adds | **4.9 %** |

The shipped entry is 1.035–1.051× the piece-wise front end, so **the work
the shipped path adds is not worth working on** — the parser and the
generator are. The entry's throughput is **890.9 scripts/s** and
3 089 242 tokens/s, which is 6.7× the cost of its own lexing.

**The published absolute number does not reproduce, and the record says so.**
The corpus worker's own binary, run on this machine beside the benchmark,
gives 0.1676–0.1849 s for the piece-wise front end, not the 0.158517 s of
§6.2. The C++ side reproduces: 0.269762 s there, 0.262668 s here. **The
ratio carries over; the absolute Rust number does not**, and §6.2's 1.70×
should be read as the ratio it was, not as a number to reuse.

**The controls.**

* The two sides read the same text: **0 of the 172 scripts differ** in their
  token count.
* An A/A run of the harness against itself gives 1.001–1.011.
* The clock costs 49 ns a reading.
* **Sensitivity:** the same harness against the vendored C++ rebuilt at
  `-O0` moves the ratio from 1.36 to 8.65 — the instrument would have seen a
  large change.
* Sampling the C++ side by `perf`: the grammar 16 %, the generator 10 %,
  the analyser 13 %.

**A trap for the integration.** The reference keeps the `@if`/`@set`
conditional-compilation values **in the engine**. The shipped entry takes
them and hands them back, and until the harness carried them the two sides
compiled *different text* — 596 450 tokens against 594 782. With them
carried, both sides read the same 596 450 tokens, script for script, which
is the strongest control in the harness. **The host that wires the entry in
must carry them**, or it will compile blocks the reference skips.

**What the number does not say.** The generator agrees with the reference in
only 21 of the 172 scripts, so this compares two *different* front ends'
speed, not two front ends producing the same output. The Rust side also
fails on `system/mainwindow.tjs`, the `(const)` form, and so does
slightly less work there.

---

### 6.5 The runtime's value layer (R1) — the harness lives in the tree

**Status: landed.** `crates/tjs/src/vm/runtime/`; the page is
[`code/tjs/runtime.md`](code/tjs/runtime.md).

**Method.** Unlike §6.1–§6.4, this harness is in the tree and reproducible:
`crates/tjs/src/vm/runtime/bench.rs` (the Rust twin) against
`crates/tjs/cpp/value_bench.cpp` (a shim over the vendored primitives), one
`extern "C"` entry per primitive, the same inputs on both sides, and each loop
feeding a checksum written through an out-parameter so neither side can be
optimised into measuring nothing. The corpora are built outside the timed
region, one warm-up pass per side is discarded, and the best of three measured
passes is reported. Both sides run at `-O2`: the vendored tree's `TJS2_OPT`
default, against `CARGO_PROFILE_RELEASE_OPT_LEVEL=2`. The table prints the two
sides' checksums beside the times, because a row whose sides disagree is not a
measurement — every row below says `same`.

```sh
CARGO_PROFILE_RELEASE_OPT_LEVEL=2 \\
    cargo test -p tjs --release --lib vm::runtime::bench -- --ignored --nocapture
```

**The machine.** Load 1.04 with a runqueue of 0 and 82 % idle on 12 CPUs. The
load average on this host carries desktop and mount traffic, so the runqueue and
the idle share are reported with it: what a single-threaded benchmark needs is
an idle CPU, not a small load figure. Between runs the vendored column moves by
up to about 10 % in absolute nanoseconds while a ratio holds to about 2 %, so a
ratio within a few percent of 1.0 is a wash and not a win.

| primitive | vendored ns | Rust ns | ratio |
|---|---|---|---|
| string concatenation | 60.5 | 22.0 | 0.364 |
| string construction | 27.3 | 18.9 | 0.694 |
| string comparison | 5.51 | 3.39 | 0.616 |
| member hash | 7.73 | 7.33 | 0.948 |
| string escape | 431.8 | 112.6 | 0.261 |
| text to number | 101.7 | 33.7 | 0.331 |
| number to text | 90.0 | 83.9 | 0.932 |
| table insert, 16 384 keys | 1 050.2 | 726.9 | 0.692 |
| table find, 16 384 keys | 1 017.3 | 780.0 | 0.767 |
| table remove, 16 384 keys | 1 059.1 | 734.9 | 0.694 |
| table insert, 512 keys | 45.1 | 24.2 | 0.537 |
| table find, 512 keys | 23.3 | 21.2 | 0.908 |
| table remove, 512 keys | 44.9 | 25.6 | 0.571 |

**What each row is.** The table's two sizes are the two shapes it is used in: a
big class's member map (512 keys) and a dictionary (16 384 keys). The two sides
no longer do equal work at those sizes: the vendored table keeps 64 buckets for
every size, while this one doubles its array at a load of one half, so past a
few hundred keys the vendored side walks chains of about 256 and this side walks
chains of about 5. The row measures the cost each table pays at that size — the
16 384 rows are therefore not a like-for-like comparison and their numbers below
predate the growth. Concatenation and construction
are one allocation each now: the original's short string comes out of a pool
slot, which is the one place it has a structural advantage and the port still
wins. Comparison lowers to a vectorised slice compare where the original walks
unit by unit. **The member hash row is the control** — the same algorithm on
both sides, so it must come out near 1.0, and it decides the member enumeration
order a script can see. Escaping writes into one sized buffer where the original
appends per unit. Reading a number beats the original's per-unit string build.
Writing a real goes through the shortest round-trip form when that form is
exactly the fifteen-digit rounding (see the module page), and through the exact
big-integer path when it is a sixteen- or seventeen-digit value or a subnormal.

**What the rows do not say.**

* The checksum reads are cheaper on this side — an out-of-line `GetLen()`
  against an inlined slice length, a couple of nanoseconds *against* the
  vendored side. A ratio within a few percent of 1.0 is therefore a wash.
* The table's allocation policy is measured as it is: the original allocates an
  element per insertion, this side keeps an arena and reuses its slots. That is
  a design difference, not a harness artefact, and it is one of the reasons the
  table rows moved.
* Both sides chain a hit in the same bucket, compare the same hash first and
  walk the same average chain length; the order within a chain differs and is
  not observable.
* `TJS2_OPT=-O3` is the second opinion, holding both sides at one level rather
  than at each side's own shipped level.
* **These are primitives, not a frame.** The value layer is the first part of
  the runtime column, so this is not a claim that a game runs faster. It is the
  claim the column's bar makes: each primitive that will be used is faster than
  the one it replaces, on the same work, measured rather than assumed.

**What has been cut over since.** The text-to-number rule stopped being a
comparison: `crates/tjs/cpp/tjs2/tjsNumberParse.cpp` (511 lines) and the
`TJS_strtod` it exported from `tjsConfig.cpp` (183 lines) are **deleted**, the
five callers go through one C entry into `runtime::number`, and the C++ side
keeps no prefix, digit, overflow or whitespace rule at all. The proof is a
recorded one: while both sides existed, the two were compared over 1 047
written texts (every prefix, sign and space rule, both range ends, subnormals,
the exponent mark with no digit) and 300 000 generated ones, on kind, value and
extent — **zero divergences** — and the record is a committed fixture the
permanent check replays with no C++ and no engine in the loop. The row above is
consequently gone from the harness: with the rule on both sides being the same
code, there is nothing left to compare, and the figure stands as the
measurement taken while the vendored rule still existed.

---

### 6.6 The interpreter (C4) — whole scripts on both executors, the harness in the tree

**Status: landed and measured; the baseline is `scripts/fixtures/bench/`.** The harness is
`crates/tjs/examples/bench.rs`, driven by `krkr-gate bench`.

**Method.** §6.1–§6.4 measured the front end and §6.5 the value layer, both
primitive by primitive. This harness measures the interpreter on whole scripts,
run by both executors: the frame, the instruction decode, the opcodes, the
calls, the contexts and the exceptions. Nothing outside the interpreter is in
its numbers — no storage, no image decode, no class registration, no engine
service and no game's data — and the one native call in the corpus
(`Math.floor`) sits in the arithmetic row, which is therefore labelled
`arith+native` and is never read beside the pure-interpreter rows.

The corpus is eight `const` scripts, each a function whose body is a loop of ten
thousand iterations, so one call runs for milliseconds and the clock, the frame
the call lays out and the host call around it are not what a row reports:

| script | what it exercises |
|---|---|
| `arith+native` | an integer accumulator, a real one, and `Math.floor` |
| `compare` | the flag rules: `if`, short-circuit `&&` and `\|\|`, `<`, `<=`, `>`, `>=` |
| `text` | one text built from a number per iteration, and two comparisons |
| `array` | an index written 10 000 times, then read 10 000 times |
| `dictionary` | a key written and read per iteration, over 256 keys |
| `call` | a small function called in the loop |
| `property` | a class instance's member written and read |
| `exception` | a `try`/`catch` entered and left by one throw per iteration |

Three rows per script, and both sides are driven identically:

| row | what it times |
|---|---|
| `compile` | the front end alone (`tjs::vm::compile`) |
| `cold` | one call of the script entry on a fresh engine: compile, build, run the script, then call its body once |
| `hot` | one call of the already-compiled body, on the engine that ran the script |

**The `compile` row is the control, and it is the strongest one here.** Both
executors compile with the same Rust front end, so that row is the *same call*
on both sides: it must come out at 1.0. A run whose `compile` rows are not near
1.0 is a harness fault — the timer, the median, or a host that moved between
the two sides — and its other rows are not read.

**The hot row calls the compiled body on both sides, and the reason is the
cache.** `EngineCore::run` keeps the block it compiled, filed under the block's
name and the text it was compiled from:
`crates/tjs/src/vm/runtime/engine_core.rs:212-217` builds the answer from the
stored block and `:219` returns it, before the `compile` at `:222`, so a second
`run` of the same text compiles nothing. The vendored script entry keeps no
such block: `crates/tjs/cpp/tjs2/tjsScriptCache.cpp:36-71` binds a
`new tTJSScriptBlock` on every call (`:41`, `:59`) and compiles through
`SetText` (`:46`, `:64`), and the comment at `:40` says it — only
`EvalExpression` consults the block cache, through `Cache.FindAndTouchWithHash`
(`:103`, `:166`), and only when it is given no name. A repeated `exec_script`
therefore recompiles the text, so timing it would put a compile in one column
and not the other. The entry that re-executes a compiled block without
compiling — the only one either side has — is a call of the compiled value, so
both sides compile once and the row then calls the retained `vmTarget`: a call
of `Tjs2Engine::call_detached` and of `EngineCore::call_value`, the function
read off the global object once on each side. The harness measures the
difference as well as stating it: a run ends with the compile counts of two runs
of the same text — one then none on the Rust side, one then one on the vendored
side.

The two sides are timed in turn inside every repetition, one warm-up pass per
side is discarded, and a row reports the median of seven repetitions. A hot
repetition is five calls of the body and the row reports their mean. Each row
also compares the number the two sides answered: a row whose sides did
different work is marked `DIFFER`, and its ratio measures two different
scripts. The harness prints the machine-readable table
(`name<TAB>cpp_ns<TAB>rust_ns<TAB>ratio`, with `#` comment lines) and a
formatted summary.

**The command.**

```sh
uv run --project scripts krkr-gate bench --report docs/perf-bench.md
```

A release build is part of the measurement: the vendored tree's optimisation
level follows the profile (`TJS2_OPT` overrides it), and a debug build measures
two things nobody runs. The harness opens no window and needs no display and no
GPU. It prints the host's load average beside every table, because a load above
about four makes a number a report of the machine; a run is kept only from an
idle host, and the load is reported with the numbers.

**What the rows will not say.** The corpus is synthetic and small, and it is
strictly the interpreter: a row says what one executor pays to run a script of
that shape, not what a title's frame costs (§2, §3 and §11 measure that), and
not what storage, decode or the natives cost apart from the one call in
`arith+native`. It also does not separate the parts inside a call — the frame
layout, the instruction decode, the member table — the way §6.5 does for the
value layer; a row that moves says a script of that shape got faster or slower,
and the primitive-level harness is where the cause is looked for.

---

### 6.7 The dispatch was never the problem: the value layer's calling convention was

**Status: landed and measured.** The rows below are the corpus of §6.6.

A dispatch in this interpreter is ~13 ns against the engine's ~3.6 ns, and the
obvious reading — too many instructions per dispatch, too many dispatches per
loop — is wrong, twice measured:

* **The instruction count does not predict the time.** A whole extra dispatch
  injected into a loop costs 2.7 ns; deleting 18 instructions per iteration
  costs zero. The loop has slack, and removing work just fills it.
* **The dispatch mechanism is not the cost.** The tag jump table mispredicts
  0.028 times per iteration (1 in 36) and the run has 7 633 L1i misses. IPC
  was 1.81 before the changes below and 2.00 after, with the instruction count
  flat.

What a dispatch *is* — the static counts of the four instructions a
ten-thousand-iteration loop runs, read off the real path in a debugger — shows
where the fat actually is:

| fused instruction | instructions | what it does |
|---|---:|---|
| `ConstLessJumpIfNotFlag` | 106 | the loop-head test |
| `CopyOperateReg` | 145 | a copy and the operator it feeds |
| `StepRegUpJump` | 87 | the step and the back edge |
| `Copy` | 46 | one copy |

The cost is one **register update**, about 66 cycles for `i = i + 1`:
load the slot → compute through a stack temporary → store the tag → reload the
tag → reload the payload → call the drop glue → store. Three causes, all in
the value layer rather than in the interpreter:

1. `Result<Variant, Unwind>` is larger than a `Variant`, so every fallible
   value operation returned through a memory temporary (sret).
2. Every register write called **out-of-line drop glue**, which first loads
   the old tag, on the loop-carried chain.
3. The arithmetic paths rebuilt values byte by byte from stack temps.

The changes, each its own same-window A/B on `rust_ns`:

| change | effect |
|---|---|
| register window handed to the loop once; a store writes before it drops | locals −9.3%, dictionary −8.0%, parsenum −8.0%, array −7.8%, property −7.0% |
| hot value operations inline, `Option<Variant>` fast path, no sret | locals −10.3%, parsenum −6.9%, compare −5.2%, array/call −4.8% |
| one copy of the comparison rule; compare dispatch calls out to nothing | compare −3.1%, rest inside layout noise |
| a plain value schedules no drop (`forget` in `clear`/`release_handle`) | 25 drop-glue branches in `execute` → 0; per-write static count 16 → 12 and 29 → 25 |

Across the batch `locals` went 562 → ~420 µs (−25%) and the instruction count
per dispatch 71 → 56.

**The lesson to keep.** Reducing the dispatch count is not a win by itself:
fusion of the same loop took it from six dispatches an iteration to four
(−33% dispatches) and the time fell 5.9%, because the two removed were the
cheapest. Measure cycles per register update, not instructions per dispatch,
and check the value layer's calling convention before touching the loop. The
one shape that would make a dispatch genuinely cheaper — threading the
dispatches through the stream, or a register window in registers — is the one
this project's rules exclude (no inline asm, no per-architecture `cfg`).## 7. The render path

### 7.1 The dirty region: a pixel write must not re-upload the whole image

**Landed** — `313ed28`, 2026-11-11.

**What was wrong.** The bitmap state carried two ways to say "these pixels
changed": the whole bitmap, and a rectangle. The writers picked the first
one for writes that touch a known rectangle — a single-pixel write marked
the whole image.

**What it cost.** The frame's upload sends the marked region alone. With
the whole bitmap marked, a full-screen layer written per frame sent
**8.3 MB** where the write had changed **4 bytes**. The 8.3 MB is the
layer's own size (1920×1080×4) and the upload volume the path would send;
it is not a measured frame time.

**What changed.** The rule is now uniform: *a write that touches a known
rectangle marks that rectangle; a write that rewrites the whole image marks
the whole image.* Thirty sites across the engine and the compat layer
follow it: the four pinned pixel writes, the fill family, the tone
operations, the blur, the polygon and stroke writers, the glyph blit, and
the four sites that overrode a good region with a whole mark.

The marked region is a **conservative bounding rectangle** — the box that
covers the pixels written, not the set of them. Two distant pixels in one
frame mark the box between them; that is the existing rule of
`mark_dirty_rect`, not a new one.

**The evidence.** Five tests in `crates/engine/tests/layer_ops.rs` and five
in `crates/compat/tests/dirty_region.rs`: a fill, a clipped fill, a tone
operation, a rectangle fill and a blur each mark exactly the rectangle they
wrote; a single-pixel write marks one pixel; a write outside the image
marks nothing.

The report is `/tmp/dirty-region/REPORT.md`.

### 7.2 The two divergences between the CPU and the GPU, and what closed them

**(a) The Photoshop mix arithmetic — closed, and the old claim was wrong.**

The reference's Photoshop mix is a **word-wide** operation: a subtraction
borrows out of the blue lane into the red one, and the addition of the
destination carries back into it. A per-lane formula cannot reproduce a
borrow, so the shared blend table (`crates/platform/render/src/blend.rs`) was
measured against the reference's own compiled kernels and reported to differ
on 0.68 % of the vectors.

That 0.68 % was **the audit's own model**: it masked the shifted product
before adding the destination, which drops the carry that crosses from the
blue lane into the red one. The borrow and the carry cancel, so the
per-channel mix *is* the packed mix's result.

**Method.** The reference's own kernels, compiled from
`reference/krkr2/cpp/core/visual/gl/blend_functor_c.h` and called through
their real entry points (`ps_alpha_blend_func()` and the rest), against the
shared table, against the rasterizer's word-wide path, and against the
audit's model — over 16 modes x 9 295 104 vectors, the red lane and the
carrying blue lane swept over their whole ranges on both sides of the
borrow threshold, the extremes in every lane, and the whole weight range.

**148 721 664 comparisons, no difference.** The audit's model reproduces its
own 0.695 %, and the reference's kernel agrees with the table on the audit's
two example vectors.

The rasterizer's duplicated word-wide kernels are therefore deleted: it
reads the shared table now, so the two paths cannot drift. Its output does
not change — its word-wide path and the table agree on every vector of that
sweep.

**(b) The sampling filter — closed.**

The reference's default stretch is the **nearest** copy
(`reference/krkr2/cpp/core/visual/RenderManager.cpp:2902`, `:3191-3226`;
`reference/krkr2/cpp/core/visual/tvpgl.cpp:8577-8606`, the floor
convention), and the **CPU rasterizer samples nearest**. The **Vulkan scene
sampler was `LINEAR`**, so a magnified or minified layer was a different
image on the two paths.

The scene sampler takes the **nearest source texel** now
(`crates/platform/render/src/vulkan/pipelines.rs`, `create_sampler`). The
destination-dependent program blends per destination texel and reads the
destination through the same sampler, so it cannot read an interpolation of
the destination's bytes.

**This is a visible change**: a magnified layer is blocky on the GPU, and a
minified one aliases. It is the reference's **software-path** behaviour, and
the port follows it because that is what a script's `getPixel` reads. The
reference's own **OpenGL** path filters linearly
(`reference/krkr2/cpp/core/visual/RenderManager_ogl.cpp:879-887`,
`:1203-1204`, `:2325-2326`), so the port deliberately differs from the
reference's graphics path and matches its software path.

### 7.3 The GPU gap inventory, and what the game's own code reaches

**Method.** The inventory is a read of the render layer's own surface
(`crates/platform/render/src/lib.rs` and the Vulkan backend): every action
the engine can ask for, and what the Vulkan path answers. What the game
reaches is a scan of the game's own entries: the `.tjs` entries extracted
from the archives and converted from UTF-16LE, and the scenario entries
scanned with token-only searches.

**Twelve gaps**, of which eleven are refusals (`RenderError::Unsupported`)
and one is a correctness gap:

| | gap |
|---|---|
| G1 | a destination-dependent blend in an **offscreen** target — the target has no copy of the destination |
| G2 | a destination-dependent blend with a **solid** payload or the **effect** program |
| G3 | a **mask clip** (both backends) |
| G4 | a **GPU glyph run** (both backends) |
| G5 | an **effect draw** on the CPU rasterizer — the GPU is the only path |
| G6 | an **effect pipeline** on the null backend |
| G7 | an effect program with a **destination-dependent blend** |
| G8 | an effect program with a **non-`UnitQuad`** vertex layout |
| G9 | an effect sampler kind outside the three supported |
| G10 | `install_presented_frame_slot` on Vulkan |
| G11 | `begin_render_state` without a display handle on Linux |
| G12 | the **arithmetic** of the destination-dependent blend (§7.2a) — the one that is not a refusal |

**The game's own code reaches none of them.** The render tree the game
builds is made of `SourceOver`, `Replace` and `AddAlpha` nodes with
rectangle clips and ordinary textures, and every one of those has a
fixed-function Vulkan pipeline. The game asks for no destination-dependent
blend in the render tree — its one `operateRect(…, omPsOverlay)` is a CPU
pixel operation — no mask clip and no glyph run, and its only transition
kind is `crossfade`, which has a GPU program.

**Inferred from that:** the gaps are the boundaries of the Vulkan path, not
of this title's workload. A title that did use a destination-dependent blend
would meet G1 and G2 on the first offscreen target it drew.

---

## 8. The workload: the pixel audit

**Method.** The game's own entries — the 175 `.tjs` files and the 28 `.func`
entries of the script corpus, and the 134 scenario entries — searched for
`getPixel`, `setPixel`, `copyPixels` and `.pixels`.

**Zero hits in the scripts. Zero in the scenarios.** The title never
reaches a single pixel through the script API.

**What that says about the workload (inferred):** it is **decode, blit and
alpha-composite**. Nothing in the title reads or writes individual pixels,
so the per-pixel script paths are not on its hot path, and a measurement of
this title is a measurement of the decode and the compositing, not of the
pixel accessors.

**The caution every such audit needs.** A byte-level search for an ASCII
identifier over this game's entries returns **zero** — not because the
identifier is absent, but because the entries are not ASCII: they are
**UTF-16LE, Shift-JIS or PSB containers**. An audit over this corpus must
state its decoding step and print a **coverage figure beside its hit
count**. A zero over the raw bytes is a statement about the encoding, not
about the code.

---

## 9. The GPU path: one landed, one in flight

**The GPU-first fallback policy — landed** (`86972ab`, 2026-11-11). If the
GPU becomes the primary path and the CPU the fallback, the decision is made
**once per subtree, in L2**, and never per node: a subtree's nodes blend
against each other, so a subtree split between the two paths would break
that order. The backend's capability is read once at engine construction and
carried on the scene; a subtree the GPU cannot draw is composited on the
CPU and handed to the GPU as **one texture** — the cache bitmap a
whole-subtree transition already uses, so the projection needed no change.
The rule is published under one name in the render crate and delegates to
the blend mode's own predicate, so the modes are listed once.

On this workload no subtree fallback is triggered: the game's scene is made
of the three blend modes that have fixed-function pipelines (§7.3).

**The headless Vulkan device — in flight.** The logical device's lifetime is
being separated from the presentation surface's, so the GPU path is usable —
and measurable — on a host with a GPU and no display: a render state without
a surface renders into offscreen targets and reads them back, and the CPU and
the GPU can then be compared on one scene with no window anywhere. The change
is in the tree and has not passed the gate yet (its gate run failed on
clippy); the worker reports it as **not compiled**
(`/tmp/headless-vulkan/REPORT.md`). No number from it is on this page yet.

---
---

## 10. The per-frame work

Two of the three ranked per-frame hotspots are closed. Both were the same
shape: a count that a flat container had to be asked for by walking it.

### 10.1 The timer's capacity clamp

The capacity clamp on a firing timer asked how many `onTimer` posts that
timer still had queued, and it got the answer by filtering the frame's whole
post queue: O(P) per fire, so a frame that fires a thousand timers paid a
million post reads.

The queue keeps the count as an index now, maintained at the three points
where the queue changes — a push, a timer's posts being dropped, the drain —
and every mutation of the queue and the index lives inside the one type that
owns them, so the two cannot drift.

**Measured on the two shapes alone**, 200 frames per point, the same post
layout and the same push and drain order:

| timers | the scan per fire | the index per fire | |
|---|---|---|---|
| 1 000 | 0.151 ms/frame | 0.043 ms/frame | 3.5x |
| 2 000 | 0.603 ms/frame | 0.121 ms/frame | 5.0x |
| 4 000 | 2.464 ms/frame | 0.258 ms/frame | 9.6x |
| 8 000 | 10.319 ms/frame | 0.560 ms/frame | 18.4x |

The old shape grows fourfold per doubling and the new one twofold.

### 10.2 The async trigger's pending fires

The pending fires were held in one flat vector, and every removal walked it
to find the fires of one trigger: O(P) per removal, so the frame's trigger
and cleanup path was quadratic in the number of pending fires.

The queue is a vector of slots now — a dropped fire leaves its slot empty,
the tombstone idiom the compatibility layer already uses for
`System.addContinuousHandler` — and each trigger reaches its own slots
through a chain of slot positions.

**Measured on the two shapes alone**, 100 frames per point:

| triggers | the walk per removal | the chain per removal | |
|---|---|---|---|
| 500 | 9.413 ms/frame | 1.606 ms/frame | 5.9x |
| 1 000 | 35.847 ms/frame | 3.251 ms/frame | 11.0x |
| 2 000 | 146.761 ms/frame | 6.562 ms/frame | 22.4x |
| 4 000 | 609.090 ms/frame | 15.800 ms/frame | 38.5x |

### 10.3 A deadlock in the shared archive read

While measuring the startup, the engine's storage suite hung: the two
shared-read tests never finished. The shared archive range elects one reader
and the callers that arrive while it is being read wait for it — and the
election's lock was held across the read that follows, so the reader
re-locked a mutex it still held in order to publish the result and deadlocked
against itself, while every other worker blocked on that mutex.

The election is taken in a scope of its own now. The two tests finish in
0.01 s.

The two measurements above are of the two shapes in isolation, not of the
game: they say what the shape costs, and the shape is what changed.
## 11. The gameplay frame times

### 11.1 Two corrections before any number means anything

The first gameplay measurement said the 1% low was **889 ms** - 1.1 fps - and
that the engine was far from a playable frame rate. It was a **debug build**.
In release the same run, on the same machine, says:

| | the debug build | the release build |
|---|---:|---:|
| p50 | 2.27 ms | 3.18 ms |
| p90 | - | 3.28 ms |
| p99 | 651.72 ms | **4.97 ms** |
| the 1% low | 888.70 ms (1.1 fps) | **35.92 ms (27.8 fps)** |
| the worst | 1 714.67 ms | 294.87 ms |
| the frames over 33 ms | 289 | **9** |
| the frames over 100 ms | 151 | **3** |

So the tail is not a steady cost: **nine frames of 3 000** carry the whole
deficit. Every figure in this section is a release number, and every
measurement states the load average it was taken under - a load above about
four invalidates a timing.

The second correction is the backend. The gameplay harness builds its host
with `HostConfig::headless()`, which is the **null** backend, and the null
backend's `supports_effect_pipelines()` is false
(`crates/platform/render/src/null.rs:77`). The engine logs it once per run:

```
transitions: this backend cannot run effect pipelines; the display bitmap is blended on the CPU
```

The Vulkan backend's is true (`crates/platform/render/src/vulkan/mod.rs:181`),
so on the shipping backend the transition's cross-fade is a shader draw
through the effect pipeline - and the CPU cross-fade the null backend pays is
**not** part of the shipping path. The null backend's numbers are the
comparable baseline; they are not the shipping numbers.

### 11.2 The slow frames' statistics

The engine logs one line per slow frame. The script that reads the log
(`/tmp/pi-patches/slow-frame-stats/slow_frame_stats.py`) has to get the
nesting right: `host.total` **is** the frame's cost, `vm.tick` is inside it,
and `phases.body` is the **sum** of the five poll phases - so `async` and
`frame_tail` are inside `body` and must not be added to it again.

Of the 2 941 slow frames logged in a 3 000-frame run, **2 919 are the run
idling at the end** (every phase zero) and **22 did real work**:

| the frame's cost | the polls inside its body |
|---:|---|
| **294.9 ms** | async=210.0 frame_tail=78.2 |
| **170.7 ms** | async=168.5 |
| **118.3 ms** | frame_tail=113.1 |
| 79.3 / 73.2 / 67.6 ms | frame_tail=67.6 / 69.3 / 66.1 |
| 37.3 / 36.2 ms | async=30.8 / 32.3 |

The aggregate over those 22 frames:

| | the cost | the share |
|---|---:|---:|
| the VM tick | 892.9 ms | **95.0 %** |
| - the async poll (the conductor's `onFire`) | 457.2 ms | 48.7 % |
| - the frame tail (the transitions) | 433.1 ms | 46.1 % |
| the host outside the tick | 46.8 ms | 5.0 % |

The tail is therefore **half script work and half the transition's own**.
The script half cannot be skipped - the reference does the same work in the
same place - so only the engine work it triggers can be reduced.

### 11.3 The blend family

Every per-pixel blend was 67-420x over the memory floor: a row copy costs
**0.11 ns per pixel**, the copy kernel **7.98**, the alpha source-over the
game uses **9.15**, the Photoshop soft light **38.67**.

The dominant cost was not the arithmetic but the **dispatch**: a 35-arm
`match kernel` inside the pixel loop, not inlined, with the destination
pixel spilled to a stack slot and read back for every pixel. The proof is
the copy kernel - almost no arithmetic - at 7.48 ns per pixel against
**1.29** for the same loop without a kernel.

With each mode's arithmetic a type of its own, the row loop monomorphised
and the mode resolved once per row:

| the kernel | before | after | |
|---|---:|---:|---:|
| mode 1 (the copy) | 7.98 | **0.14** | 55x |
| **mode 2 (the alpha source-over)** | 9.15 | **2.45** | **3.74x** |
| mode 3 / 4 / 5 | 10.2 / 10.2 / 8.25 | 1.86 / 1.86 / 1.39 | 5.5-6.0x |
| modes 13-17, 24-28 | 9.0-9.4 | 1.89-2.76 | 3.4-4.8x |
| modes 18 / 19 | 11.3 | 3.73 / 3.44 | 3.1-3.3x |
| **mode 20 (the soft light)** | 38.67 | **2.79** | **13.8x** |
| modes 21 / 22 / 23 | 10.1-10.7 | 1.95-3.03 | 3.5-5.2x |
| **the operate_rect median** | | | **3.55x** |

A 1280x960 mode-2 draw: **11.7 ms -> 3.2 ms**. The stretch modes, which the
row pass had made 5-18 % *slower*, are **1.31x faster** than they were -
inlining the monomorphised kernel into the float resample spilled registers,
so the resampling path has its own row loop with the blend kept out of line.

Two block cases are byte-exact and skip the tables - a wholly opaque source
has the same weight at every destination alpha, and a wholly transparent
source leaves the destination alone where its alpha is not zero:

| mode 2, a 1280x960 area | without the block pass | with it |
|---|---:|---:|
| an opaque source | 2.42 ns/px | **0.59 ns/px - 4.1x** |
| a transparent source | 2.39 ns/px | **0.40 ns/px - 6.0x** |
| a mixed source | 2.50 ns/px | 2.40 ns/px |

The game's layers are mostly opaque backgrounds or fully transparent, so the
hot path should land near the block numbers rather than 2.45.

### 11.4 What the composite actually costs

The blend is **not** the composite's cost. Measured inside one run (the
absolute numbers were taken under a load of 131 and are not trustworthy; the
ratios, measured in the same run, are):

| | the cost per endpoint per tick |
|---|---:|
| the composite | 27-85 ms |
| the blend inside it | 0.24-3.4 ms |
| a composite that hits the cache | **0.05-0.08 ms** |

So the composite's own work - the backdrop fill over the whole plane and the
draws - is the bulk of it, and a cache hit is three orders of magnitude
cheaper than a composite.

### 11.5 One composite per endpoint per frame, over the whole plane

The endpoint subtrees are composited **once per endpoint per transition
frame** - nine composites over 6 000 frames - with a cache hit between them.
That is already the reference's shape: the reference completes each endpoint
once per frame (`reference/krkr2/cpp/core/visual/LayerIntf.cpp:6431,6435`)
and re-composites only when the recalc region is not empty
(`:7734,:7736-7748`).

**Two earlier readings of this were wrong, and both are withdrawn.**

*"The game rewrites the endpoint images in full every frame."* An artifact:
a clean bitmap has no dirty region, and the probe read that as dirty. The
first transition's 31 endpoint images were byte-identical between two steps,
and in the second exactly one changed - the motion player's target.

*"Four composites of one subtree per frame, three of them byte-identical."*
Also wrong: the count came from dividing the content's generation delta by
two, and the delta is +8 per composite - the backdrop fill's write (+1), the
dirty mark (+1) and one `mark_dirty_rect` per draw (six draws, +6). Eight is
**one** composite.

**The remaining difference is the area, not the frequency.** The reference
redraws the changed rect; the composite here redraws the **whole 1280x960
plane** every time. Measured on the real game in release, at a load of
3.2-3.6:

| | the cost |
|---|---:|
| a composite | **22-30 ms** |
| the blend inside it | 0.10-3.7 ms |
| a cache hit | 0.01-0.05 ms |

So the blend is a small part of the composite: the backdrop fill over the
whole plane and every draw are the rest. The region is the win - the
reference's `CacheRecalcRegion` (`LayerIntf.h:963-965`), filled from the
changed rectangles (`LayerIntf.cpp:6254,6285,6329`) and reconstructed alone
(`:7737-7748`).

The shape's weak point is real and named: the cache's own output feeds back
into its own validity check, through the `live_subtree_cache` branch of the
content signature (`crates/engine/src/layer_ops.rs`), which adds the cache
bitmap's generation - the composite's own output - to the signature of every
ancestor that draws the cache. This game does not exercise it: the endpoints
are the only cached layers, the destination's cache slot holds the
transition's display, and the source's only ancestor is not cached.

### 11.6 The shipping measurement: the Vulkan backend, the delta clock

**The harness's clock was wrong, and it made every earlier frame-time number
mean something else.** The harness handed the engine the time since the run
**started** as the frame's `dt`, and the engine adds that to its clock every
frame - so the whole elapsed time's worth of timers fired in every frame and
the scenario ran ahead of the wall clock. The frames measured the scenario's
work, not the game at its real rate. The harness now hands the engine the
frame's own gap; `KRKR_FRAME_CLOCK=cumulative` restores the fast-forward
workload. Every frame-time number before this section is the fast-forward
one.

**The Vulkan backend, the real game, 1920x1080, 3 000 frames** (the load was
3.62 before the run and 5.54 after - mildly loaded, so the median is
trustworthy and the tail is to be repeated):

| the measure | p50 | p90 | p99 | the 1% low | the worst |
|---|---:|---:|---:|---:|---:|
| **the frame gap** (what the display shows) | 16.68 ms | 16.80 ms | 18.66 ms | **41.44 ms (24.1 fps)** | 286.06 ms |
| **the engine's own work** | **0.28 ms** | 0.37 ms | 4.26 ms | **30.30 ms (33.0 fps)** | 286.04 ms |
| the platform's wait | 16.41 ms | 16.46 ms | 17.86 ms | 18.45 ms | |

**The game holds 60 fps on the Vulkan path.** The frame gap's median is
16.68 ms - the display's cadence - and the engine's own work at the median
is **0.28 ms**; the platform's wait is 16.41 ms, so the engine is not the
bottleneck in the steady state at all.

The two 1% lows differ because they measure different things, and the
difference is the whole remaining story:

  * the **engine's own work** has a 1% low of **30.30 ms - 33.0 fps**, above
    the 30 fps target;
  * the **frame gap** has a 1% low of **41.44 ms - 24.1 fps**, because seven
    frames took long enough to **miss a vsync**: a frame that should have
    landed at 16.7 ms landed at 33-50 ms instead.

So the deficit is not a steady cost. It is **seven frames** whose engine work
exceeded the vsync interval, and two frames over 100 ms - and the worst
frame (286 ms) is the same one the null backend shows, so it is engine work
and not presentation.

**The null backend, the same workload, 6 000 frames** (the load was 5.59
before the run):

| | the value |
|---|---:|
| p50 | 0.00 ms (the frames idle between the game's events) |
| p90 | 2.70 ms |
| p99 | 10.90 ms |
| **the 1% low** | **24.90 ms (40.2 fps)** |
| the worst | 264.04 ms |
| the frames over 33 ms | 5 |
| the frames over 100 ms | 2 |

The engine's own work is therefore **at or above the 30 fps target on both
backends**, and the remaining deficit is the handful of frames that miss a
vsync - which is what the region composite and the text measurement are
for.

### 11.7 The logical screen is the surface

The VM's logical screen - the window's client size, the primary layer's
size, and what `System.screenWidth` reports - is now **1920x1080**, the
renderer's surface size, so the mapping between them is the identity and
nothing is scaled on the way out. The game sets no window size of its own
(no `setSize`, `screenWidth` or `windowHeight` in the extracted corpus), so
the default is the game's logical resolution.

The plane the composite redraws is now 2.25x the area it was, which is what
makes the region worth landing: a whole-plane redraw at 1920x1080 is exactly
what the region removes.

### 11.8 The scene change: the route, the cost, and what is not measured

**The title page is a KAG scene with a column of buttons on the left of the
window**, and the game answers to the clicks at x = 165:

| the click | the scenario the game loaded |
|---|---|
| `(165, 1095)` | `option.ks` - the settings page |
| `(165, 992)` | `extra.ks` - the extra scene |
| `(165, 732)` | `load.ks` - the save-data screen |

The harness's `--scene` option names those three and the text-advancing one
(`scenario`, the middle of the screen), so a run is meant to cross a scene
boundary - the case the game is worst at, and the one a text-advancing run
never reaches.

**What the measurement shows is that the route does not arrive.** The logical
screen is 1920x1080 now, and the click at `(165, 1095)` is 15 pixels below its
bottom edge, so it cannot reach a button. The runs confirm it: the
`--scene settings` run loads `autoskipmark.asd -> first.ks -> custom.ks` and
never `option.ks`. **Every "title to settings" number measured so far is the
text route's number under another name**, and this section's earlier figures
were debug-build figures of that same path. The positions have to be read off
the title page and made relative to the logical screen before the case is
measured at all.

**The text route is measured, and it is a release measurement.** The Vulkan
backend, the 60 fps pacing, the delta clock, the real game, 3 600 frames, the
click at 12 000 ms and then every 1 000 ms; the load during the run was max
0.87 and mean 1.68, so the machine was quiet.

| the measure | p50 | p90 | p99 | the 1% low | the worst |
|---|---:|---:|---:|---:|---:|
| the frame gap | 16.68 ms | 16.74 ms | 17.18 ms | **31.57 ms (31.7 fps)** | 152.54 ms |
| the engine's own work | 0.26 ms | 0.35 ms | 3.60 ms | **21.57 ms (46.4 fps)** | 152.53 ms |

8 frames took over 33 ms and 2 took over 100 ms; the platform's wait never
exceeded 16.86 ms, so the pacing is the platform's and the tail is the
engine's. The frames over 33 ms carry 653 ms in total.

**Against the same route before the audio and the draw-list work**, the
release numbers moved like this:

| | before | after |
|---|---:|---:|
| the engine's 1% low | 33.00 ms (30.3 fps) | **21.57 ms (46.4 fps)** |
| the engine's worst | 253.03 ms (4.0 fps) | **152.53 ms (6.6 fps)** |
| the engine's mean | 0.95 ms | **0.54 ms** |
| the engine's p90 | 1.36 ms | **0.35 ms** |
| the frame gap's 1% low | 38.28 ms (26.1 fps) | **31.57 ms (31.7 fps)** |

**The shape behind the tail.** The transition resolves its two endpoints on
the CPU before the backend is consulted:
`transition_sources_subtree`
(`crates/compat/src/natives/visual/layer/transitions.rs:1535`) calls
`render_layer_subtree` for the destination and for the source - the whole
subtree of each, composited into a content bitmap - and only then asks for the
effect draw. The reference does not do this. The destination is drawn live into
the transition's drawable (`reference/krkr2/cpp/core/visual/LayerIntf.cpp:7148-7149`),
and the source is the source layer's **cache**, read through
`Complete(destrect)` (`:8186-8199`) - the incrementally maintained cache, which
reconstructs only the changed region (`:7673-7748`). The reference's
per-tick transition cost is therefore the blend alone, and the GPU path moves
the *drawing*, not the blend
(`reference/krkr2/cpp/core/visual/TransIntf.cpp:584-612`).

The region's shape is what makes our endpoint composite a region
reconstruction rather than a whole-plane one, and the transition's source is
the step after it: the source's cache read, the way the reference reads it.

**Open:** the route has to reach the settings page before the scene change
can be measured, and the measurement has to be repeated on the real scene
before it means anything against the target. **The route arrives now**
(§13.1): the click is the one the game's own layout gives.

## 12. The motion player's draw list on the GPU: what the measurement says

The pose is a per-frame draw list the engine owns
(`crates/engine/src/layer_ops.rs`: `DrawOp`, `draw_ops_scene`). The CPU
path draws it with an affine resample that costs **3.38 ns per destination
pixel**; the pose's magnified destination area is 163,533,764 pixels over a
3,600-frame run, so the CPU path pays about 553 ms for the pose alone. The GPU
has roughly two orders of magnitude more fragment throughput, so the pose is
the workload the GPU is meant for.

The first GPU implementation kept the pose's pixels in the layer's CPU-side
image, which is the engine's truth for `getPixel` and `saveLayerImage` and
the source of the layer's texture upload. The pose's pixels therefore travelled
three times per frame: CPU to GPU (the seed), GPU to CPU (the read-back), and
CPU to GPU (the layer upload). The CPU path makes one trip.

Measured on the real game with an RTX 5070, per call, averaged over 60 calls:

| phase | cost |
|---|---|
| the seed (the CPU premultiply of the region) | 0.4-3.3 ms |
| the upload (the sources, the surface, the seed texture) | 0.4-1.1 ms |
| the render (the GPU draw) | 0.14-0.3 ms |
| the read-back (GPU to CPU, synchronous) | 1.2-13 ms |
| the un-premultiply (the CPU) | 0.16-2.1 ms |
| the write (the CPU copy into the layer's image) | 0.05-0.38 ms |

The engine's own work per frame was **1.54 ms** with the GPU path and **0.53 ms**
with the CPU path, so the GPU path lost by about 3x. The render itself is the
cheapest phase: the round trips, not the rasterization, are the cost.

Two defects hid the result further:

* the compatibility layer drew the pose on the CPU while the engine drew the
  same list on the GPU, so the pose was drawn **twice** (the engine's work was
  18.00 ms per frame). The compatibility layer now leaves the list to the host
  that draws it;
* the offscreen surface was destroyed and recreated whenever the pose's
  bounding region changed size, and the pose animates, so the surface was
  recreated every frame.

The shape that removes the round trips is a **GPU-resident pose**: the pose
accumulates on a persistent per-layer surface, the surface is part of the
layer's render tree so the presentation draws it and no read-back is needed per
frame, the surface is re-seeded from the layer's content only when that
content changed, and the layer's CPU image is refreshed only when a script
reads the layer's pixels. The per-frame cost then becomes the source uploads
plus the draw, and the answer to the question the pose raises - whether game
code can force pixel data through system RAM in a pipeline whose composed frame
never returns to RAM - is: `getPixel` and `saveLayerImage` do, and only when
a script asks.

### 12.1 The recalculation region belongs to the content, not to the cache count

The region that marks the stale part of a layer's composited content was kept
while the layer's **cache count** was non-zero. The count is the transition's
consumer count, not "the layer holds a composite": a layer that never ran a
transition still holds a content, and clearing its region left the composite
reconstructing a part of it and leaving the rest stale.

The condition is now the layer's own content: a layer that holds no content has
nothing to reconstruct, so it keeps no region, and the region goes with the
content when the cache is released. The cost of the old condition was large:
the engine's own work was **18.00 ms** per frame with it and **0.40 ms**
without, and the worst frame was **about 165 ms** with it and **35.90 ms**
without.

With the fix, the real game's release numbers over 3,600 frames are:

| | the engine's work per frame | the frame gap's 1% low | the worst frame | the frames over 33 ms |
|---|---|---|---|---|
| the CPU path | 0.40 ms | 19.58 ms (51.1 fps) | 50.53 ms | 3 |
| the GPU path | 3.78 ms | 64.79 ms (15.4 fps) | 177.74 ms | 171 |

The CPU path with the fixed region meets the 30 fps budget in the 1% low and
holds the worst frame at the 50 ms the target asks for. The GPU path is the
direction, and it is behind the CPU path until the round trips are gone.

### 12.2 The pose on the device: what landed

The pose now lives on the backend, the way the reference's own motion player
does: the reference renders each item into a per-item leaf layer and composites
the leaf on the device
(`reference/krkr2/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:761-771`),
and the canvas it keeps is a layer object rather than a bitmap
(`PlayerRenderTargets.cpp:604`, `:1141`; `PlayerRender.cpp:37-42`).

Ours keeps a persistent per-layer pose surface, sized to the layer's image so
it never outgrows and the accumulated pose is never lost as the pose's bounding
box moves. The projection draws the layer's own image and then the pose surface
over it, with the premultiplied source-over, so the presentation needs no CPU
pixels. The layer's CPU image is not written per frame; the pixels a script
reads are the image's pixels with the pose composited over them, read back on
demand and cached per pose revision - so `getPixel` and `Layer.hitTest` cost
nothing per read within a frame.

Two approximations come with the shape, and they are recorded rather than
hidden: a layer with a non-default blend mode has it applied to the content
and then to the pose, where the CPU path applies it once to content and pose
together; and the pose's own non-source-over draw modes composite against a
transparent surface instead of against the content, because the Photoshop modes
are not associative. The reference's per-item leaf composition is the second
behaviour, not ours.

---

## 13. The round of the routes

**2026-11-21.** Release build, headless Vulkan, the real game. The load
average is named with each measurement, and a measurement taken under a
load above about four does not count.

### 13.1 The routes arrive by a click

The title page's buttons are read from the layout the game ships, and the
click that presses one is delivered in the game's logical pixels. The
layout's rows are the script's rows: the game's interface loader makes
every entry relative to the layout's base and moves the layer the menu
lives on to the base's row, so the settings button's row is the screen
band 615 to 660 and the click lands at **(110, 640)** — on the button's own
picture, inside the band.

Before that the harness scaled the layout by 1.5 and pressed at (165, 960).
The press hit no layer at all: the hit test walked the window's paint order
and found no rectangle containing the point, so the press went to the
window and the button never saw it. The point was 300 pixels below the
button, and no backend and no dispatch budget were involved: the null
backend failed in the same way with the same coordinates. **Every
"title to settings" number measured before that was the text route's number
under another name** (§11.8).

The routes now arrive:

| the route | the page it loads | the frame it loads it on |
|---|---|---:|
| the settings route | `option.ks` | 928 |
| the extras route | `extra.ks` | 927 |

The run prints the page it loaded and the frame it loaded it on:

```
the route: option.ks was loaded on frame 928
```

**The route is reached by a click and not by a direct page load.** There is
no fallback that loads the page directly: the harness presses the button,
and the page the run reports is the page the log recorded. The run proves
the route it drove.

### 13.2 The native census of the extras route

The instrument is a **native census**: every native member's callback is
wrapped where the member is registered — the registration path is the only
place that knows the member's name — so the census times each member's own
body and counts its calls. It is a temporary instrument and is not in the
tree.

The ledger of the extras route, before and after the two changes below:

| the native | before | after |
|---|---:|---:|
| `Layer::loadImages` | 235.9 ms | **134.7 ms** |
| `Layer::drawText` | 74.9 ms | 65.4 ms |
| `TextRenderBase::getCharacters` | 58.8 ms | **11.7 ms** |
| `Layer::operateRect` | 48.8 ms | 55.9 ms |
| `Scripts::foreach` | 35.6 ms | 39.6 ms |
| `Layer::assignImages` | 34.6 ms | 39.8 ms |
| `CSVParser::parseStorage` | 25.3 ms | 18.4 ms |
| `Layer::colorRect` | 21.4 ms | 23.4 ms |
| **the sum of the rows** | **535 ms** | **389 ms** |

The natives are named as the census names them — the member's class and
the member. The call counts behind the table: `loadImages` 531,
`getCharacters` 576, `drawText` 9 168, `operateRect` 559, `colorRect` 11.

Two changes account for the win.

* **The name resolution no longer re-reads the directory for every probe.**
  A name that carries no extension is looked up as given and then under
  each of the registered extensions, and the province name is looked up the
  same way: 44 candidates for one image. Every candidate that reached the
  disk branch read the directory again, so one image load cost **29 live
  directory listings**. The storage owns one listing per directory now and
  reads it again only when the directory's modification time moves, so the
  29 listings became **one cached listing per directory**. The reference
  keeps one table of each search folder's contents and a placed-path cache
  in front of it, so a lookup there is a table hit.
* **The compatibility layer's data objects are built with the VM's own
  constructors.** Every array and dictionary it handed to a script was
  built by evaluating a script literal (`[]`, `%[]`), and a named
  expression is not cached, so every call compiled the literal afresh —
  about 5.3 µs a container (§3.3). The literals are gone: the objects come
  from the VM's own `new_array` and `new_dictionary`, which is what the
  reference builds them with. That is where `getCharacters` (the message
  window's characters) and `CSVParser` (the CSV's rows) lose their compile.

Four of the eight rows measured slower in the after run —
`Layer::operateRect`, `Layer::assignImages`, `Scripts::foreach` and
`Layer::colorRect` — and the ledger names no cause for them.

The census times a member's own body, so a member that calls another member
is counted inside the caller's time as well: the rows overlap, and the
**sum** is the census's own total for the route.

### 13.3 The frame's worst frame is not an instrument

The same tree, the extras transition, measured across three runs:

| the run | the transition's worst frame |
|---|---:|
| 1 | 881 ms |
| 2 | 577 ms |
| 3 | 745 ms |

The same work, three numbers, and a spread of more than 300 ms. **The
frame's worst frame is not a usable instrument for this work**; the
per-native census is, because it attributes the cost to the member that
carries it (§13.2). The census's own overhead is **80 ns a call** — two
clock reads and two locks — and it sits outside the member's measured
time, so it inflates the frame and not the member.

### 13.4 The scenario route after the round

The scenario route — the text route, the one the run drives into the
game's own scenario — release build, headless Vulkan, the real game:

| | before | after |
|---|---:|---:|
| the worst frame | 173.2 ms | **127.0 ms** |
| the 1% low | 32.3 ms | **30.2 ms (33.1 fps)** |

### 13.5 The PSB container's load, split

The instrumented load of the title's background container (`title_bg.psb`,
13.8 MB), release build, headless Vulkan, the load average 1.14:

| the stage | the cost |
|---|---:|
| the wait for the bytes | 47.2 ms |
| the parse | 7.5 ms |
| the TJS object tree | 9.8 ms |
| the snapshot | 0.6 ms |
| **the whole load** | **57.0 ms** |

The wait for the bytes is the load's cost; the parse is a seventh of it.

**The tree's cost follows the number of objects, not the size of the
container.** A 103 KB container's tree costs 9.5 ms, and this one — 134
times the size — costs 9.8 ms. The tree's cost was a compilation per
object, and it is not one any more: the tree is built with the VM's own
constructors (§13.2), the same change §3.4 measured on the scene load.

---

## 14. The pose, the save and the gate

### 14.1 The pose on the CPU and on the GPU, one tree

The clean comparison: the same tree, the same run shape, the CPU path and
then the GPU path, release build, headless Vulkan, the real game. The load
average was **2.04** before the CPU run and **1.72** before the GPU run.

| | the CPU path | the GPU path |
|---|---:|---:|
| the engine's mean | 1.73 ms | **1.58 ms** |
| the engine's p99 | 4.79 ms | **3.23 ms** |
| the engine's 1% low | 26.73 ms | **23.51 ms** |
| the engine's worst | 177.21 ms | **158.62 ms** |
| the frame gap's 1% low | 36.63 ms | **33.87 ms** |
| the frame gap's worst | 184.14 ms | **165.94 ms** |

The GPU path is ahead on every line, and the win is **modest**, because the
pose surface is copied into the tree texture every frame: the round trip is
gone (§12.2), the copy is not.

### 14.2 The deferred image save

The save's encode and its write ran on the frame thread, and the title
frame spent **96.5 ms** in one save. Both run on a worker of the engine's
job pool now, and the frame does not wait for them.

Three things keep the deferred write what the script sees:

* **A reader waits for the write.** Every image read waits for the write of
  the name it is about to read, so a script that saves a name and loads it
  back sees the written file.
* **Two writes of one name never race.** A second save of the same name
  waits for the first write to land.
* **The failures stay where the script can see them.** An unknown format
  still fails **at the save**: the check needs no pixels, and the reference
  raises it before it writes. A write that failed — a full disk, a bad path
  — cannot raise from the deferred write, so it surfaces **at the next read
  of that name**, and it is logged when it happens, so it is never
  swallowed.

### 14.3 The gate's own cost

| the gate | the cost |
|---|---:|
| a warm gate | about 47 s |
| a cold gate, after the debug target was deleted | about 80 min |

**Never delete the whole target cache again.** The debug cache is what
makes a cold rebuild cheap — the compatibility crate alone is over 100 000
lines — and 80 minutes is what the rebuild cost.

### 14.4 The corpus digest

The corpus digest is the check that no script's compiled form moved: it
compares every script of the corpus against the committed fixture, by the
SHA-256 of its canonical compiled block. The corpus holds the shipped
scripts and the generated ones (the scenarios the compatibility layer
converts), so the digest is also the proof that the conversion is
bit-identical.

This round:

| | |
|---|---:|
| the scripts | 279 |
| the compared | 276 |
| the skipped | 3 |
| the digests that differ from the fixture's | **0** |

The three skipped are the ones the front end cannot compile; the fixture
lists them.

## 15. The rate the Vulkan backend can hold

The frame gap is paced by the harness, so a frame gap measured at a 60 Hz
pacing says what the pacing asked for, not what the engine cost. The
engine's own cost is the engine's own work column.

The real game's gameplay route, release, headless Vulkan:

| the pacing | the frame gap's p50 | the p90 | the p99 | the 1% low | the worst |
|---|---|---|---|---|---|
| 120 Hz | 8.39 ms (119.2 fps) | 8.54 ms | **10.49 ms (95.3 fps)** | 23.94 ms (41.8 fps) | 136.17 ms |
| 60 Hz | 16.75 ms | 17.74 ms | 18.14 ms (55.1 fps) | 32.68 ms (30.6 fps) | 199.23 ms |
| none | 1.05 ms (948 fps) | 1.22 ms | **2.76 ms (362 fps)** | 19.32 ms (51.7 fps) | 128.58 ms |

The engine's own work, unpaced: the mean 0.66 ms, the p50 0.68 ms, the
p90 0.77 ms, the p99 2.17 ms (461 fps), the 1% low 19.04 ms.

So the backend holds far more than 120 frames a second: unpaced, the p99
is 362 fps and the 1% low is already at 51.7 fps. What does not yet hold
is the 120 Hz deadline: at that pacing about one frame in a hundred
overruns the 8.33 ms period.

Those frames were measured with the slow-frame report at a 9 ms threshold:
18 frames over 9 ms, and the phase that dominates them most often is the
frame tail (11 of the 18, 308.8 ms in total), then the async phase (6,
295.3 ms) and the pool the frame waits for (1, 170.2 ms).

The frame tail is the compatibility layer's transition work: the CPU
composite of the transition's endpoints. The reference composites them
into a device texture and reads the source from the source layer's cache,
so this is a shape difference and not a tuning one.


## 16. What the upload costs, step by step

The frame's upload phase used to be one number. It is four now: the
driver's texture creation, the write into the mapped staging memory, the
submission, and the wait.

The real game's extras route, release, headless Vulkan:

| the step | the cost |
|---|---|
| create | 16.9 ms |
| stage | 42.3 ms |
| submit | 0.0 ms |
| wait | 0.0 ms |

The wait is zero because it left the frame thread: the upload no longer
blocks on the device, and the wait that guarantees the pixels sits where
the texture is read, before the frame's submit.

The rest is the frame thread's own work. The headless Vulkan path waits
for its own fence before the render returns, so the render phase *is* the
device's frame time and the device was idle while the upload ran. The
bytes are written by the compatibility layer during the frame's upward
hook, so a worker that read the bitmap to stage it would race those
writes; the device's calls cannot move either, because the render crate's
providers are thread-affine.

So the staging write is the next lever, and the prune is close behind it:
the prune was 34.5 ms in the same frames, a device idle wait plus the
driver's destroys and frees.


## 17. The round of the routes and the region

**2026-11-22.** Release build, headless Vulkan, the real game. The load
average was 1.88, 0.58 and 1.22 before the runs, and one run was
discarded because the load was 28.

### 17.1 The routes are reached

The harness's route pressed no button at all: it sat on the title page and
clicked the middle of the screen. The button is now the one the game
draws, and the run is split into the startup, the title, the gameplay and
the fast-forward, so a measurement says which part of the game it
describes. The settings page is reached at frame 275 and the extras page at
frame 272.

### 17.2 The frame times

| the route | the p50 | the p90 | the p99 | the 1% low | the worst |
|---|---|---|---|---|---|
| the gameplay at 120 Hz | 8.39 ms (119.2 fps) | 9.06 ms (110.3 fps) | **9.62 ms (104.0 fps)** | 24.55 ms (40.7 fps) | 168.9 ms |
| the gameplay, unpaced | 1.05 ms (948 fps) | 1.22 ms | 2.62 ms (381.5 fps) | 19.72 ms (50.7 fps) | 155.1 ms |
| title to settings at 120 Hz | 8.39 ms | 9.06 ms | 73.75 ms (13.6 fps) | 165.22 ms (6.1 fps) | 340.8 ms |
| title to extras at 120 Hz | 8.39 ms | 9.06 ms | 82.76 ms (12.1 fps) | 274.43 ms (3.6 fps) | 691.6 ms |

The gameplay route holds 104 fps at the 99th percentile and 40.7 fps at the
1% low, at a 120 Hz pacing. The two transition routes are where the
frame rate is lost: on the extras route the async phase alone is 1419.7 ms
of the 2509.2 ms the slow frames took, the host's residual is 545.5 ms
and the upload 274.6 ms.

### 17.3 The region is the unit of reconstruction

The device composite computed the region that changed and then drew the
whole plane, read the whole surface back and marked the whole content
dirty, so the upload carried the whole plane. The CPU fallback, which
honours the region, was cheaper than the path it fell back from.

With the region as the unit of reconstruction everywhere - the tree's
coverage, the scissor and the clear, the composite's read-back and its
dirty mark - the same work costs:

| | before | after |
|---|---:|---:|
| the whole plane | 17.67 ms | 15.71 ms |
| **the 96x64 region** | **15.68 ms** | **0.44 ms** |
| the upload's dirty region | none (1.2 MB) | the region (24 KB) |

### 17.4 What is left

**The device composite draws the trees these routes refused.** A render-tree
node now carries the fact that its source is read as an opaque image, which is
the difference the copy of an opaque source needs, and the engine maps it onto
the replace and source-over blends the pipeline already had (§17.3 measured
why it matters: the region's own composite is 0.44 ms against the whole
plane's 15.71 ms). Two things bound it: a draw that keeps the destination's
alpha still goes to the CPU, because the device surface holds premultiplied
pixels and a straight colour would be brightened by the read-back; and a
transition that moves layers now marks the parent alone, where the moved
layer's own content used to be recomposited for nothing.

**Not measured yet.** The transition routes of §17.2 are the ones the change
is for, and they have not been re-run since it landed. The numbers to compare
are the p99 and the 1% low of the settings and extras routes at the 120 Hz
pacing, with the load average reported beside them:

    cargo run -p app --release --example gameplay_frames_vulkan \
      --backend vulkan --headless --frames 3600 --fps 120

**The upload and the prune are the next levers, in that order.** A copy that
stops being needed is retired and freed at the next frame's sync start, so the
prune no longer destroys a texture in the middle of a frame that may still
sample it. The wait the profile saw is the one `VulkanDevice::drop_texture`
takes before the destroy, and it is still there. The staging write (42.3 ms in
§16) has not been touched.
