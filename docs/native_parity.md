# Native surface parity

> **Generated** by `krkr-gate native-parity` on 2026-12-04 — do not edit by hand.

Machine-diff of the reference C++ native class surface (`reference/cpp/core/**/*.cpp`) against the native classes the Rust engine registers. A *missing* member exists in the reference but is not registered by Rust; an *extra* member is registered by Rust but has no reference counterpart (engine-internal helpers such as `id` and `nativeId` are expected here).

## Usage

```sh
uv run --project scripts krkr-gate native-parity                 # check + regenerate this report
uv run --project scripts krkr-gate native-parity --no-doc        # check only
uv run --project scripts krkr-gate native-parity --update-allow  # accept current gaps after review
uv run --project scripts krkr-gate native-parity --update-props-allow  # accept accessor mismatches
uv run --project scripts krkr-gate native-parity --update-static-allow  # accept static/instance kind mismatches
uv run --project scripts krkr-gate native-parity --self-test     # extractor fixture self-test
uv run --project scripts krkr-gate native-parity --seam-proof    # compare seam classes to the runtime dump
```

The checker exits non-zero when a missing member is **not** listed in `scripts/allowlists/native_parity_allow.txt` (a regression). When an allowlisted member is implemented it prints a stale-entry warning so the allowlist can shrink. Coverage can therefore only move in one direction.

## Coverage summary

| metric | value |
| --- | ---: |
| tracked classes | 25 |
| reference members | 660 |
| matched | 660 |
| **missing** | **0** |
| extra (Rust only) | 246 |
| coverage | **100.0%** |

## Reference registration mechanisms

How each reference member becomes script-visible. `native-macro` is `TJS_BEGIN_NATIVE_*_DECL`, `constructor` the class-name entry, and `propset` a class-object member installed after the class is built with `PropSet(TJS_MEMBERENSURE, ...)`. A member reached by more than one mechanism is counted once, under the strongest.

| mechanism | members |
| --- | ---: |
| `native-macro` | 756 |
| `constructor` | 33 |
| `propset` | 4 |

## Class-level members installed by `PropSet`

Members and class objects attached to an already-built class object. `kind` is `unknown` when `PropSet` does not reveal method versus property.

| class | member | kind | static | mechanism |
| --- | --- | --- | --- | --- |
| `WaveSoundBuffer` | `PhaseVocoder` | unknown | true | `propset` |
| `Window` | `BasicDrawDevice` | unknown | true | `propset` |
| `Window` | `PassThroughDrawDevice` | unknown | true | `propset` |
| `Window` | `menu` | unknown | false | `propset` |

## Registration sites with a runtime-built name

_None._

## Per-class coverage

| class | ref | rust | matched | missing | extra | coverage |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `Layer` | 149 | 220 | 149 | 0 | 71 | 100.0% |
| `Bitmap` | 19 | 20 | 19 | 0 | 1 | 100.0% |
| `Window` | 91 | 139 | 91 | 0 | 48 | 100.0% |
| `Font` | 21 | 22 | 21 | 0 | 1 | 100.0% |
| `Timer` | 5 | 6 | 5 | 0 | 1 | 100.0% |
| `System` | 49 | 67 | 49 | 0 | 18 | 100.0% |
| `Debug` | 12 | 12 | 12 | 0 | 0 | 100.0% |
| `Plugins` | 3 | 3 | 3 | 0 | 0 | 100.0% |
| `VideoOverlay` | 69 | 70 | 69 | 0 | 1 | 100.0% |
| `AsyncTrigger` | 5 | 6 | 5 | 0 | 1 | 100.0% |
| `MenuItem` | 21 | 37 | 21 | 0 | 16 | 100.0% |
| `Storages` | 13 | 45 | 13 | 0 | 32 | 100.0% |
| `Scripts` | 10 | 34 | 10 | 0 | 24 | 100.0% |
| `KAGParser` | 24 | 27 | 24 | 0 | 3 | 100.0% |
| `WaveSoundBuffer` | 33 | 40 | 33 | 0 | 7 | 100.0% |
| `Pad` | 24 | 26 | 24 | 0 | 2 | 100.0% |
| `Rect` | 19 | 20 | 19 | 0 | 1 | 100.0% |
| `Clipboard` | 2 | 2 | 2 | 0 | 0 | 100.0% |
| `ImageFunction` | 12 | 13 | 12 | 0 | 1 | 100.0% |
| `BitmapLayerTreeOwner` | 36 | 37 | 36 | 0 | 1 | 100.0% |
| `CDDASoundBuffer` | 14 | 16 | 14 | 0 | 2 | 100.0% |
| `MIDISoundBuffer` | 15 | 16 | 15 | 0 | 1 | 100.0% |
| `BasicDrawDevice` | 4 | 10 | 4 | 0 | 6 | 100.0% |
| `PassThroughDrawDevice` | 5 | 11 | 5 | 0 | 6 | 100.0% |
| `PhaseVocoder` | 5 | 7 | 5 | 0 | 2 | 100.0% |

## Missing members by class

_None for tracked classes._
## Extra members by class

Rust registrations with no reference counterpart; usually intentional engine internals.

### `Layer` — 71 extra

`clear`, `clipAlphaRect`, `colorize`, `copyAlphaToProvince`, `copyBottomBlueToTopAlpha`, `copyExposure`, `copyRightBlueToLeftAlpha`, `drawArc`, `drawBezier`, `drawBeziers`, `drawClosedCurve`, `drawClosedCurve2`, `drawCurve`, `drawCurve2`, `drawCurve3`, `drawEllipse`, `drawImage`, `drawImageAffine`, `drawImageRect`, `drawImageStretch`, `drawLine`, `drawLines`, `drawPath`, `drawPathString`, `drawPie`, `drawPolygon`, `drawRectangle`, `drawRectangles`, `drawString`, `fillAlpha`, `fillByProvince`, `fillToProvince`, `finalize`, `generateWhiteNoise`, `getRecordImage`, `getTextHeight`, `getTextWidth`, `initExposure`, `isPlayingMovie`, `loadRecord`, `measureString`, `measureStringInternal`, `modulate`, `noise`, `openMovie`, `overwrapRect`, `perspectiveCopy`, `record`, `redrawRecord`, `resetTransform`, `resetViewTransform`, `rotateTransform`, `rotateViewTransform`, `saveRecord`, `scaleTransform`, `scaleViewTransform`, `setTransform`, `setViewTransform`, `shrinkCopy`, `shrinkCopyFast`, `smoothingMode`, `snapExposure`, `startMovie`, `statExposure`, `stopMovie`, `stretchCopyAA`, `termExposure`, `textRenderingHint`, `translateTransform`, `translateViewTransform`, `updateWhenDraw`

### `Bitmap` — 1 extra

`finalize`

### `Window` — 48 extra

`_Notifications`, `bringTo`, `disableResize`, `enableNCMouseEvent`, `exSystemMenu`, `finalize`, `focusMenuByKey`, `getClientRect`, `getNormalRect`, `getNotificationName`, `getNotificationNum`, `getWindowRect`, `maximize`, `maximized`, `minimize`, `minimized`, `ncHitTest`, `nchtBorder`, `nchtBottom`, `nchtBottomLeft`, `nchtBottomRight`, `nchtCaption`, `nchtClient`, `nchtError`, `nchtGrowBox`, `nchtHScroll`, `nchtLeft`, `nchtMaxButton`, `nchtMenu`, `nchtMinButton`, `nchtNoWhere`, `nchtReduce`, `nchtRight`, `nchtSize`, `nchtSysMenu`, `nchtTop`, `nchtTopLeft`, `nchtTopRight`, `nchtTransparent`, `nchtVScroll`, `nchtZoom`, `registerExEvent`, `resetWindowIcon`, `sendToBack`, `setMessageHook`, `setOverlayBitmap`, `setWindowIcon`, `showRestore`

### `Font` — 1 extra

`finalize`

### `Timer` — 1 extra

`finalize`

### `System` — 18 extra

`addFont`, `breathe`, `exceptionHandler`, `expandEnvString`, `getAboutString`, `getCPUType`, `getCursorPos`, `getDisplayMonitors`, `getDoubleClickTime`, `getMonitorInfo`, `getSystemMetrics`, `isBreathing`, `onActivate`, `onDeactivate`, `readEnvValue`, `setApplicationIcon`, `setCursorPos`, `setIconicPreview`

### `VideoOverlay` — 1 extra

`finalize`

### `AsyncTrigger` — 1 extra

`finalize`

### `MenuItem` — 16 extra

`biClose`, `biCloseDisabled`, `biMinimize`, `biMinimizeDisabled`, `biPopupClose`, `biPopupMaximize`, `biPopupMinimize`, `biPopupRestore`, `biRestore`, `biSystem`, `bmpChecked`, `bmpItem`, `bmpUnchecked`, `finalize`, `popupEx`, `rightJustify`

### `Storages` — 32 extra

`changeDirectory`, `clearStorageCaches`, `copyFile`, `copyFileNoNormalize`, `createDirectory`, `createDirectoryNoNormalize`, `currentPath`, `deleteFile`, `dirlist`, `dirlistEx`, `dirtree`, `exportFile`, `fstat`, `getDisplayName`, `getFileAttributes`, `getLastModifiedFileTime`, `getMD5HashString`, `getTemporaryName`, `getTime`, `isExistentDirectory`, `isExistentStorageNoSearchNoNormalize`, `moveFile`, `removeDirectory`, `resetFileAttributes`, `searchPath`, `selectDirectory`, `setFileAttributes`, `setLastModifiedFileTime`, `setTime`, `setXP3ArchiveContentFilter`, `setXP3ArchiveExtractionFilter`, `truncateFile`

### `Scripts` — 24 extra

`clone`, `equalStruct`, `equalStructNumericLoose`, `evalJSON`, `evalJSONStorage`, `foreach`, `getMD5HashString`, `getObjectContext`, `getObjectCount`, `getObjectKeys`, `isNullContext`, `pfHiddenMember`, `pfIgnoreProp`, `pfMemberEnsure`, `pfMemberMustExist`, `pfStaticMember`, `propGet`, `propSet`, `rehash`, `safeEvalStorage`, `saveJSON`, `setEvalErrorLog`, `toJSONString`, `toStructString`

### `KAGParser` — 3 extra

`finalize`, `multiLineTagEnabled`, `paramMacros`

### `WaveSoundBuffer` — 7 extra

`finalize`, `getSample`, `sampleAhead`, `sampleCount`, `sampleValue`, `setDefaultAheads`, `setDefaultCounts`

### `Pad` — 2 extra

`finalize`, `registerExEvent`

### `Rect` — 1 extra

`finalize`

### `ImageFunction` — 1 extra

`finalize`

### `BitmapLayerTreeOwner` — 1 extra

`finalize`

### `CDDASoundBuffer` — 2 extra

`finalize`, `midiOut`

### `MIDISoundBuffer` — 1 extra

`finalize`

### `BasicDrawDevice` — 6 extra

`dtDBD3D`, `dtDBDD`, `dtDBGDI`, `dtDrawDib`, `dtNone`, `finalize`

### `PassThroughDrawDevice` — 6 extra

`dtDBD3D`, `dtDBDD`, `dtDBGDI`, `dtDrawDib`, `dtNone`, `finalize`

### `PhaseVocoder` — 2 extra

`__TvpPhaseVocoder`, `finalize`

## Reference classes not registered in Rust

| class | reference members |
| --- | ---: |
| `WaveFlags` | 3 |

## Rust-only registered classes

These builders have no native C++ counterpart in `reference/cpp/core` (TJS-level or plugin classes).

| class | Rust members | source |
| --- | ---: | --- |
| `SoundBuffer` | 0 | `crates/compat/src/natives/sound.rs#SoundBuffer` |
| `SoundChannel` | 0 | `crates/compat/src/natives/sound.rs#SoundChannel` |

## Extraction notes and remaining blind spots

- Reference members come from `TJS_BEGIN_NATIVE_(STATIC_)METHOD/PROP_DECL` blocks, `TJS_END_NATIVE_CONSTRUCTOR_DECL`, and class-object members installed with `PropSet`/`PropSetByNum` on a variable bound by `TVPCreateNativeClass_*`/`registerObject`.
- The class-object (`TJS_STATICMEMBER`) kind comes from the `TJS_END_NATIVE_STATIC_*` closing macro or a trailing `/* static */` comment; a `PropSet` kind comes from the `TJS_STATICMEMBER` flag in the mode argument.
- The Rust side is read from the builders in `RUST_CLASS_MAP` and from `NativeClass::new` member tables in the same files, plus `attach_class(ctx, "Target", "Member")`, a class member assigned inside an `exec_script` string and a `NativeStaticMembers` literal registered with a `class_name`, so a class attached after construction is not a false missing.
- A `PropSet` name that is not a string literal is not counted (see the runtime-built-name section): a name built at runtime cannot be recovered from source, and a coverage figure that silently dropped it would read as evidence it does not exist.
- A `PropSet` on an *instance* object (`this`, a dictionary, a method parameter) is not a class member and is deliberately not counted; only class-object receivers are members of the class surface.
- `global->PropSet(...)` registers a global (a class object or a free function such as `getDirList`), not a class member; the plugin reader covers that surface, this report does not.
- A member installed by a plugin at load time rather than in the core is outside this report; `krkr-gate plugin-parity` covers the plugin surface.

## Property getter/setter parity

A reference property declared with `TJS_BEGIN_NATIVE_PROP_DECL` must expose the same accessors in Rust: a reference-readable property needs a Rust `get`, and a reference-writable one a Rust `set`. The reverse (a Rust accessor the reference denies) is listed as *extra* and fails identically. `scripts/allowlists/native_parity_props_allow.txt` records accepted exceptions.

- missing accessors: 0
- extra accessors: 0

_None._

## Static/instance kind parity

A reference member that lives on the class object (`TJS_STATICMEMBER`) must be registered by Rust on the class object, and an instance member on the instance; the reverse dispatches the wrong native callback shape (the `Window.mainWindow` crash). Accepted exceptions live in the static-kind allowlist the check reads, `scripts/allowlists/native_parity_static_allow.txt`. The check writes that file when `--update-static-allow` accepts an exception, so the file is absent while no exception is accepted.

- mismatches: 0

_None._
