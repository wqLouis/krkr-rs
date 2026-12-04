# TODO — open work

**Branch:** `main` · **repo:** `$KRKR_REPO` · **game:**
`$KRKR_TEST_GAME` (`data.xp3`, `patch.xp3`, loose `patch.tjs`).

This file lists **only what is still open**, in priority order; a landed change
is deleted from it and history is read with `git log`. The current contract
lives in `docs/arch/**` and `docs/rules/**`, the working rules in `AGENTS.md`
and `scripts/README.md`, behaviour found correct in §17, and topic-to-doc
pointers in `AGENTS.md` §11. The superseded design record and the read-only
audits are **not part of this repository**. Every item was verified against
the tree.

## 1. Priorities

1. **L2 owns the frame** (D26/D27). `Engine::run(clock, hooks)`/
   `step`/`frame` own the clock, timer pump, projection and render;
   `GameFrame::before_render(now_ms, dt_ms)` is the single upward hook. The
   clock's source is injected once (`Engine::run`), the registry's pump is
   private to L2 (`engine::timer::deliver_due`), and the compatibility layer
   keeps no clock of its own — the sound poll and the housekeeping intervals
   read the engine's frame clock. Remaining: the video and transition pumps
   still run inside the hook, because the reference delivers the transitions
   and the video presentation as *continuous events*, inside the event
   delivery; their **time** is L2's (the transition's phase is the clock's
   tick difference, the picture's step is the clock's elapsed time). The
   mixer's advance is off-frame by design: the reference mixes on the
   device's callback. The TJS-visible `Timer` is a registry the frame pumps,
   where the reference computes its deadlines on a thread of its own.
   `docs.old/migration/07` phase 9.
2. **Deferred image decode pipeline — landed.** The L2 pending-image pool and
   the L3 load wiring are complete: loads probe synchronously, queue the
   decode, resolve at every pixel seam or the frame barrier, and enter the
   decoded-image cache under the load key. Residuals are in §18 (the
   synchronous province path and the Android verification); the
   pixel-translation follow-up is §19.
3. **The in-game menu form** (§5) — the largest compatibility blocker.
4. **Android device verification** (§14) — one real title run with its log
   captured is the release condition (D36).
5. **Native plugin coverage** (§10) — 35 of 53 plugin names unemulated — and the
   **comments-gate debt** (§15): 3299 baseline entries, four unsafe-note files.
6. **L3 behavioural audit** (§11) — the emulation lives in L3, and the current
   motion/transition defects show that surface lock, arity/parity and the
   static gates cannot see semantic loss (timeline evaluation, transition
   cache ownership, silent draw no-ops, dropped events). Audit every L3 module
   against `reference/cpp/**`, add a behavioural test with a reference
   citation for each script-observable path, and turn every silent fallback
   into the reference behaviour or a typed/logged error (D11, D36). The
   current motion/transition wave is a first sample, not the audit.
7. **Deferred design work** (§16) stays deferred.

## 2. Focus model

A focus domain exists per parentless layer, the window is bound to the first,
and a cross-domain re-parent raises `TVPCannotMoveToUnderOtherPrimaryLayer`. Two
residuals:

* **Input is still flattened across domains.** Hit-testing walks
  `Scene::window_layer_order` for the whole window (`crates/compat/src/event.rs`
  `hit_layer` → `Scene::layer_hit_next`) where the reference binds input to manager
  index 0 (`LayerTreeOwnerImpl.h:21`), so a click can reach a layer in a second
  root the reference would never deliver to. `Scene::window_input_root` exists
  for this; the dispatch does not use it.
* **`is_primary`/`primary_layer` is per window, not per manager.** Every
  parentless root is primary of its own manager (`LayerIntf.cpp:1217-1222`), so
  hiding or moving a *second* root should raise
  `TVPCannotSetPrimaryInvisible`/`TVPCannotMovePrimaryOrSiblingless`; the port
  raises only for the window's first layer.

## 3. Real-game reports

1. **SIGSEGV while saving — open.** Of the four causes ranked in
   `docs.old/audits/save-crash.md`, C2 remains: the serializer recurses without a
   depth bound (`crates/tjs/cpp/tjs2/tjsArray.cpp:1161`,
   `tjsDictionary.cpp:642`; the cycle guard is the only guard). Close it by
   reproducing once and reading the decisive backtrace, not by guessing.
2. **The game cannot change resolution.** Fit presents every game uniformly
   scaled and letterboxed, so the game need not change the framebuffer
   resolution and the declared script size stays what the script sees. Owed: the
   ground truth — what the title does when a resolution change is requested
   (`docs.old/migration/11`).
3. **A doubled save path is not root-caused.** One log shows `G//G/savedata/`,
   then a failed `…/savedata//savecheck` open. `System.exePath`, `personalPath`
   and `savedGamesPath` all return `TVPGetAppPath()` and only `dataPath` is
   `<app>/savedata/`, yet an `exePath + <property>` expression still doubles.
   Needs the title's `Config.tjs` or a TJS trace of `saveDataLocation`; no
   title-specific patch (D28).
   * Traced in the test3 title: `System.dataPath` is `<app>/savedata/` and the
     title appends `"/savecheck"`, so the *doubled slash* is the title's own
     concatenation; the resolved host path is `<app>/savedata/savecheck`. The
     open failed because the data directory did not exist — the reference
     creates the parent folders when it opens a local file for write
     (`tTVPLocalFileStream`, `reference/cpp/core/base/impl/StorageImpl.cpp:618-641`),
     and the port did not, so the title's `checkSave` failed and every later
     save was refused. The port now creates those folders; the residual
     question is the `G//G/` spelling in the original log, which this title
     does not produce.
4. **The title screen's slow frames are the movie layer's CPU composite, not
   the PSB motion.** Measured from the host's own slow-frame report of the
   game "LimeLight Lemonade Jam": 185 slow frames of 34.8-189.1 ms, p50 54
   ms. The breakdown:
   * `phases.frame_tail` dominates 173 of the 185 frames (8.2 s in total,
     64.8 ms at worst). The frame tail's first step is the movie poll
     (`crates/app/src/game.rs`, `frame_tail` -> `compat::movie_poll`), and the
     poll's per-frame copy is `copy_frame` -> `blit_frame_to_layer`
     (`crates/compat/src/natives/plugins/layer_ex/movie.rs`): the decoded
     picture is alpha-composited into the layer's bitmap on the CPU, 1436x790
     pixels, about 40 ms a frame.
   * `host.sync_upload` is the other cost (3 frames, 77.4 ms at worst): the
     composited bitmap is dirty, so the whole canvas goes to the GPU.
   * `phases.async` reaches 156 ms on the two frames that carry pool jobs,
     and the pool is idle on 160 of the 185 frames: the PSB motion's chunks
     are decoded once, not per frame. The motion is not this cost.
   **The reference does that copy on the device.** `layerExMovie::onUpdate`
   (`reference/cpp/plugins/layerExMovie.cpp:246-273`) takes the video
   overlay's front buffer and the layer's main image as *textures* and calls
   `OperateRect` with the "Copy" or "CopyColor" render method: a GPU-to-GPU
   copy, with no CPU composite and no upload. The port's divergence is that
   the layer's picture is a host-side buffer, so the same copy becomes a CPU
   composite plus a full-canvas upload.
   **Landed:** the movie layer now copies the picture the way the reference
   does - with the "Copy" render method, or with "CopyColor" when the
   movie's alpha is on (the destination's colour becomes the source's colour
   and the destination's alpha is kept). The port had alpha-composited the
   picture into the layer's bitmap, which was both a different result and the
   40 ms a frame; the engine's `COPY_MAIN` is the same copy the reference's
   render method performs, so the copy is now a copy.
   **Not landed, and it is the larger half:** the picture is still a host-side
   buffer, so the copy still ends in an upload of the whole canvas (the 77
   ms). Closing that means the layer's picture becoming a device-side picture
   the way the motion player's pose already is: the decoded frame becomes a
   draw source and the layer draws it, instead of being composited into a
   host buffer. The engine already has both seams - the draw sources and the
   pose surface - and the layer's picture would then need the read-back seam
   for the script that reads its pixels.
   The earlier hypothesis is wrong for this game, and the reason is in the
   game's own code: it links the plugin with `-nod3dm`
   (`system/motion.tjs` in the game's data), so it plays the route where the
   motion player does not clear at all, and the per-frame clip offscreen is
   gone.
5. **The title's slow frames were the pose's read-back, not the movie.**
   The 185 slow frames of item 4 above are not the movie's CPU composite.
   The frame tail's own phases were not measured, so the cost was read as
   `frame_tail` as a whole; measuring its three steps apart named it.
   * The frame tail's three steps are the movie poll, the transition step
     and the cached-layer composite (`crates/app/src/game.rs`, `frame_tail`).
     Splitting them shows the transition step carries the whole 8.2 s and
     the movie step carries none: this game never opens a movie. The
     transition step runs the frame's `onPaint` dispatch, and the game's own
     handler calls `Layer.assignImages` every frame.
   * `Layer.assignImages` copies the source layer's picture into the
     destination. The source is the motion player's render target, whose
     picture is the layer's image with the **pose** over it, and the pose
     lives on the backend. So the copy read the pose back from the GPU: a
     whole-canvas device-to-host round trip (1920x1080 RGBA, 8.3 MB) plus a
     whole-canvas copy of the image and a whole-canvas per-pixel composite,
     every frame. Measured at 42 ms a call, 171 calls, 7.5 s of the run.
     `perf` put 53 % of the process CPU in one libc `memcpy`, and the
     read-back's own `copy_nonoverlapping` is the whole-buffer copy it
     points at.
   * The reference never pays it. The motion player renders into an
     **internal render layer** and then calls `assignImages` on it
     (`reference/cpp/plugins/motionplayer/PlayerRenderTargets.cpp:1107`
     and `:1421-1494`): the pose is already in that layer's picture, so the
     assign is a plain bitmap copy. The port's pose lives on the device
     instead, so the same assign became a device round trip.
   **Landed:** the pose is copied where it lives. `assignImages` copies the
   image on the host and asks the device to copy the pose into the
   destination's own pose surface (`Scene::request_pose_copy`,
   `Scene::copy_pose_on_device`, and the render layer's new
   `copy_render_target_to_render_target`): the pose's pixels never cross
   the bus. The title's slow frames fell from 192 to 14 over the same run,
   and the frame tail's cost from 8.2 s to 79 ms.
   The regression is the device pose itself: `49961bf9` ("the pose lives on
   the device", 2026-11-21) is in `v2.1.3` and not in `v2.1.2`, and the
   versions before it ran the title smoothly.
6. **The title's movie raises in the game's own `onFrameUpdate` handler.**
   The same device run logged 250 `onFrameUpdate` exceptions in about two
   seconds on the title screen. The port's video event dispatch is not the
   raiser - it calls the owner's member only when the owner has one
   (`reference/cpp/core/base/EventIntf.cpp:97-111`,
   `reference/cpp/core/tjs2/tjsObject.cpp:1214-1226`) - and this game's
   owner does define `onFrameUpdate`; the raise is inside the game's own
   handler (`system/movie.tjs` in the game's data). Which call raises -
   `Layer.stretchCopy`, `assignImages`, `fillRect` or `setSize` - is not
   established: the device log that named it is gone, and the title cannot
   be reached from a headless run on this host (the game waits for a click on
   its warning screen, and the host has no virtual display and no way to
   click). The port writes the reason verbatim
   (`compat.video: onFrameUpdate handler failed: ...`), so the next device
   log names the raiser without further work.

## 4. Rendering and layers

### 4.1 The transition's subtree composite on the device

The device path draws a transition's subtree composite on the backend and
reconstructs the region that changed, as the reference's `IsGPU()` path does
(`reference/krkr2/cpp/core/visual/LayerIntf.cpp:7615-7621`). Landed: a node
carries the fact that its source is read as an opaque image, so the copy of
an opaque source is no longer refused (§4.3), and a layer that moves no
longer recomposites its own content (§4.4). What is left is the held
draw: a draw that keeps the destination's alpha writes a straight colour,
and the surface the device composites into holds premultiplied pixels, so
the read-back would brighten it. Those draws stay on the CPU (typed refusal
in `subtree_render_tree`). The fix is a keep-alpha slot that scales the
source by the destination's alpha (`DST_ALPHA` as the source colour factor),
which leaves the present path unchanged because a window's alpha is one.

The other refusals stand for their own reasons, and each names itself in the
error: a coverage plane, a scaled image, a source without a texture, a face
that stores its alpha differently.

* **R8b/R9/R10** `hasImage = true` must raise `TVPLayerCannotHaveImage` when the
  layer type cannot carry an image (`LayerIntf.cpp:2489-2493`): the three
  non-image types still collapse into `BlendMode::SourceOver`
  (`natives/visual/layer/blend.rs`) and `LayerState` has no `can_have_image`.
  The steady-state projection draws the main image, never reads `Layer.face`
  (`engine/src/projection.rs` `append_window`), and builds nodes with
  `..RenderNode::default()`, so a `dfMask`/`dfProvince` layer is faithful only
  during a transition and a transform set without a repaint is lost
  (`AffineLayer` bakes it into the main image).
* **Auto-path error text.** `Storages.addAutoPath` enforces the trailing
  delimiter (`storages.rs` `validate_auto_path`) but raises `"path must end with
  '/', '\\' or '>'; got …"`; the reference raises
  `TVPMissingPathDelimiterAtLast` = `"Use path delimiter '>' or '/'"`
  (`MsgIntfInc.h:32`) — script-observable.
* **The face selects the blend *method*, and the engine carries one kernel
  per (operation mode, destination alpha).** The layer keeps the reference's
  two faces: the
  outward face the script reads and writes (defaulting to `dfAuto` = `128`)
  and the actual draw face the operations use, resolved from the layer's
  display type (`LayerIntf.h:738-750`, `LayerIntf.cpp:371-372`,
  `:1525-1618`), so `Layer.face` returns the reference's number, a type
  change resolves the face again (`LayerIntf.cpp:1910`, `:1517-1518`) and
  the pixel operations follow the resolved face. The reference picks the
  blend *method* from the operation mode and the draw face
  (`LayerIntf.cpp:4217-4262`, `ImageFunction.cpp:78-130`) and gives each
  method its own arithmetic; the live dispatch is the render-method cache
  over the `tvpgl.cpp` kernels (`RenderManager.cpp:2396-2424`,
  `:2472-2565`, `:2854-2884`), and the per-method switch in
  `LayerBitmapIntf.cpp:1527-1826` sits inside `#if 0` — it states the same
  mapping but runs nowhere. The engine's table is keyed by the operation
  mode and the destination's stored alpha (`engine/src/layer_ops.rs`,
  `mode_kernel`/`resolve_kernel_on`), and all nine combinations of the three
  face-sensitive modes now name the reference's method:
  * `omAlpha`/`dfAlpha` is the destination-alpha blend `TVPAlphaBlend_d`
    (`tvpgl.cpp:582-704`), which the engine's straight source-over
    (`engine/src/raster.rs:70`) computes without the reference's 64 KiB
    tables (`tvpgl.cpp:224-251`); the reference's own OpenGL path
    (`ogl/RenderManager_ogl.cpp:3555-3558`) is the same formula in float, so
    this is a rounding gap of at most 6/255 on a channel, not a structural
    one.
  * `omAlpha`/`dfAddAlpha` is the premultiplied over `TVPAddAlphaBlend_a_a`
    (`gl/blend_util_func.h:70-83`): per channel
    `out = sat((dest * (255 - sa) >> 8) + src)`, with
    `out_a = dopa - (dopa >> 8)` and `dopa = da + sa - (da * sa >> 8)`.
    The engine's `ModeKernel::AlphaOnAddAlpha` applies that byte arithmetic.
  * `omAddAlpha`/`dfAddAlpha` is `TVPAddAlphaBlend_a_a` fed the straight
    source (`AdditiveAlphaBlend_a`, `ogl/RenderManager_ogl.cpp:3640-3649`),
    and `omAddAlpha`/`dfOpaque` is `TVPAddAlphaBlend_n_a`
    (`AdditiveAlphaBlend`, `:3629-3637`, which holds the destination's
    alpha). Both are kernel variants (`AddAlphaOnAddAlpha`, `AddAlpha`) and
    use the same byte arithmetic.
  * `omOpaque`/`dfAlpha` and `omOpaque`/`dfAddAlpha` copy the source as an
    *opaque* image — `CopyOpaqueImage`, `ogl/RenderManager_ogl.cpp:3141-3147`
    — and below the full opacity the copy blends instead
    (`ConstAlphaBlend_d`, `ogl/RenderManager_ogl.cpp:3184-3193`;
    `ConstAlphaBlend_a`, `:3171-3179`). The opaque copy is the engine's copy
    kernel with the source read opaque, and the additive-alpha spelling is
    `ModeKernel::ConstAlphaOnAddAlpha`.
  * `omAddAlpha`/`dfAlpha` is not implemented in the reference at all
    (`RenderManager.cpp:2557-2560`), and the operation leaves the
    destination untouched here too.
  The kernels are the reference's CPU twins, which scale by `>> 8` where the
  shaders scale by the exact fraction, so a full-alpha channel can land one
  step low (254 instead of 255); the port's other kernels already do this.
  The face does not reach the engine as a face. It reaches it as the one
  generic fact the kernels need — `DestAlpha`
  ([`trans.md`](docs/code/engine/trans.md) §2) — and `resolve_kernel_on`
  (`engine/src/layer_ops.rs`) keys the kernel table by `(mode, dst_alpha)`.
  The operate, stretch and affine entries take it as a parameter
  (`operate_rect_on`, `stretch_blit_on`, `affine_blit_clipped_on`,
  `affine_blit_clipped_pixel_center_on`) and the face-blind entries pass
  `DestAlpha::Straight`, so a kernel is never re-derived per pass and no loop
  is duplicated.
  What still differs from the reference is the rounding above and the copy
  family below the full opacity (the next bullet).
  The alpha-hold argument follows the cache: only the copy methods have a
  hold-aware spelling (`CopyColor`), and only at the full opacity
  (`RenderManager.cpp:2396-2424`), so the compat passes the hold flag for the
  copy modes at `opa == 255` alone. `bmCopyOnAddAlpha` has no hold spelling
  at all, so that pair draws nothing (`RenderManager.cpp:2423-2424`,
  `LayerBitmapIntf.cpp:1483-1484`).
  The `ImageFunction`'s own mapping (`natives/image_function.rs`,
  `blit_method`) has no destination-alpha spelling yet, so its
  `ImageFunction.operateRect` still answers the straight-alpha kernel on a
  `dfAddAlpha` destination; the text members'
  `hda` argument and the layer's `holdAlpha` do not reach the text
  rasterizer (`ImageFunction.cpp:1024-1025`, `LayerIntf.cpp:4444-4468`),
  and the face's method selection for the text is the same arithmetic gap.
* **The ordinary blend modes are not the reference's live kernels.** The
  Photoshop family in the L1 software renderer matches the reference (max
  difference 0); the ordinary modes do not. The reference selects a blend
  method per draw (`reference/cpp/core/visual/RenderManager.cpp:2425-2459`,
  `:2857-2924`), and the ordinary additive, subtractive, darken and lighten
  methods run the live kernels in
  `reference/cpp/core/visual/gl/blend_functor_c.h:374-660`. The L1 software
  renderer composites them in float on the source's alpha
  (`crates/platform/render/src/cpu.rs`, `composite`), and each differs:
  * **Additive** (`omAdditive`). The reference's `add_blend_functor` adds the
    source as it stands; the port fades the source by its alpha. Worst
    difference **175 levels**; on the destination [200,100,50,255] with the
    source [100,50,25,128] the reference gives [255,150,75] and the port
    [250,125,63].
  * **Subtractive** (`omSubtractive`). The reference's `sub_blend_functor` is
    the linear burn `max(0, dst + src - 255)`; the port computes the
    saturating difference of the destination and the source scaled by the
    source's alpha. Worst difference **243 levels**; on the same vector the
    reference gives [45,0,0] and the port [150,75,37].
  * **Darken** (`omDarken`). The reference's live darken with a fully
    transparent source gives [0,0,0]; the port's L1 path gives the
    destination. Worst difference **243 levels**.
  * **Lighten** (`omLighten`). The reference adds the source as it stands.
    Worst difference **160 levels**.
  * **Colour dodge.** The L1 software renderer's colour dodge adds an alpha
    tail the reference's live kernel has not
    (`reference/cpp/core/visual/gl/blend_functor_c.h:374-660`; the Photoshop
    spelling is in `reference/cpp/core/visual/gl/blend_variation.h:63-106`).
    The renderer gives the ordinary dodge (`omDodge`) and the Photoshop dodge
    (`omPsColorDodge`) the same kernel (`crates/platform/render/src/cpu.rs`,
    `composite`). Worst difference **111 levels**.
* **The noise kernel is still a per-pixel generator.** The blend-family
  benchmark measured it at **24.5 ns per pixel**: a serial xorshift step and
  an `f32` conversion, three times over, once per colour channel. Every
  other kernel the benchmark found is a table or a hoist now - the soft
  light reads the shared per-channel table, the dodge and the burn read the
  reciprocal and the colour tables, the overlay and the hard light read the
  overlay table, the copy family below the full opacity reads the opacity
  table, the stretch pass computes its mapping once per column and once per
  row, and the plain source-over is the word arithmetic. The noise is the one
  the family left: it is a table or a hoist too, and no script member reaches
  it yet, so nothing a script draws pays for it yet.
* **The GPU's ordinary and plain blends are not the reference's arithmetic.**
  The reference selects a blend method per draw
  (`reference/cpp/core/visual/RenderManager.cpp:2425-2459`, `:2857-2924`) and
  blends the sRGB-encoded bytes with its live kernels
  (`reference/cpp/core/visual/gl/blend_functor_c.h:374-660`); the Photoshop
  family is spelled out as tables and variations
  (`reference/cpp/core/visual/gl/blend_function.cpp:526-547`,
  `reference/cpp/core/visual/gl/blend_variation.h:63-106`). The sixteen
  Photoshop modes run in the destination-dependent program, from the shared
  table of per-channel functions (`crates/platform/render/src/blend.rs`), and
  the program's source is generated from that table
  (`crates/platform/render/src/blend_shader.rs`), so the family is the
  reference's arithmetic — and the point sampler
  (`crates/platform/render/src/vulkan/pipelines.rs`, `create_sampler`) gives
  the program the same source and destination bytes the software renderer
  reads. Two parts are still open:
  * the **ordinary** modes (`SourceOver`, `Replace`, `Additive`,
    `Subtractive`, `AddAlpha`, `Multiply`, `Screen`) are the Vulkan
    fixed-function blend state, while the reference's live kernels for them
    are the packed word ones (`blend_functor_c.h:374-660`); the item above
    measures the software renderer's divergence from the reference for the
    same modes (175 to 243 levels), and the fixed-function path has not been
    measured against the reference;
  * the three **plain** destination-dependent modes — the plain colour dodge,
    the plain darken and the plain lighten — are computed by the program in
    float (`crates/platform/render/shaders/dst_blend.frag`,
    `blend_plain_color_dodge`, `blend_plain_darken`, `blend_plain_lighten`),
    while the software renderer maps them to the family's table and compare
    masks (`crates/platform/render/src/cpu.rs`, `composite`). The plain
    colour dodge differs between the two paths by up to **178** levels, the
    plain darken by up to **2** and the plain lighten by up to **3**.
* **The transition's mix methods: what landed, and the alpha byte the
  reference's two paths disagree on.** The cross-fade's blend is chosen by
  the destination layer's type (`reference/cpp/core/visual/TransIntf.cpp:664-686`):
  a type that uses its alpha channel (`drawable.h:53-61`) gets the
  alpha-vs-alpha mix, the additive-alpha type (`drawable.h:63-65`) gets the
  four-channel mix, and every other type the plain one. The three mixes are
  `reference/cpp/core/visual/gl/blend_functor_c.h:662-672` (plain), `:673-680`
  (additive) and `:689-707` (alpha-vs-alpha), and the opacity table the last
  one reads is `reference/cpp/core/visual/tvpgl.cpp:224-251`. The reference's
  *software* path writes the plain mix's alpha byte as zero — the blend masks
  the green byte away and the alpha byte with it (`blend_functor_c.h:668-670`)
  — while its *graphics* path mixes the alpha with the phase
  (`reference/cpp/core/visual/ogl/RenderManager_ogl.cpp:3265-3268`, whose script
  the plain and the additive type share, `:3274`); the reference's own two
  paths therefore disagree, and its shader comparison says so
  (`TEST_SHADER_IGNORE_ALPHA`, `:3270`). This port follows the graphics path
  on **both** of its paths — the CPU blend (`engine/src/trans/mod.rs`) and the
  cross-fade program (`engine/shaders/crossfade.frag`, which takes the mix
  from the uniform the transition's effect draw writes) — so the headless
  result and the desktop show the same transition, and both match the build
  the user compares against. Two residuals remain against the software path.
  Its plain mix writes a zeroed alpha byte: that is not observable in the
  drawn result — a destination that ignores its alpha is drawn opaque — but
  it is observable in the alpha byte of the transition frame the CPU blend
  writes. Its alpha-vs-alpha mix takes the share from the byte table, whose
  rule for a transparent destination (`blend_functor_c.h:689-707` with the
  table at `tvpgl.cpp:224-251`) is 255 where the graphics path's
  `d.a * opacity / (… + 0.0001)` is zero, so a transparent source covers
  nothing here and covers everything there. The port's own two paths differ by
  at most one 8-bit level per channel, because the CPU path reads the share
  from a byte table and the program computes it in floating point — the same
  difference the reference's own two paths have.
* **The `wave` provider still mixes the four channels alike.** The
  reference's `wave` plugin picks its blend by the destination's type too,
  but it names the straight-alpha type alone (`reference/cpp/plugins/wave.cpp:238-246`,
  `LayerType == ltAlpha`), not the whole set of alpha-using types the core
  handlers name (`drawable.h:53-61`), so the generic handling the engine has
  does not single it out. The core cross-fade and universal handlers use the
  same three-way selection (`TransIntf.cpp:664-686` and `:737-761`) and are
  implemented; the `wave` provider keeps the four-channel mix.
* **The kinds without a program are blended on the CPU.** `universal`, `mask`
  and the seven `extrans` kinds need a per-pixel rule or a coordinate warp, so
  they have no program and `Trans::apply` blends them into the destination
  bitmap on every host, with the mix the destination's alpha handling selects.
  The cross-fade and the scroll have a program
  (`engine/shaders/crossfade.frag`), so a host that can run it — the desktop
  and the Android build — draws the transition with it. A host that cannot
  run the program blends the cross-fade on the CPU, and that blend is the
  one the program runs: the coverage mix for a destination with a straight
  alpha (`reference/cpp/core/visual/TransIntf.cpp:664-673`) and the plain
  mix for every other destination
  (`reference/cpp/core/visual/ogl/RenderManager_ogl.cpp:3265-3268`).
* **The shipped build's plugin surface is larger than the port's.** The
  shipped `textrender.dll` registers members the port does not have: `setFont`,
  `setStyle`, `timeScale`, `renderLines`, `contains`, `maxScrollOffset`,
  `maxScrollLine`, `calcLineOffset`, `getLinkNames`, `getLinkRects`,
  `getLinkCharacters`, `isLinkContains`, `getLinkOfPosition`,
  `defaultBigFontSize`, `defaultSmallFontSize`, `defaultAlign`, `defaultValign`,
  `defaultShadowColor`, `defaultShadowDiff` and `defaultEdgeColor` - adding
  them is a reviewed surface-lock baseline change.
* **The shipped build's `setOption` reads the option members** (`following`,
  `leading`, `begin`, `end`, `vertical`, `kinsoku_max`) where the reference
  tree's option deserializer does nothing
  (`reference/cpp/plugins/TextRender.cpp:137-158`), so the port's `setOption`
  still discards them and the game's message-layer path lays the text out
  with the compiled-in sets only.
* **The shipped build's default face is `normal`** (the reference tree's is
  `user`), and its colours are ARGB where the tree's are RGB.
* **The caption's centring is not the plugin's business.** The shipped build
  stores `align`, `valign` and `shadowdiff` and never reads them back, so the
  caption's offset comes from the game's own `FilterDrawTextParam`, which is
  defined in no archive of the shipped game.
* **The container layer types still collapse.** `ltBinder` (0), `ltEffect` (6)
  and `ltFilter` (7) read back as `ltAlpha` (2)
  (`natives/visual/layer/blend.rs`), so the resolution table's default arm
  (`dfOpaque`, `LayerIntf.cpp:1611-1613`) is unreachable and those layers
  resolve to `dfAlpha`; the reference gives them no image, so no face-sensitive
  operation can observe the difference there. A second parentless layer keeps
  the constructor's type and hit threshold here: the reference gives every
  parentless root its own manager and the opaque type and the zero threshold
  (`LayerIntf.cpp:463-472`), but its draw devices take one manager per window
  (`BasicDrawDevice.cpp:478-487`, `PassThroughDrawDevice.cpp:345-357`), so the
  second root raises there and its type and threshold are never observed; the
  per-window model is §2's residual.
* **What a fresh layer's image starts as is not established.** The reference's
  primary layer and a fresh `Bitmap` both start from the shared initial
  bitmap (`reference/cpp/core/visual/LayerIntf.cpp:214-220`,
  `reference/cpp/core/visual/BitmapIntf.cpp:41`), whose size and content the
  tree does not say: the holder that owns it is not vendored. Ours starts from
  an empty image that the size change fills with the layer's neutral colour -
  the reference's opaque white for the primary layer, the transparent white for
  a layer with a parent. Whether the reference's initial bitmap leaves any
  region of the grown image untouched is therefore an open question, not a
  known divergence.
* **The window's outer-rect members report the platform window's values,
  not the reference frontend's.** The reference's window form ignores
  `setPos`, `setMinSize` and `setMaxSize`, and its getters report
  `left`/`top` = 0, `minWidth`/`minHeight` = 0, `maxWidth`/`maxHeight` =
  1920/1080 and `borderStyle` = `bsNone`
  (`reference/cpp/core/environ/impl/TVPWindow.h:97-124`, the block the
  frontend marks "dummy function"; the native class only forwards,
  `reference/cpp/core/visual/WindowIntf.cpp:855-884`). Those are the
  Cocos2d frontend's values, not the engine's: the engine keeps whatever
  the form reports (`reference/cpp/core/visual/impl/WindowImpl.cpp:1559-1660`),
  and the engine-level rule in this family is the full-screen guard, which
  is implemented (`reference/cpp/core/visual/impl/WindowImpl.cpp:1183-1188`).
  Ours reports the values the platform window has, so a script that reads
  `win.maxWidth` sees what the platform says rather than the frontend's
  1920 — the divergence is scoped to the frontend's stub values.
* **A negative window size is clamped to zero.** The engine forwards the size
  it was given to the window form without validating it
  (`reference/cpp/core/visual/impl/WindowImpl.cpp:1583-1588`), and the
  engine models a layer's size as unsigned
  (`reference/cpp/core/visual/LayerIntf.cpp:2250-2252`), so neither raises
  nor clamps a negative window size. Ours clamps it to 0 because the L2
  window size is unsigned (`crates/engine/src/scene.rs`,
  `WindowState::inner_size`). A signed L2 size would carry the value the way
  the reference does; until then a negative size is a zero size here.
* **`Window.update(type)` cannot narrow the redraw.** The argument handling
  is the engine's own and is implemented: the type is read from the first
  argument, and only when a second argument is present
  (`reference/cpp/core/visual/WindowIntf.cpp:769-778`; the type is
  `utNormal`/`utEntire`, `reference/cpp/core/visual/WindowIntf.h:36-39`).
  What the type *does* is the frontend's: the reference's window form
  ignores it (`reference/cpp/core/environ/impl/TVPWindow.h:458-467`) and
  ours is drained without being read (`crates/app/src/game.rs`), so an
  update redraws the whole window in both.

* **The greyscale weighed the red and the blue the other way round.** The
  reference's grey is `(19*R + 183*G + 54*B) >> 8`: the packed pixel word's
  low byte carries the weight 19, the second byte 183 and the third byte 54,
  the sum is shifted right by eight and written to all three colour bytes
  while the alpha is held (`reference/cpp/core/visual/tvpgl.cpp:10350-10400`,
  the weights at `:10359-10365`; the shader spells the same ramp as 0.0743 /
  0.7148 / 0.2109, `reference/cpp/core/visual/ogl/RenderManager_ogl.cpp:3970-3972`).
  The word holds the image's RGBA planes little-endian, so its low byte is
  the red plane (`reference/cpp/core/visual/LayerBitmapIntf.h:19-21` stores a
  colour in that byte order, `reference/cpp/core/visual/impl/LayerImpl.cpp:21-31`
  names the conversion, `reference/cpp/core/visual/RenderManager.cpp:346-350`
  reads the word back as the texture's RGBA planes). Ours weighed the red 54
  and the blue 19, so a pure red pixel came out at 53 instead of 18; the
  weights are now the reference's. The gamma ramp needed no change: the
  reference builds a table per channel and applies the red table to the
  word's low byte, the green table to the second byte and the blue table to
  the third (`reference/cpp/core/visual/tvpgl.cpp:10405-10460`,
  `:10473-10486`), which is what ours does.

* **The box blur's kernel and its alpha plane are still ours.** The blur
  averages every colour channel with the same weights, so the byte order
  cannot reach it. The reference has two implementations and they do not
  describe the same blur: the live one is a shader that sums nine samples
  and divides them by nine, with the samples at the corners and the edge
  midpoints of the blur area
  (`reference/cpp/core/visual/ogl/RenderManager_ogl.cpp:3991-4005`), while
  the other one - compiled out - averages the whole `(2x+1) x (2y+1)` window
  (`reference/cpp/core/visual/LayerBitmapIntf.cpp:4158-4406`, the `#if 0`
  at `:4090` takes it out of the build, and the call site is compiled out
  too, `:4424-4444`). Ours averages the whole window, which is the
  compiled-out one's rule. The alpha plane follows the kernel in both: the
  shader divides it by nine and the window's average divides it by the
  sample count (`reference/cpp/core/visual/argb.cpp:43-49`), while ours
  holds the alpha when the member is called with `isalpha` false
  (`natives/image_function.rs`). Closing this needs the reference's kernel
  to be settled first.

* **A province image with no 8-bit index plane raises instead of producing
  one.** The province plane is the image's own 8-bit sample — the palette
  index of a palettized image, the gray level of a grayscale one — and the
  port reads it through the L1 index-plane decode
  (`crates/platform/media/src/image_decode.rs`, `decode_index_plane`), which
  raises `MediaError::Unsupported` for a truecolour image, for an image with
  an alpha channel and for every non-PNG format. The reference loads the
  province image as a palettized bitmap whose plane keeps the palette
  indexes (`reference/cpp/core/visual/LayerIntf.cpp:2893-2914`,
  `reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1709,1838`) and the PNG
  loader leaves the 8-bit plane alone
  (`reference/cpp/core/visual/LoadPNG.cpp:278-290,1092-1116`); what the
  reference does with a 24-bit province image could not be read here, so the
  port does not guess a conversion and does not read a colour as a plane.
  Recorded as an approximation with its reference gap (D36): a game whose
  province image is a truecolour PNG fails the load where the reference
  produces a plane. The palettized and grayscale cases — the ones a map
  image uses — are exact.
* **The `<image>_p` province convention is not implemented.** The reference's
  `LoadImages` computes a province name from the image's name — the name
  without its extension, plus `_p`, plus the extension of the file it found
  — and loads that file as the layer's province plane when it exists
  (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1662-1680`,
  `reference/cpp/core/visual/LayerIntf.cpp:2847-2875`). The port's
  `loadImages` does not: only an explicit `loadProvinceImage` loads a plane
  (`crates/compat/src/natives/visual/layer/pixels.rs`). The convention is the
  KAG map's own naming — a map image `title_bg_main` and its plane
  `title_bg_main_p` — so a title that arms its map with the convention alone
  has no clickable region. The map's own tag (`[mapimage]`) names the plane
  explicitly and is unaffected; see `docs/code/compat/kag/map.md`.
* **The text layout breaks the line on `%n` and on `newline()`, where the
  tree build does neither.** The tree build's `%` switch knows no `n` escape
  (`reference/cpp/plugins/TextRender.cpp:483-688`) and raises
  `expected any of 'fbiseBSrCRLpdwD0123456789'` on it, and its `newline()`
  is a stub that only logs a warning (`:310`, registered at `:1076`). The
  shipped build breaks the line on both: its `%` dispatch selects the `n`
  case (`textrender.dll`, wamsoft `textrend` 1.0.0.1, sha256[:12]
  `44d7b0566c2f`, the case at `0x1000c42e`) and breaks the line through the
  same routine as its `\n` escape (`0x10007440`), and its `newline` method
  (at `0x1000a0e0`) does the same. A game needs it: the scenario text of the
  title under test carries `%n;` as its own newline markup — 835 times over
  29 PSB scenario files — and it uses the count in front of the `;` as well
  (`%n2;`, `%n5;`, `%n6;`), so the escape is the paragraph break of that
  game. The port therefore breaks the line on `%n` (with the count the
  shipped build reads) and on `newline()`
  (`crates/compat/src/natives/plugins/text_render/layout.rs`,
  `crates/compat/src/natives/plugins/text_render/mod.rs`). Scope: the text
  layout's newline handling; the surface is unchanged (`newline` was already
  registered). Recorded as an approximation with its reference gap (D36); the
  shipped build is the oracle (D38). Two of the four shipped builds carry the
  escape (`44d7b0566c2f` and `da1c09f846aa`) and two do not
  (`0a014cc2b581` and `f180790ea6d1`), so the escape is a per-build
  extension: the games whose scenarios use it ship a build that has it.

### 4.2 A frame that cannot be presented pays for the render nobody sees

The engine uploads its textures and composites the device work before it asks
the backend for an image, and the backend acquires the image inside its
`render` call. A frame whose swapchain hands out no image therefore pays for
the uploads and the composite and then draws nothing.

* **The render crate needs a two-phase frame.** The Vulkan presenting state's
  `render` acquires, records, submits and presents in one call
  (`crates/platform/render/src/vulkan/mod.rs`); splitting it at the acquire
  into `prepare_frame` and `draw_frame` lets the engine ask for the image
  before it does the work the image carries.
* **The uploads and the device composite move behind the prepare.** The
  engine's texture uploads and the device composite then run only when an
  image is in hand.
* **The projection is not skipped.** The `after_project` hook is given the
  set of drawn layers, and a self-updating transition steps only when that
  set says its layer was drawn; a frame that skipped the projection would
  hand the hook a different set, and the transition would step in another
  frame, which changes the transition's wall-clock duration. The projection
  stays where it is.
* **The "will this frame draw?" rule has to become explicit and exact.**
  Today a frame draws when the scene is dirty, and the scene is marked dirty
  by the uploads and by the composite (`mark_dirty`). Once the uploads and
  the composite move behind the prepare, the flag they set is set too late
  to decide, so the rule needs its own exact form: what a frame knows before
  the prepare about whether it has something to draw.

The pacing, the presentation budget and the skip behaviour stay as they are:
a frame with nothing to show does not draw, and a frame that gets no image is
reported the way it is today.

### 4.3 The device composite draws the games' trees

Landed: a node carries the fact that its source is read as an opaque image —
`RenderNode::opaque_source` — honoured by the software compositor
(`crates/platform/render/src/cpu.rs`) and by the Vulkan program (the `flags`
member of the push-constant block, read by `textured.frag` and
`solid.frag`), and `subtree_render_tree` (`crates/engine/src/layer_ops.rs`)
maps the copy of an opaque source onto `BlendMode::Replace` at full opacity
and `BlendMode::SourceOver` below it, which is the reference's
`CopyOpaqueImage` and its constant-alpha twin. The refusal that sent the real
games' trees to the CPU composite is gone; the CPU composite is now the
fallback for the trees the device names itself and cannot draw: a coverage
plane, a scaled image, a source without a texture, a face that stores its
alpha differently, and a draw that holds the destination's alpha (§4.1).

* **What the change is worth is not measured yet.** The transition routes'
  frame times decide it; the run in §17.2 of
  [`docs/perf.md`](docs/perf.md) is the one to repeat.
* **The region's reconstruction is what makes the device path worth taking.**
  Measured on the device path alone (the Vulkan backend, a debug build, a
  640×480 plane with a 64×64 sprite, on a quiet machine): the composite of
  the whole plane costs **15.71 ms** and the composite of the 96×64 region
  costs **0.44 ms**. The upload follows the region: 24 KB against the whole
  plane's 1.2 MB.

### 4.4 A move marks the parent alone

Landed: a layer moves through `Scene::set_layer_offset`, which marks the
parent's region with the old placement and the new one and leaves the
layer's own content current, the way the reference's `SetPosition` does
(`reference/krkr2/cpp/core/visual/LayerIntf.cpp:2203-2218`; `ParentUpdate` at
`:6370-6382`, "called when layer moves"). `Scene::update_layer` is
content-only again, and the compat's `setPos`, `left` and `top` use the seam.

What is left is three movers that still write the offset through
`Scene::layer_mut`: that marks the layer's own content and travels up the
chain at the *new* offset, so the place the layer left is never marked.
They are the video overlay's `setPos` (`crates/compat/src/natives/video.rs`),
the PSD placement (`crates/compat/src/natives/plugins/psd_file/mod.rs`) and
the transition `Swap` (`crates/compat/src/natives/visual/layer/transitions.rs`).
Each is the shape just fixed, and the seam each needs exists; the swap also
moves layers between parents, which `set_layer_offset` does not cover.

### 4.5 The motion pose still allocates and uploads an offscreen per frame

Landed: the pose reads the target image through the non-mutating accessor, so
it no longer invalidates the target layer's cached subtree composite every
frame, and a draw source's texture is filled once and not re-sent while its
pixels do not change. Landed again: a clipped item is no longer rendered into
an offscreen of its own — the clip is a rectangle of the draw list, and the
item's pixels are the icon's texture, which the device holds already. What is
left is the group's surface: the stencil-composite group still creates, fills,
uploads and destroys a surface per frame
(`crates/compat/src/natives/plugins/motion_player/player.rs`: the group's
surface is created at 2202, filled at 2267 and handed to the scene at 2323;
the mask's own surface is created at 2281; the sources are pruned at 1773).

* **The next step is reusable offscreen buffers with stable source ids**, so
  that a frame allocates nothing and uploads nothing that did not change. Two
  hazards come with it: a reused offscreen needs the dirty story the layer
  bitmaps already have (`crates/engine/src/scene.rs`, `BitmapState.dirty` at
  391 and `dirty_region` at 398), and the number of live groups is the
  constraint — a 1920×1080 RGBA8 surface is about 8 MB against the decode
  pool's 256 MiB budget (`crates/engine/src/jobpool.rs:327`), so the buffers
  that stay alive are what bound the frame's memory.
* **The replacement path must take the pixels at a later content revision.**
  Two facts make it an obligation on that step: a draw source's pixels do not
  change while the source lives, and the scene's content revision is the
  record of which pixels a source's texture holds. The step replaces a
  source's pixels, so it must do that at a later revision than the one the
  texture was filled at; if it does not, the texture keeps the old pixels and
  the pose draws a stale picture with no error.
* **The stencil-composite group needs a per-pixel alpha mask, so it stays on
  the CPU.** Its mask is the group's own alpha cut by the mask layers' alpha
  (`reference/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:456-472`), and
  a rectangle clip cannot express it. The group surface is the one surface
  the pose still allocates per frame.
* **The mesh, the vertices and the shape bounds are rebuilt for every node
  on every frame** (`refresh_geometry` at
  `crates/compat/src/natives/plugins/motion_player/player.rs:1064`,
  `refresh_node_geometry` at 3322): the grid points are a fresh vector per
  node per frame. A node whose mesh does not deform could keep its points.
* **Every drawn icon builds its chunk request again** (`IconChunks::new` at
  `crates/compat/src/natives/plugins/motion_player/player.rs:2994` and 3056):
  three to four path strings per icon per frame. The request names the
  chunk's own path, so it can live with the icon.
* **The tint table grows with the number of distinct vertex colours** and is
  only emptied by `clearCache` (`tinted` at
  `crates/compat/src/natives/plugins/motion_player/player.rs:171`,
  `tinted_source` at 2753): every entry is a full tinted bitmap the scene
  keeps alive. A motion that animates its colours grows the table and the
  memory with it.


## 5. Dialogs and popups

The reference draws its own popup: `MenuItem.popup` calls `TVPShowPopMenu` and
returns `1` (`MenuItemImpl.cpp:309-315`), pushing the engine-drawn form at
`InGameMenuForm.cpp:14-115` whose activation removes it and fires the item's
`onClick`. Build that form behind L2 menu state (`docs.old/audits/menu-popup.md`); a
native OS popup would be a deliberate divergence, and Linux has nothing to call
(the XDG portal has no menu interface).

* **The in-game system menu is not drawn at all.** `menu_item_popup`
  (`natives/menu_item.rs`) keeps the tree in `MenuState` and returns `1` without
  drawing, so a title that gates settings behind a popup leaves the player
  stuck. Rows from `MenuState` → hit-test → activation → remove + `onClick` is
  the fix.
* **The `WIN32Dialog` surface is incomplete.** `register`
  (`plugins/win32_dialog/mod.rs`) installs only the class constructor and
  `messageBox`; `Header`, `Items`, `Bitmap`, `Blob`, `SolidBrush`,
  `getOctetAddress`, `getStringAddress`, `getStringFromAddress`,
  `initCommonControlsEx` and the instance API remain.

## 6. Core natives

* **The remaining recorded gap that gates `cargo test -p tjs`.** The fixture
  is in the tree with the engine's answers recorded, and the test is
  `#[ignore]`d with the reason, so the suite stays green while the evidence
  stays visible:
  * a divergence the recorded rows cannot see: `Array.split` answers a **fresh**
    array where the engine answers the receiver itself, so a script's
    `var r = a.split(...); r === a` is 0 here and 1 there. On the engine-backed
    path the corpus takes, `Array` is the engine's class reached through a
    `CHandle`: the engine's `split` returns its receiver, but the bridge wraps
    that answer in a second `CHandle`, and `===` compares the two handles by
    pointer and by their own retained ids, which differ for two retentions of
    one engine object. The Rust `Array` class is not installed when the global
    has an engine fallback, so its receiver answer never runs. Making it exact
    needs canonical engine identity for a `CHandle` (bridge) or a call-surface
    rule that answers the receiver for `Array.split` on both the instance and
    class-object routes. No corpus case records this until one of those lands.
  * `crates/tjs/tests/trace_live.rs` — `Scripts.getTraceString` while a
    call is running. A frame reads `"inner at code position 3"` where the
    engine names its block, line, context kind and member. The trace column
    owns this; the failed-call trace (`FrameTrace` with a placed frame) now
    names the script and line, and the live form needs the same data at the
    moment a native asks.
* **C6/C11** `Font.rasterizer = n` raises for `n != 0` (`font.rs`
  `font_rasterizer_set`) where the reference ignores an out-of-range value
  (`TVPSetFontRasterizer`, `LayerBitmapImpl.cpp:94-101`), and
  `Font.getList(flags)` accepts `flags` and ignores it (`font_get_list` takes
  `_argv`) where the reference passes it to `GetFontList`
  (`LayerIntf.cpp:11977`).
* **The font resolution swallows every candidate's error.** The face is a
  comma-separated candidate list, and each candidate is tried through the
  registered faces, the attached storage and the host's system fonts
  (`crates/compat/src/resource.rs`, `resolve_face`). The loop keeps the first
  candidate that resolves and drops the error of every candidate that does
  not, so a failed host font scan, an unreadable storage and an unusable font
  file all reach the caller as one thing: the face does not exist. The three
  have to stay apart - the text side already carries the typed errors - so
  the caller can tell a host with no faces from a storage it could not read
  and from a font file it could not use.
* **C14 (coverage)** `native_parity.py` checks `reference/cpp/core/**/*.cpp`
  only: plugin surface is machine-checked by `plugin_parity.py`, but plugin
  *behaviour* rests on the audits alone; `Mouse`/`Key` are in neither map (§7).

## 7. Input / audio / video

* **M3 (P2, deferred until the Rust TJS VM)** the window-close handshake is
  not wired: `onCloseQuery` is a no-op and `CloseRequested` exits before the
  script close hook runs, so the title Continue/suspend save is never written.
  The close/save/exit chain is deferred with the VM replacement.
* **M5 (P2)** `getVisBuffer` reads the decoded source, not the device ring
  (`natives/sound.rs`); a positive `sampleAhead` past the decoded end yields
  silence where the reference reads the ring (`ahead = 0` is exact).
* **M8 (P1)** `Layer.openMovie`/`startMovie` raise where the reference logs and
  returns void (`layerExMovie.cpp:160-171`), so a `try/catch` observes a
  different outcome (`natives/plugins/layer_ex/movie.rs`).
* **M9 (P2)** window-level `onMouseEnter`/`onMouseLeave`/`onDoubleClick` are
  synthesized although the reference only declares them
  (`WindowIntf.h:465-485`); `onMouseDown` does not first run `PrimaryMouseMove`
  and `onMouseUp` does not re-check the layer under the cursor
  (`LayerManager.cpp:374-420`); `Mouse`/`Key` are port-only; `PlayStatus` lacks
  `"ready"` (`VideoOvlIntf.cpp:73,84`).
* **M9b/M9c (P2)** `Window.useMouseKey` is stored and never acted on — the
  reference's `InternalKeyDown` turns `VK_RETURN`/`VK_SPACE`/`VK_ESCAPE`/pad
  keys into synthetic mouse events while it is on (`TVPWindow.cpp:648-707`).
  `Window.postInputEvent` dispatches to the first window and its focused layer
  instead of `this` window: right for single-window titles, wrong for
  multi-window ones (`docs.old/audits/stub-inventory.md` §Remaining).
* **HE-AAC decode is unverified end to end.** The built-in decoder has no SBR
  synthesis, so an HE-AAC track is handed to the platform backend (FFmpeg on
  Linux, MediaCodec on Android). There is no committed HE-AAC fixture — the
  test game's HE-AAC voice track is not committed — so the SBR band is
  unverified here, and the Android path has never run on a device.
* **Input imprecisions** needing a decision or a source: click/double-click
  timing (30 frames, double on the second **release**, where Windows fires on
  the press); `onTouchScaling`/`onTouchRotate` never synthesized; layer-native
  `action` forwarding only from the window path.
* **IME / on-screen keyboard is incomplete.** Linux splits `Ime::Commit` per
  character into `onKeyPress`, with no xkb/keymap or dead-key handling;
  `Window.imeMode`/`Layer.imeMode` are stored and never acted on. **Android
  drops text input** (`crates/android/src/input.rs` ignores
  `TextEvent`/`TextAction`) and never requests the soft keyboard, so a title
  that asks the player to type a name cannot.
* **The audio's playback cap is an explicit decision, not a side effect.** One
  frame may advance the mixer by at most `KRKR_RS_AUDIO_MAX_CHUNK_MS` (250 ms
  by default, `crates/app/src/audio.rs`); a longer frame leaves the playback
  that much behind the wall clock and reports it with a `warn`. The cap
  bounds the buffer one write produces, so a single write cannot jump the
  device's queue past its bound, and the picture is bounded by the same cap
  so the two fall behind together. The reference has no such cap: its mixer
  is fed by the device's own callback (`WaveMixer.cpp:342`), so its playback
  follows the device's real-time consumption and never lags — and its
  script-visible voice position follows that same consumption
  (`WaveImpl.cpp:3147`), not the tick count. The port keeps that shape (the
  rendered position on the frame clock, the device's latency subtracted), so
  the divergence is the *cap*: a frame longer than the cap plays behind.
* **The timer's replay is bounded by the capacity, not by the reference's
  starvation guard.** The reference's timer thread wakes at the next deadline,
  so a slow frame never reaches its `n > 40` branch, and it posts
  `min(n, cap - count)` events (six by default,
  `reference/cpp/core/utils/TimerIntf.cpp:69-111`,
  `reference/cpp/core/utils/impl/TimerImpl.cpp:112-148`). The port's registry
  is pumped by the frame, so a frame longer than forty intervals *is* the
  starved-thread case: it replays the whole backlog in one call and the
  delivery queues the capacity's worth, where the reference's guard would
  deliver one event. The divergence is the port's model of a thread (D36):
  closing it means a timer thread in L2 plus a cross-thread post queue, which
  is the same gap as the entry above.
* **The script's tick count samples the clock source live, but its epoch is
  local.** `System.getTickCount` reads the source the frames are paced from, so
  it moves inside a frame and a script that waits on it terminates. The
  reference's counter counts from the platform's monotonic origin
  (`reference/cpp/core/utils/TickCount.cpp:112-118`,
  `reference/cpp/core/environ/linux/Platform.cpp:271-276`), while this one
  counts from the run's start, so a script that treats the value as an absolute
  (rather than a difference) sees a different base. No shipped title was seen
  to depend on the base.
* **The video advances on the frame clock, not on a media clock.** The
  reference's movie player runs on its own timeline, off the frame
  (`VideoPlayer.cpp:538`, `:1813`); only its *presentation* is on-frame,
  gated on the player's own PTS (`KRMovieLayer.cpp:45-67`). The port advances
  the overlay by the engine clock's elapsed time, bounded by the audio cap, so
  the picture runs at the frame rate and drifts against the media timeline
  whenever the two rates differ. That is an approximation with a known
  reference gap (D36): the position the script reads is the overlay's own
  position, and the movie's own voice is resynced to it, so the picture and
  the sound stay together — but neither follows the media clock the reference
  uses.
* **The picture runs on the frame clock and the sound follows it.** The
  reference presents a picture when the player's own clock has reached the
  picture's timestamp
  (`reference/cpp/core/movie/ffmpeg/KRMovieLayer.cpp:45-55`), and the sound
  is placed against the picture
  (`reference/cpp/core/movie/ffmpeg/VideoPlayerAudio.cpp:257-268`): the
  sound follows the picture, never the other way round. The port had the two
  inverted - the picture took the audio device's voice position while the
  voice was pushed back onto the picture - so with an audio queue deeper than
  the 0.25 s drift threshold the two dragged each other back to zero every
  frame, and the movie looped its first fraction instead of playing
  (`crates/compat/tests/video.rs`,
  `the_picture_keeps_advancing_with_a_deep_audio_queue`).
* **The movie's sound is heard behind the picture by the device's queue.**
  The reference's audio clock is the picture's position plus the audio
  device's delay (`reference/cpp/core/movie/ffmpeg/VideoPlayerAudio.cpp:264`),
  so the sound is heard when the picture is shown. The port schedules the
  voice at the picture's position and the voice's rendered position runs
  ahead of the audible one by the device's queue depth
  (`crates/engine/src/sound.rs`, `SoundChannel::output_latency`), so the sound
  is heard that much later than the picture. A fixed latency, not a drift:
  the voice is corrected against the picture whenever the two differ by more
  than the drift threshold. Recorded as an approximation with its reference
  gap (D36).
* **The movie's picture is copied into the layer instead of being assigned
  as its image.** The reference hands the decoded picture to the layer as its
  main image (`reference/cpp/core/visual/impl/VideoOvlImpl.cpp:553-610`), so
  a picture that does not change costs nothing. The port copies the pixels
  into the layer's bitmap every frame
  (`crates/engine/src/video.rs`, `present_frame`), which is a full-frame copy
  for a 1280x720 picture: the cost driver of the looping effect clips, and
  the reason the frame time grows with the picture's size. Recorded as an
  approximation with its reference gap (D36).
* **The hit test is quadratic when the candidates decline it.** The reference walks
  the layer tree once (`reference/cpp/core/visual/LayerIntf.cpp:3311-3361`),
  while the port calls `Scene::layer_hit_next` once per candidate and each call
  rebuilds the whole window layer order and re-walks it from the front
  (`crates/compat/src/event.rs`, `crates/engine/src/scene.rs`). Measured: 30,
  194, 1724, 6025 and 22257 us per move for 1, 8, 32, 64 and 128 declining
  layers - 22 ms for one mouse move at 128 layers. A game has to decline the
  hit test explicitly to reach it, so it is not the common path, but it is a
  cliff. The fix is a search that keeps the order and advances through it, so
  it changes the engine's hit-test contract and belongs in its own change.
* **The deferred input queue grows without bound.** The dispatch budget is
  wall-clock time and the queue replays in arrival order and never drops an
  event, so with a finite budget arrivals that outpace it accumulate; the
  queue's own per-frame cost is linear in its length. The reference has no
  budget at all (it drains the queue in arrival order), so the 4 ms default is
  a knowing approximation; an adapter built with
  `with_dispatch_budget(Duration::MAX)` drains the whole batch. A storm of 1000 moves takes 26
  frames to drain at the default budget.
* **The move event's discardable mechanics are not readable in the vendored
  tree.** The reference marks the window's move event discardable
  (`reference/cpp/core/visual/WindowIntf.cpp:361-372`) and the tree's own
  backend posts the move input event with the same flag
  (`reference/cpp/core/environ/impl/TVPWindow.cpp:287-292`), but the queue
  code that replaces a pending event is not in the tree. The port keeps at
  most one pending move per batch and delivers the newest, which is the
  documented meaning of the flag; the exact replacement mechanics are
  recorded here rather than claimed as verified.
* **A failing audio track fails the video open.** The video open decodes the
  whole audio track (`crates/platform/media/src/video/ffmpeg.rs`), so a
  container whose audio track cannot be decoded cannot be opened at all,
  while the reference opens the picture and the sound independently
  (`reference/cpp/core/movie/ffmpeg/VideoPlayer.cpp:2633-2669`). The error
  contract for a broken audio track needs its own decision: the picture
  should open, and the sound should report the failure.

## 8. File system / XP3

* **F3/F4 (P1)** the "current path" is the loose app directory rather than the
  project archive (`crates/engine/src/storage.rs` `find_recorded`;
  `SysInitImpl.cpp:160-165`), so a loose file wins over the project-archive
  entry; and `find` also searches **every** mounted archive after the auto paths
  where the reference searches only the current folder then the auto-path table
  (`StorageIntf.cpp:1060-1105`). On-demand auto-path opening is implemented;
  these orderings are not.
* **F6/F8–F14** `Storages.getFullPath`/`getPlacedPath` return a normalized
  relative name or `arc>entry`, not the full `file://domain/path`
  (`natives/storages.rs`). `getLocalName` on a miss returns the input (the
  reference's file-media path needs an oracle decision);
  `isExistentStorageNoSearchNoNormalize` is case-sensitive on the host; host
  write semantics un-investigated.

## 9. KAG parser / plugin residuals

* **PN2 (P1)** the `xp3_filter` buffer is a TJS `Array` carrying `ptr`/`count`
  because the C ABI cannot expose a borrowed byte slice as a native object, and
  the filter script resolves free names against the game's global scope (the
  reference keeps them in a sub-engine), so a `global.x = …` there is visible to
  the game (`natives/plugins/xp3_filter/mod.rs`).
* **PN3 (oracle)** the vendored `reference/cpp/plugins/json/jsonPlugin.cpp` is a
  demonstration (`evalJSON` returns its input; `evalJSONStorage` does not
  parse), so the port implements real JSON semantics through `serde_json` plus a
  byte-exact writer; that divergence needs a docs entry outside the module
  comment, and has none.
* **PN5/PN8 (P2)** `dirlist` does not apply the reference's regular-file and
  directory filter (`dirlist.cpp:42`) because the delegated `Storages.dirlist`
  exposes no file-type field; `windowEx`'s `ncht*` are read-only getters where
  the reference registers writable data members (`windowEx.cpp:935-960`); and
  `plugin_parity.py` cannot see post-registration globals (`global.X = …`), so
  `getDirList`, `drawFFTGraph`, `FILE_ATTRIBUTE_*` and `ShortCutInitial*` have
  no coverage.

## 10. Native plugins

* **`Plugins.link` answers the outcome instead of `void`.** The reference's
  `Plugins.link` calls `TVPLoadPlugin(name)` and returns without setting a
  result (`reference/cpp/core/plugin/PluginImpl.cpp:300-311`), and
  `TVPLoadPlugin` only loads the module and logs success or failure
  (`reference/cpp/core/plugin/PluginImpl.cpp:48-56`), so the call is `void`
  there. A script that tests the result cannot learn from it whether the
  plugin's surface is there, so the port answers `1` for a linked plugin and
  `0` for a name with no emulation — an unported link stays falsy and absent,
  and a ported one is truthy. Scope: the script-observable return value of
  `Plugins.link`; the member list is unchanged. Recorded as an approximation
  with its reference gap (D36).
* **`Scripts.propGet` ignores the caller's flag for the read.** The reference
  passes the flag to `PropGet` (`reference/cpp/plugins/scriptsEx.cpp:890-905`),
  so `Scripts.propGet(obj, key, Scripts.pfIgnoreProp)` returns the raw member;
* **`Scripts.evalStorage` runs a script-shaped storage.** The reference
  evaluates it as an expression: `evalStorage` passes `isexpression = true`
  (`reference/cpp/core/base/ScriptMgnIntf.cpp:1335-1354`) and
  `TVPExecuteStorage` selects the expression compiler
  (`reference/cpp/core/base/ScriptMgnIntf.cpp:805-808`), so a storage whose
  text is a class or function definition is a grammar error there. The port
  evaluates first and, when the evaluation fails, runs the same text as a
  script, so a game that loads its own class definitions through this member
  works. Scope: the member's expression-versus-script handling; a storage
  that is an expression and raises at run time is evaluated twice. Recorded
  as an approximation with its reference gap (D36).
  the port calls the default member instead
  (`crates/compat/src/natives/plugins/scripts_ex/mod.rs`).
* **A script window starts visible; the reference starts it hidden.** The
  reference creates every script window hidden
  (`reference/cpp/core/environ/impl/TVPWindow.cpp:58-63`) and shows it on
  demand, so a window that is not shown delivers no event
  (`reference/cpp/core/visual/impl/WindowImpl.cpp:1154-1158`). The port's
  `Scene::add_window` starts a window visible, which is used by the engine,
  the app and every compat test, so the change is port-wide.
* 35 of the 53 plugin names games ship have no emulation — the `**no**` rows of
`plugins/INVENTORY.md`, the DLLs being gitignored — so each is absent
(D14): one warning names the plugin, and nothing is registered for it.
Per plugin: recover the surface from the DLL with the `plugins/analysis/`
pipeline, emulate in `crates/compat/src/natives/plugins/<name>/`, register the
DLL name in `BUILTIN_PLUGINS`, add behaviour tests citing the DLL by path, hash
and function against a committed fixture — the DLL never loads at test time
(D38). Order: `plugins/analysis/PRIORITY.md`. `PackinOne` is the one unemulated
plugin real games actually link, so a storage proxy there needs behaviour, not
surface; `krmovie`/`yuzuex` need L1/L2 backends.
* **The shipped `textrender.dll` is not the reference's `TextRender.cpp`.**
  The game installs `textrender.dll` = wamsoft `textrend` 1.0.0.1 (2014),
  sha256[:12] `0a014cc2b581`; `reference/cpp/plugins/TextRender.cpp` is a
  different build of the same plugin name. They agree on the size, the
  spacing and the ruby defaults (24 / 6 / 10 / -2) and on the edge colour
  (`0x0080ff`), and they disagree on the style dictionary's member names:
  the shipped build reads `color`, `fontsize`, `linespacing`, `rubysize`,
  `rubyoffset`, `shadowcolor`, `edgecolor` and `linesize`, the reference
  reads `chColor`, `fontSize`, `lineSpacing`, `rubySize`, `rubyOffset`,
  `shadowColor`, `edgeColor` and `lineSize`. The game's own dictionary is in
  the shipped spelling (`sound.item` in the game's `default.tjs`: `color:
  0x442200`, `fontsize: 16`, `linespacing: 0`), so the plugin ignored it and
  the extra mode's music-list caption came out white at 24 px instead of the
  game's colour at 16 px. The port now reads both spellings, the lower-case
  one first (`crates/compat/src/natives/plugins/text_render/state.rs`,
  `style_member`; `crates/compat/tests/textrender.rs`).
  Four builds of the plugin exist and all four read the style dictionary in
  lower case only - `face`, `bold`, `fontsize`, `bigfontsize`, `smallfontsize`,
  `rubysize`, `rubyoffset`, `color`, `shadow`, `shadowcolor`, `shadowdiff`,
  `edge`, `edgecolor`, `linespacing`, `pitch`, `linesize`, `align`, `valign` -
  and no build reads a camelCase style member: those names are the class
  properties. The game reads the lower-case members out of its own style
  dictionary (`system/messagelayer.tjs`), and its own `smallsize` key is the
  game's vocabulary, not the plugin's - the builds read `smallfontsize`. The
  port reads what the shipped build reads, so the tree build's camelCase
  spelling and the shipped build's lower-case one both work.
  In the vendored tree `Plugins.link("textrender.dll")` registers the tree's
  own build - the loader resolves only statically compiled modules
  (`reference/cpp/core/plugin/PluginImpl.cpp:145`,
  `reference/cpp/core/plugin/ncbind.cpp:14-28`) and the tree's module name
  lower-cases to the same key (`reference/cpp/plugins/TextRender.cpp:5`) - so
  the game's shipped DLL never runs there, while a real engine loads the
  application's plugin directory and runs it. The tree and a real engine thus
  disagree about which build answers the link, and the shipped DLL is the
  oracle for this plugin's behaviour.
  Its `setOption` reads the option members (`following`, `leading`,
  `begin`, `end`, `vertical`, `kinsoku_max`) where the reference's option
  deserializer does nothing, so the port's `setOption` still discards them
  and the game's message-layer path (`setDefaultFromMessageLayer` passes the
  message layer's character sets) lays the text out with the compiled-in sets
  only. That is a behaviour change in the layout, and the reference tree says
  the option deserializer is a no-op, so it needs the integrator's decision.
  Still open, and a reviewed baseline change: the shipped build's class
  registers members the port does not have (`setFont`, `setStyle`,
  `timeScale`, `renderLines`, `contains`, `maxScrollOffset`, `maxScrollLine`,
  `calcLineOffset`, `getLinkNames`, `getLinkRects`, `getLinkCharacters`,
  `isLinkContains`, `getLinkOfPosition`, `defaultBigFontSize`,
  `defaultSmallFontSize`, `defaultAlign`, `defaultValign`,
  `defaultShadowColor`, `defaultShadowDiff`, `defaultEdgeColor`), and its
  style carries the big and the small font size and the shadow difference,
  which the port's style does not. Its `align`/`valign` are stored but never
  read by its layout, so the port's ignoring them is equivalent.
  The caption's *position* is therefore not the plugin's business: the extra
  mode's caption path (`txrend.draw`) puts the characters where the plugin's
  layout put them — the box's origin — and the offset comes from the game's
  own `FilterDrawTextParam("sound.txofs", …)`, whose function is in no
  archive of the shipped game (the patch's scripts call it, no script
  defines it), so the offset the shipped build uses cannot be read from the
  game either. The base class's caption path centres the text with
  `drawButtonCaptionWithAlign` (align 5, `x += (w - getTextWidth(text)) >> 1`,
  `y += (h - getTextHeight(text)) >> 1`) and the extra mode replaces that path
  with its own. Closing the centring needs the game's own offset dict and
  the text measurement, not the plugin.
* **The vendored tree's plugin loader never loads the `textrender.dll` the
  game ships; it registers the tree's own `TextRender.cpp`.**
  The tree's `Plugins.link` calls `TVPLoadPlugin`, which ends in
  `ncbAutoRegister::LoadModule` (`reference/cpp/core/plugin/PluginImpl.cpp:145`);
  `LoadModule` looks the lower-cased name up in the map of the statically
  compiled modules and loads nothing from the file system
  (`reference/cpp/core/plugin/ncbind.cpp:14-28`), and the tree's
  `TextRender.cpp` registers under `NCB_MODULE_NAME` = `TextRender.dll`
  (`reference/cpp/plugins/TextRender.cpp:5`), whose lower-cased key is
  `textrender.dll`. The `.tpm` autoload is not the path either: it scans the
  executable's folder, `system/` and `plugin/` for `*.tpm`
  (`reference/cpp/core/plugin/PluginImpl.cpp:74-88`), and the game ships
  `plugin/*.dll` and no `.tpm`. So in the tree the game's own DLL is never
  loaded and the tree's camel-case build answers every `Plugins.link`; a
  real KiriKiri2 build loads the application's plugin directory instead, so
  the game's own wamsoft `textrend` DLL is the one that runs there, it reads
  the lower-case names, and the caption comes out in the game's colour. The
  vendored tree and a real engine therefore disagree about which build of
  this plugin runs.
  The game links the plugin itself: `system/textrender.tjs` (in `data.xp3`)
  is compiled TJS2 bytecode whose top level is `global.TextRender = <the
  script's own class>` and then `Plugins.link("textrender.dll")` — the
  top-level object disassembles to `const %1, *3`, `spds %-1.*'TextRender',
  %1`, `cl %1`, `const %1, *0` (`textrender.dll`), `gpd %2, %-2.*'Plugins'`,
  `calld %0, %2.*'link'(%1)`, `srv %0`, `ret`. Nothing checks the result: the
  tree's `link` answers `1`/`0` while the engine it emulates returns void and
  reports nothing
  (`reference/cpp/core/plugin/PluginImpl.cpp:299-311`), and a failed link
  surfaces later as a missing `TextRenderBase`.
  The shipped DLL is the oracle for this plugin's behaviour (the rule for an
  unported plugin): the port honours the shipped build's vocabulary — both
  spellings, the lower-case one first — and cites the DLL build by hash and
  gates on the committed fixture
  (`crates/compat/tests/fixtures/textrender_dll_state.txt`,
  `crates/compat/tests/textrender.rs`).
* **The plugin ships in four distinct builds, and every one of them reads
  the style dictionary in the lower-case spelling only.**
  The inventory holds six copies of `textrender.dll` in four builds
  (`plugins/INVENTORY.md`): `da1c09f846aa` (233472 bytes — the copies in
  `plugins/1`, `plugins/3` and `plugins/7`), `0a014cc2b581` (220672 —
  `plugins/2`), `44d7b0566c2f` (233472 — `plugins/5`) and `f180790ea6d1`
  (199680 — `plugins/6`). All four carry the same version resource (wamsoft,
  `textrend`, 1.0.0.1, copyright (C) 2014) and are four different binaries.
  Two of the games on this host ship the plugin: the directory
  `Others/doinaka_brother` ships `da1c09f846aa` and the game under test
  ships `0a014cc2b581`; a scan of the 486 DLLs under `/mnt/DATA/Games` for
  the `textrend` version string and for the file name found no other copy and
  no renamed one.

  All four read the same style members, and all of them in the lower-case
  spelling: `face`, `bold`, `fontsize`, `bigfontsize`, `smallfontsize`,
  `rubysize`, `rubyoffset`, `color`, `shadow`, `shadowcolor`, `shadowdiff`,
  `edge`, `edgecolor`, `linespacing`, `pitch`, `linesize`, `align` and
  `valign`; the two 233472-byte builds read `wordbreak` as well. The
  camel-case names in their string tables — `chColor`, `fontSize`,
  `lineSpacing`, `rubySize`, `rubyOffset`, `shadowColor`, `edgeColor`,
  `lineSize` — are the class property names, and `shadowColor`, `edgeColor`
  and `shadowDiff` also name the character dictionary's members; none of
  them is a style dictionary member in any shipped build. The shipped
  build's style deserializer is the function at `0x100022a0` of the
  `0a014cc2b581` build: it pushes each member name as a wide string and
  reads the dictionary through one of three member readers, and no
  camel-case name is among them.

  The game writes that spelling itself. The configuration entry
  `"sound.item"` in the game's `default.tjs` (in `patch.xp3`) is
  `%[ face:SystemDefaultFontFace, edge:false, shadow:false,
  fontsize:SizeCoef(16), smallsize:SizeCoef(12), linespacing:0,
  color:0x442200, valign:0 ]` and carries the comment `// for TextRender`,
  and the game's `system/messagelayer.tjs` builds the same dictionary with
  `fontsize`, `linespacing`, `rubysize`, `rubyoffset`, `shadowcolor` and
  `edgecolor` while reading the plugin's camel-case class properties
  (`defaultFontSize`, `defaultChColor`, `defaultRubySize`,
  `defaultRubyOffset`, `defaultShadow`, `defaultShadowColor`, `defaultEdge`,
  `defaultEdgeColor`, `defaultLineSpacing`, `defaultPitch`, `defaultAlign`,
  `defaultLineSize`, `defaultFace`, `defaultBold`) back. The game's
  `system/textrender.tjs` reads the same camel-case properties and the
  character dictionary's `color`, `edgeColor` and `shadowColor`, and calls
  the shipped build's `setDefaultFromMessageLayer`, `setDefaultFont` and
  `setDefaultStyle`, none of which the tree's build has. The game was
  written against the shipped build, and the lower-case spelling is the one
  its dictionaries carry. It reads that spelling back too: the game's own
  `system/messagelayer.tjs` reads `rubysize`, `rubyoffset`, `shadowcolor`
  and `edgecolor` out of its style dictionary in `setFont`, `rubysize`,
  `rubyoffset`, `shadowcolor`, `edgecolor` and `smallsize` in
  `setDefaultFont`, `linespacing` and `linesize` in `setStyle` and
  `setDefaultStyle`, and `fontsize` in `addButton`, while the same methods
  read the plugin's camel-case `default*` properties. The lower-case names
  are the game's own, and they are the names the shipped build reads.

  The port's two-spelling read therefore covers every build a real game
  ships: the lower-case spelling is the only one the shipped builds use and
  the port reads it first, while the camel-case spelling is the reference
  build's (`reference/cpp/plugins/TextRender.cpp:137-158`) and no shipped
  build is that build. The oracle for the lower-case names is the shipped
  DLL by hash — the derived fixture for the `0a014cc2b581` build is
  `crates/compat/tests/fixtures/textrender_dll_state.txt` and the citation
  is in `crates/compat/tests/textrender.rs`.

  Two gaps are left in the port's `deserialize`
  (`crates/compat/src/natives/plugins/text_render/state.rs`), and both are
  gaps against the shipped builds:
  * the port reads `italic` and `fontScale` from the dictionary and no
    shipped build does: the shipped build reads `bold` but not `italic`,
    and `fontScale` is a class property there. A dictionary carrying
    `italic` therefore renders italic in the port and upright in the shipped
    build; a dictionary carrying `fontScale` moves the port's `fontScale`
    property and nothing else.
  * the port reads neither `bigfontsize`, `smallfontsize` nor `shadowdiff`,
    which every shipped build reads, and the port's style has no field for
    the big and the small font size or for the shadow difference. A game
    that sets them gets the normal size and no shadow offset in the port.
    The shipped build's `align` and `valign` are stored but never read by
    its layout, so the port's ignoring them is equivalent.

* **`Layer.copyBlueToAlpha` is absent from the port and from the reference
  alike, and that is not a divergence.** The game post-processes every UI
  sprite's mask layer with it (`system/psdlayer.tjs`, ctx 17 `getDispLayer`:
  `lay.copyRect(left, top, maskLayer, 0,0,w,h); lay.copyBlueToAlpha();`), but
  the member exists neither in the port nor in the reference tree, so the
  game must guard the call and both engines skip it. The port therefore
  matches the reference here. It is recorded only because the member is part
  of the plugin family the game ships (the psd/psbfile DLLs): if that family
  is ever ported and brings the member with it, the surface lock changes
  (D29) and the sprite mask handling has to be re-derived.

### 10.1 The plugin families the upstream organisation's trees cover

The names a game links are inventoried in `plugins/INVENTORY.md`; the wider
set is the organisation that publishes these plugins — 51 plugins and two
transition providers, each compared member by member with the engine's
registered surface. The trees carry **no binaries**: a plugin's behaviour is
read from its source, and the reference's own plugin table names the upstream
project of each name (`reference/krkr2/docs/KRKR_PLUGINS.md`), so the
upstream source is the oracle for every member below. The gaps come in two
shapes: a plugin the engine has no emulation for is absent as a whole, and a
plugin the engine already emulates may be missing members.

**The rule the engine follows today.** A plugin with no emulation registers
nothing: one warning names the plugin, nothing is registered or loaded for it,
and the name is not among the modules `Plugins.getList` reports, so the script
sees the plugin as absent — no class, no global, no member. A member a
ported plugin adds to a class the engine already has is missing the same
way: the name is not on the class, so the call raises. Every member below
is therefore unreachable from a script until it is implemented.

* **One upstream function.** Each member's whole behaviour is in one upstream
  function, with no new format and no fixture.
  * `layerExRaster`: `Layer.copyRaster`.
  * `layerExSave`: the analytic members — `Layer.clearAlpha`,
    `Layer.oozeColor`, `Layer.getAverageColor`, `Layer.getCropRect`,
    `Layer.getCropRectZero`, `Layer.getDiffPixel`, `Layer.getDiffRect`,
    `Layer.getFingerPrintValue`, `Layer.getShrinkVectorOctet`,
    `Layer.isBlank`, `Math.octetVectorSum`, and the three `Window` save
    members `Window.startSaveLayerImage`, `Window.stopSaveLayerImage` and
    `Window.cancelSaveLayerImage` (its `Layer.copyBlueToAlpha` is recorded
    above).
  * `scriptsEx`: `Scripts.stringFuzzySearch`.
  * `KAGParserEx`: `KAGParser.hasLabel`.
  * `layerExDraw`: the sixteen `Layer.EncoderValue*` constants and
    `Layer.getColorRegionRects` — its `drawPathString2` and `measureString2`
    are commented out upstream, so the port agrees with it there.
  * `layerExVector`: `GdiPlus.DashStyleCustom` and the four `GdiPlus.Font`
    properties `fontSize`, `italic`, `letterSpacing` and `fontFamily`.
  **What it needs:** the upstream source as the oracle — no binary and no
  fixture. The member lands as a thin member over the engine's own layer in
  `crates/compat/src/natives/plugins/<name>/`, the DLL name joins the
  built-in table, the registered surface changes and its baseline is updated
  with it, and the behaviour test cites the upstream file and line.
* **A new format and a committed fixture.** The member needs a format the
  tree does not have, and the bytes of that format are not reproducible from
  the tree.
  * `layerExSave`: the PNG and TLG5 encoders — `Layer.saveLayerImagePng`,
    `saveLayerImagePngOctet`, `saveLayerImageTlg5` and `saveProvinceImage`.
  * `layerExDraw`: the image encoder `Layer.saveImage`.
  * `tftSave`: the pre-rendered-font container —
    `System.savePreRenderedFont`, `System.loadPreRenderedFont`,
    `System.modifyPreRenderedFont`, `Layer.renderGlyph`, `Layer.setGlyphInfo`
    and `Layer.glyphCharset`.
  * `layerExAVI`: the AVI container and the WAV writer — `Layer.openAVI`,
    `Layer.openCompressedAVI`, `Layer.recordAVI`, `Layer.closeAVI`,
    `Layer.openWAV`, `Layer.startWAV`, `Layer.stopWAV` and `Layer.closeWAV`.
  * `minizip`: the zip reader and writer — `Storages.mountZip`,
    `Storages.unmountZip` and the `Zip` and `Unzip` classes.
  * `sigcheck`: the signature check — `Window.checkSignature`,
    `stopCheckSignature` and `cancelCheckSignature`.
  * `memfile`: the memory storage medium — the seven `Storages` members
    `Storages.isExistMemoryFile`, `Storages.getMemoryFileInfo`,
    `Storages.getMemoryFileData`, `Storages.deleteMemoryFile`,
    `Storages.isExistMemoryDirectory`, `Storages.getMemoryDirectory` and
    `Storages.deleteMemoryDirectory`.
  **What it needs:** the upstream source for the format's algorithm and a
  fixture committed under `crates/compat/tests/fixtures/`, because the bytes
  are not reproducible from the tree: TLG5 exists nowhere else in it, and
  the pre-rendered-font container, the AVI container and the zip reader are
  new. The test reads the committed fixture, and the plugin's own binary is
  never loaded at test time. Where a game's shipped DLL is the oracle
  instead of the upstream source, the citation is the DLL's file name and
  the `sha256[:12]` of the build.
* **A whole subsystem.** Each is a subsystem with its own shape, and the
  layer it belongs to has to be decided before its first member.
  * `krkr_richtext`: a rich-text layout engine — seven classes and 57
    members.
  * `krkrthreepp`: a three.js and VRM runtime — 93 members.
  * `krkrlive2d`: a Live2D runtime — four classes and 21 members.
  * `gamepad`: a controller stack — two classes and 39 members.
  * `clipfile`: a CLIP STUDIO PAINT reader and writer — two classes and 38
    members.
  * `win32ole`: COM, OLE and `ActiveX` — three classes and 27 members.
  * `binaryStream`: a compressed binary stream — 27 members.
  * `httprequest` and `httpserv`: an HTTP client and a server — 17 and 5
    members.
  * `expat`: an XML parser — the `XMLParser` class.
  * `lineParser`: a line parser — the `LineParser` class, the shape the
    engine's `CSVParser` already has.
  * `AlphaMovie`: an alpha-movie player — 19 members.
  * `messenger`: the user messages between windows — 9 members.
  * `extNagano`: twelve extra transitions, which belong in the engine's own
    transition module.
  * `windowExProgress`: a progress bar on `Window` — 5 members.
  **What it needs:** the upstream source as the oracle and a decision about
  the layer the behaviour belongs to: a rich-text layout is a text service, a
  controller stack is platform input, a transition is the engine's own, and a
  process is the host's. Each surface is large enough to be a change of its
  own.
* **One upstream function, but the behaviour reaches outside the
  compatibility layer.** The member is one upstream function, but what it
  does belongs to the host or to one of the engine's own services.
  * `process` and `shellExecute`: `System.commandExecute` and the `Process`
    class (`commandExecute`, `execute`) — a process is host work.
  * `systemEx`: its 26 `System` members and constants — `writeRegValue`,
    `writeEnvValue`, `readEnvValue`, `expandEnvString`, `urlencode`,
    `urldecode`, `confirm`, `getKnownFolderPath`, `getOSVersion`,
    `setDpiAwareness` and the rest.
  * `windowEx`: the 12 members the port still lacks —
    `System.classLongPtr`, `findWindowEx`, `loadCursor`, `mapVirtualKey`,
    `setClipCursor`, `setDpiAwareness`, and `Window.acquireImeControl`,
    `resetImeContext`, `maximizeBox`, `minimizeBox`, `resetExSystemMenu`
    and `setWindowCornerPreference`.
  * `steam`: `Steam.RestartAppIfNecessary` and `Steam.isDlcInstalled`.
  * `layerExVector`: the vector text layout — `GdiPlus.loadFont`,
    `GdiPlus.unloadFont` and `Layer.drawStringArea`.
  * `win32dialog`: the dialog — the 1 032 `WIN32Dialog` constants, the 74
    members the dialog itself still lacks, and the helper classes (`Blob`,
    `Bitmap`, `DrawItem`, `Header`, `Items`, `NotifyAccessor` and
    `SolidBrush`) with their 30 members.
  * `stdio`: the console handles — `System.stdin`, `System.stdout`,
    `System.stderr`, `System.stdioState`, `System.allocConsole`,
    `System.attachConsole`, `System.freeConsole` and `System.flush`.
  **What it needs:** the upstream source as the oracle and a host seam: a
  process is spawned by the platform, a cursor and a window message are
  platform's, a vector layout runs in the engine's text service, and the
  Steam client is a platform service. The member is a thin call over it.

`shrinkCopy` is not listed here: its two members, `Layer.shrinkCopy` and
`Layer.shrinkCopyFast`, are built in, and the plugin registers no other
member. The port's provenance and the notice it keeps are on the plugin's own
page.

## 11. L3 blockers

* **`omAddAlpha` on the alpha face is skipped instead of blended.** The
  compatibility layer treats the pair as unimplemented and leaves the
  destination untouched (`crates/compat/src/natives/visual/layer/pixels.rs`,
  `blend_is_unimplemented`), while the reference selects
  `bmAddAlphaOnAlpha` -> "AdditiveAlphaBlend_a"
  (`reference/cpp/core/visual/LayerIntf.cpp:4118-4271`,
  `reference/cpp/core/visual/RenderManager.cpp:2414-2424`). The engine now
  carries the additive-alpha kernel, so the pair only needs the reference's
  method selected instead of the no-op.


* **L3 behavioural audit.** L1/L2 are small, stateless abstractions that the
  static gates cover well; the compatibility emulation is L3, where a member
  can exist with the right name/arity and still lose the reference semantics.
  The current wave fixed the motion evaluation clock, child-clip time, curves,
  events, queuing, the render cache and the transition self image; the audit
  remains open for the remaining motion GPU/L1 resource path, the visual
  layer/window pixel paths, KAG, each native class and plugin port, and
  audio/video/focus event dispatch. The motion GPU path is the sharpest
  case: the reference renders a motion into a Direct3D texture and copies it
  into the target layer. The port's route is wired — a `Motion.D3DAdaptor`
  owns a render target the pose is painted into and `captureCanvas` copies it
  into the layer — but that render target is the engine's own rasterization,
  not a GPU texture. Closing the GPU path needs a layer-tree primitive for a
  batch of textured quads and an L1 draw for that batch; the geometry is
  per-node affine, so neither the effect draw (one axis-aligned rectangle per
  pass) nor a layer node covers it. Audit L3
  by subsystem against the reference oracle:
  motion player (timeline/eval/child motion/events/draw), visual layer and
  window, KAG, each native class and plugin port, audio/video/focus event
  dispatch. For each module record the oracle path, the script-observable
  paths, and the behavioural test that fails on the divergence; add real-game
  traces or committed fixtures where a unit test cannot reach the state. A
  divergence that must remain is recorded as an approximation with its
  reference gap (D36), never as "unobservable". Exit when every L3 module has
  a named oracle, a behaviour test and no silent script-observable fallback;
  the surface lock and parity reports remain the contract but are not the
  evidence of behaviour. Do not rewrite L1/L2 for this; change an L1/L2
  signature only where the L3 behaviour cannot otherwise match.
* **The M2 motion path is CPU-rasterized and is the title's frame budget.**
  `Motion.Player.draw` composes every icon into the target bitmap with the L2
  `affine_blit`; before the optimization the 千恋万花 title motion
  (`title_bg.mtn`) cost roughly **11–14 ms/frame of CPU in a release run**
  (~85 % `raster::blend_pixel_at` / `layer_ops::affine_nearest_band`). The
  reference submits cached textured quads to D3D
  (`reference/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:1100`,
  `PlayerRenderTargets.cpp:344-366`). Landed: node four-vertex alpha tint
  (`SourceCache.cpp:82-150`), no unconditional clear
  (`PlayerRenderTargets.cpp:1127-1131`), `imageModified` without a structure
  revision, opaque copy fast path, per-pass blend-kernel dispatch, integer
  nearest sampling (no `floorf`), a pixel-work thread threshold instead of a
  thread per small blit, and a real L2 dirty rectangle: `BitmapState.dirty_region`,
  `mark_dirty_rect`, partial texture uploads, and partial marks for
  `affine_blit`/`operate_rect`/`stretch_blit_mode`. The release 40 000-frame
  headless run dropped from **24.2 s to 17.3 s wall**. Remaining, in impact
  order: a GPU motion node type (L1 batched textured quads), a persistent
  worker pool (the threshold only removes the small-blit spawns), per-snapshot
  icon-path keys instead of per-frame `format!`, and reusable group/mask
  offscreens. Per-frame `snapshot.clone()` is an `Arc` clone, not the deep
  `PsbValue` copy the first audit suspected.
* **The in-game character art is a full-resolution WebP, and its decode is the
  avatar/expression switch's frame cost.** The 千恋万花 stand system
  (`system/StandImage.tjs` → `StandLayer.tjs` → `AffineSourceStand.tjs`, the
  `.tlg` files of `fgimage1080.xp3`) loads the character art through
  `Layer.loadImages`; the art is a **WebP** (a RIFF `VP8X` container) of
  **1445×3304** pixels (the half-resolution `_0_` variant is 725×1652).
  Measured in a release **windowed Vulkan** run of the game mirror (the
  archive mirror, the probe loading `fgimage1080/レナb_598.tlg` into a visible
  1920×1080 layer):

  | step | first load | repeat (cache hit) |
  |---|---|---|
  | storage read (the XP3 entry) | 2–38 ms | 1–2 ms |
  | header probe | 1 ms | 1 ms |
  | **WebP decode** | **90–120 ms** | 0 |
  | install, upload, render | 12–16 ms | 12–16 ms |

  The decode runs on the decode-pool worker, but the frame barrier
  (`Engine::advance` → `Scene::resolve_pending_images`) waits for it, so the
  frame that first shows a character runs at **7–9 fps** — the reported
  symptom. The same load twice is a decoded-image-cache hit (the game's
  `main/Config.tjs` sets `System.graphicCacheLimit = gcsAuto`, so the cache
  holds 512 MB), and two loads in one frame share one decode
  (`crates/compat/tests/pending_image.rs`
  `two_loads_of_the_same_image_in_one_frame_share_one_decode`): there is **no
  duplicate decode to remove**. The affine composite of the sprite costs
  1–2 ms and the full-texture upload 2–4 ms, so neither is the cost.
  **Landed:** the copy and blend passes (`blit_copy_clipped`, `blit_plane`,
  `blit_over`, `stretch_blit_plane`) mark the rectangle they wrote instead of
  the whole bitmap, so the sprite's texture is no longer re-uploaded whole
  when the game copies a face into it; the affine, `operate_rect` and
  `stretch_blit_mode` passes already marked their rectangle.
  **The decode pool's byte limit refused the fourth part.** One part charges
  the pool about **19.6 MB** (the compressed bytes plus the **19 112 720**
  bytes of RGBA pixels it decodes into), and the pool's default limit was
  **64 MiB**: three parts fit (58.8 MB) and the **fourth** was refused, so the
  load fell back to a **synchronous decode on the frame thread** instead of
  decoding concurrently on a worker. The measured log line was `image: the
  decode pool refused "…" (the image decode pool would exceed its memory
  limit of 67108864 bytes); the load decodes synchronously`. The avatar
  switch loads several character parts, so it hit the refusal.
  **Landed:** the decode pool's default byte limit is now **256 MiB**
  (`engine::jobpool::DEFAULT_MEMORY_LIMIT`), which holds the four
  character parts of an avatar switch at once (78.4 MB of charge) with room
  to spare; the refusal and its synchronous fallback are unchanged, and the
  refusal log now names the limit it refused the job against.
  **Remaining:** the decode itself. The reference decodes WebP with **libwebp**
  (`reference/cpp/core/visual/LoadWEBP.cpp:1-48`, `WebPDecode`); the port
  uses the pure-Rust `image-webp` (≈40 Mpixel/s against libwebp's ≈100
  Mpixel/s), and the workspace has no native WebP decoder. Measured on the
  1445×3304 art, one decode costs **~105 ms** with `image-webp` against
  **~46 ms** with libwebp. A native decoder is the only way to close that
  2–3x; until then the first load of each character art costs a frame.
* **The title-load `AsyncTrigger` callback stalls the frame loop and skips the
  title motion.** A game `AsyncTrigger` (`id=5`, unnamed action) runs in
  `async_trigger_poll` for **1.8–5.7 s** on the title load (measured in a debug
  headless run; the release slow-frame line shows the same `async` phase). The
  title_bg `title` motion is created before the stall and the next
  `Motion.Player.progress` receives `dt=2417 ms`; at 60 frames/s that is
  `145.02` frames, past the clip's 120-frame `lastTime`, so the timeline stops
  and the 2 s title animation is never shown. The m2logo `back_white` player is
  unaffected (91 frames over ~1.5 s, `playing=["back_white"]`).
  **Measured root cause: the `PSBFile.root` octet path, not the motion.**
  The callback is the title scenario — `data/sysscn/title.ks` (`*init` →
  `*logo` → `*title` → `*title_common` → `[dialog name="title"]`) with the
  `patch/custom.ks` syshooks — and the title UI it builds comes from the PSB
  containers `window.pimg` / `title.pimg`. The port's `psb_root_get` →
  `set_octet_member` builds a **hex TJS script per octet member** and
  re-parses it (`global.__krkr_psb_buf[global.__krkr_psb_key] = <% xx xx … %>;`):
  **150 calls cost 5.349 s**, and the **158 `exec_script` calls** behind them
  cost **6.941 s**. The reference builds the octet as a *value* —
  `PSBResource::toTJSVal` returns `tTJSVariant(this->data.data(),
  this->data.size())` (`reference/cpp/plugins/psbfile/PSBValue.cpp:201-204`) —
  so no script text exists to parse. The stall is pure CPU, not I/O: over the
  2.4 s gap the process reads only the 387 KB `window.pimg` entry
  (`/proc/<pid>/io` `rchar` is flat) and the TJS interpreter itself uses
  ~0.2 s of the whole run, so neither the storage nor the script is the cost.
  **Fixed:** the native `Tjs2Engine::set_member_octet` installs the member as
  a `VAL_OCTET` value, and `PSBFile` no longer generates or parses a script.
  The release title load fell from ~5.1 s to **46 ms** (22 000-frame run) and
  the title animation plays; no motion `dt` clamp was needed. `perf record` is
  blocked on this host by `kernel.perf_event_paranoid=2` (software `perf stat`
  works); gprofng works and is what the timings above come from.
* **The title's background animation is fixed; what the reference shows
  after the two-second intro is not established.**
  * **The motion player did not give the target layer the size of the canvas
    it draws into.** The environment layer the title's motion paints into
    (`title_bg`) has an empty rectangle, and a layer with an empty rectangle
    draws nothing at all, so the pose the player computed into the layer's
    image never reached the screen. The layer's rectangle and image are the
    game's own script-set members, and the reference reports the same
    script-visible values, so the layer is what it is and the player owes it
    the canvas size. The reference asks the target layer for the size of the
    canvas it is drawn into — the layer's own rectangle, and its image when
    that rectangle is empty
    (`reference/cpp/plugins/motionplayer/PlayerRenderInternal.cpp:346-361`) —
    and gives the layer that size before the pose is drawn
    (`reference/cpp/plugins/motionplayer/PlayerRenderTargets.cpp:1126-1131`).
    **Fixed:** the motion player now hands the target layer the size of the
    canvas it draws into before the pose is drawn, and clips the pose to that
    canvas (`crates/compat/src/natives/plugins/motion_player/player.rs`); the
    behaviour test (`crates/compat/tests/env_image.rs`) pins the canvas size
    the target layer keeps.
  * **The engine had two clocks and the game read the wrong one.**
    `System.getTickCount()` returned a wall clock while the engine owns the
    frame clock, and the game's Conductor schedules its next timer tick from
    `getTickCount` — so in a headless run every KAG timer and `[wait]` starved
    and the scenario hung in silence at the caution screen's voice wait. The
    tick count is the engine's frame clock now, so the game and its timers
    share one clock (the reference has one clock too,
    `reference/cpp/core/base/impl/SystemImpl.cpp:622-629`). With that the
    scenario reaches the title, and the title's background motion is computed:
    every frame of the motion changes the layer's pixels, and only the frame
    after the clip's end repeats — the asset's own one-shot behaviour, which
    the reference shares (`title_bg.mtn`'s `title` clip carries `loopTime -1`).
  * **What is displayed AFTER the two-second intro may still differ.** The
    game's `custom.ks:*title_start` has two branches — the last `.mtn` frame
    and the `title_bg.png` stage image — and which one the reference shows is
    not yet established.
  * **The title's motion was drawn through the Direct3D route, and the port's
    route was unwired.** The game's `system/affinesourcemotion.tjs` reads
    `Motion.enableD3D` and the window's `d3dMotion` setting, so `drawAffine`
    picks `window.motionD3DAdaptor` as its draw target and the pose reaches
    the title layer through `D3DAdaptor.captureCanvas(window.motionWorkLayer)`.
    The port resolved no layer for such a target and copied nothing into the
    capture, so the pose never reached the title layer: the title stayed
    black, silently, with a clean log.
    **Fixed:** a `Motion.D3DAdaptor` owns a render target in the engine's
    scene, `Player.draw` paints the pose into it and `captureCanvas` copies
    it into the layer the script names
    (`reference/cpp/plugins/motionplayer/D3DAdaptor.cpp:82-102`,
    `PlayerRenderTargets.cpp:931-970`); the behaviour test
    (`crates/compat/tests/motion_player.rs`) pins that the capture copies the
    pose into the layer. The remaining divergence is the backend: the render
    target is the engine's rasterization of the same data, not a Direct3D
    texture.
  * **The world's per-frame env update: there is none, and ours is not
    short.** An earlier reading took `world.updateAll`, `world.updateSource`
    and `world.refresh` never being called for a missing per-frame world
    pump, and took `world.envlayerList` holding only the reached objects for
    a lost registration. Both readings were wrong, and the measurement that
    settles them is the one taken AT THE TITLE: there
    `kag.env.objects` and `world.envobjects` hold the same pair
    (`bgm`, `title_bg`) and `kag.env.layerList` and
    `world.envlayerList` hold the same one (`title_bg`) — the two
    registries are in sync and complete. The earlier counts came from a run
    that had not reached the title yet, where both registries held exactly
    `ev`. And the reference has no per-frame world update either:
    `KAGWorldPlugin.updateAll` is reached only from `updateAllTrans` and the
    `onRefresh`/`onSync`/`onResetAll` handlers, `KAGWorldPlugin.refresh`
    only from the save/restore path, and `EnvObjectWorld.updateSource` only
    from the tag-driven `_updateAll`/`updateDiff`/`syncObject`/`doAfter`/
    `prepareTransition` — all tag-driven. The reference's per-frame work for
    an environment layer is the layer DRAW path
    (`reference/cpp/core/visual/LayerIntf.cpp:6394-6407`, `onPaint` on every
    draw completion), which ours delivers. The flip chain that drives the
    title's motion is that draw path (`AffineLayer.entryFlip` ->
    `window.entryFlipLayer` -> `flipLayers` -> `onFlipTimerInterval` ->
    `updateFlipLayers(dt)` -> `layer.updateFlip(dt)`, and `updateFlip` does
    `_interval += delta`). No engine-side divergence here.
    * Still open, and cheap to settle: the reference-side confirmation of the
      tag-driven reading (a run that opens the mini player or the stand view —
      the only scripts that reference `updateAll`), and what the reference
      shows AFTER the title's two-second intro (the last `.mtn` frame or the
      `title_bg.png` stage image; both engines should freeze, the clip being
      a one-shot).
  * **A probe lesson worth keeping:** adding a member to a script class at
    runtime perturbs that class's property dispatch, so a probe that mutates a
    game class can manufacture an error the engine never had. Wrap the
    INSTANCE, or hook `Scripts.execStorage` and wrap the class the moment its
    script finishes loading. The jump targets in the compiled scripts are
    RELATIVE, and `VM_JF` jumps if the flag is true while `VM_JNF` jumps if it
    is false (`reference/cpp/core/tjs2/tjsInterCodeExec.cpp:898-965`). Two
    more TJS2 traps for probes: `%` is the dictionary-literal token and not a
    modulo operator, and an empty `catch(e) {}` block is a syntax error.
* **The `Layer`/`layer_ex` affine paths now honour the destination clip.** The
  reference passes the clip into the blit —
  `MainImage->AffineBlt(ClipRect, …)` (`reference/cpp/core/visual/
  LayerIntf.cpp:4736`) — and writes inside that rectangle only
  (`reference/cpp/core/visual/LayerBitmapIntf.cpp:3960-4000`). The L2
  `affine_blit_clipped` writes the clip alone; `Layer.affine*`,
  `ImageFunction.operateAffine` and `layer_ex`'s `blit_with_transform` /
  `blit_parallelogram` now pass their clip and no longer clone/restore the
  whole bitmap. The layerExDraw plugin's `clipLeft/…` members remain
  unmodelled (pre-existing surface gap), so its affine path uses the layer's
  clip.
* `Window.registerMessageReceiver` records the receiver but **nothing dispatches
  messages** (`natives/visual/window.rs`; the registry is read only by its unit
  test, and `WindowImpl.cpp:2150-2163` forwards received messages to the
  platform), and `windowEx` dynamic events (`onMinimize`/`onResizing`/…) are
  probed by name and never raised: there is no native window-message dispatcher
  on Linux (`natives/plugins/window_ex/window.rs`).
* **Hatch `Percent50` paints 25%** where the reference's checkerboard paints
  `(x+y) % 2 == 0`, i.e. 50% (`engine/src/raster.rs` `hatch_foreground` style 12
  vs `reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp:683-689`);
  every other style matches.

## 12. VM and bytecode boundary

* **`unsafe impl Send + Sync for Tjs2Engine` is unsound as a public API**
  (`crates/tjs/src/lib.rs`) — two engines race process-global VM state — and
  nothing requires the bounds. Remove them and let the compiler name any caller
  (`docs.old/vm-defects.md` GLO-1 / LIFE-2).
* **`compileStorage` does not round-trip a `+=` or `++` statement.** The
  writer's `TranslateCodeAddress` registers only the base opcode of each
  arithmetic family, so `VM_ADDPD`/`VM_ADDPI`/`VM_ADDP` and the
  `VM_INC`/`VM_DEC` variants export code-generator byte offsets that the loader
  multiplies again. Loading a game's `.tjsb` is unaffected, because the reader's
  translation is the one that runs there. Patching the vendored table would make
  the reconstruction match itself, not the reference (AGENTS §2). **Open
  question:** does the shipped engine share the snapshot's incomplete export
  table? Settle it with a `.tjsb` from a shipped writer containing a `+=`-family
  or `++`/`--` statement. `docs.old/audits/bytecode-scripts.md` §5,
  `docs.old/vm-defects.md` BLK-3.

* **A rare SIGSEGV in the compat crate's unit test binary: the core dump named
  the defect, the repair has landed, and the first divergence is still
  unknown.** Running the workspace suite
  (`cargo test --workspace --no-fail-fast`, what `krkr-gate test` runs) died
  once on 2026-11-22 with `error: test failed, to rerun pass -p compat --lib`
  and `process didn't exit successfully: .../compat-6577376d1b259496 (signal:
  11, SIGSEGV: invalid memory reference)`. The last line the binary printed
  before it died was the movie plugin's test log (`Member "openMovie" does not
  exist` — the VM's own message, `crates/tjs/cpp/tjs2/tjsError.h:264`), and a
  signal prints no Rust backtrace. The core dump the host keeps gave the
  backtrace: the crash is a defect in the vendored VM's debug-only object hash
  map, in the additional order list of
  `crates/tjs/cpp/tjs2/tjsHashSearch.h` — not a race between the unit tests
  that share the process. The defect is inherited from the reference: the
  committed file was byte-identical to
  `reference/cpp/core/tjs2/tjsHashSearch.h` (sha256 `40a5427e`), and the map
  that crashed exists only under `_DEBUG` (`TJSEnableDebugMode`,
  `crates/tjs/cpp/tjs2/tjs.cpp:64`), so the shipped release build never
  creates it. The repair has landed: when the bookkeeping's count reaches
  zero, the order list is rebuilt from the table's live set instead of being
  emptied, so a count that has fallen out of step with the list is repaired
  rather than orphaning the elements that are still in it
  (`crates/tjs/cpp/tjs2/tjsHashSearch.h`, `RebuildOrderList`); the crate's
  regression test drives that path
  (`crates/tjs/cpp/hash_order_test.cpp`). **Open question:** the FIRST
  divergence — the operation that made the bookkeeping under-count the list —
  is still unknown, so the item stays. The diagnostic names it when it next
  happens: built with `KRKR_CHECK_HASH_ORDER=1`, the check aborts on the
  first violation and names the operation that broke it and the operations
  that led to it. It is rare: the same suite run again immediately afterwards
  passed (exit 0), and the compat lib binary alone ran 600+ times without a
  crash (200 runs of the plain build, 200 of the workspace build, plus
  single-threaded runs). It is not deterministic: with `--test-threads=1` the
  same binary runs all 190 tests green. It is not a stack overflow: the binary
  ran 20 times with a 1 MB stack and 10 times with a 512 KB stack (the default
  is 8 MB) with no crash. Cleared so far: the SIMD kernel
  (`crates/engine/src/simd.rs`) is safe Rust throughout (slices,
  `as_chunks_mut`; no unchecked access) and a partial row falls back before
  writing; the engine's host font scan thread (`crates/engine/src/text.rs`)
  owns an `Arc` to its state and never touches the engine; the engine's decode
  job pool (`crates/engine/src/jobpool.rs`) stops and joins its workers when it
  drops; the VM's member read and member call take the same raw id and both
  rely on the caller owning the id's liveness. **Next step:** the host pipes
  cores to `systemd-coredump`, so the next occurrence leaves a backtrace —
  `coredumpctl list` shows the entry, `coredumpctl debug <entry>` gives the
  backtrace.
* **The game-dependent and font-dependent tests still skip invisibly.** The
  reference-dependent ones no longer do: the resolver and the gate agree on
  where the checkout is (`crates/testkit/src/reference.rs`), the silent-skip
  entry point is gone, and a test that cannot find its fixture fails with the
  resolver's message - the fixture, the variable, the directory the variable
  must point at, and the gate's `--reference` option. The game-dependent ones
  cannot fail, because their fixture is optional (a game directory and a
  system font are not part of the repository), so their skip has to be made
  **visible** instead: the suite should say how many tests did not run and
  why, rather than report a pass for a test that ran no assertion. The shape
  is up to the implementer; the requirement is that a reader of the test
  output learns what did not run. The sites are the same let-else shape:
  `crates/app/tests/real_game.rs` 2 (lines 38 and 57),
  `crates/app/tests/boot_game.rs` 1 (line 25),
  `crates/compat/tests/font.rs` 21 and `crates/compat/tests/add_font.rs` 6.
  What a reader is misled about today: the suite's output says the tests
  passed. The font tests are not `#[ignore]`d, so they run in every suite and
  report `ok` having asserted nothing; the game-dependent tests are
  `#[ignore]`d, so a default run lists them as ignored and the silent skip
  happens in the documented `--ignored` run. The game-dependent helpers print
  their note to stderr (`crates/app/tests/real_game.rs:22`,
  `crates/app/tests/boot_game.rs:26`), and cargo captures stderr for a
  passing test, so the note never reaches the output; the font helpers print
  nothing at all. A run that covered nothing looks like a run that passed.
* **The scratch space fills up.** A worker that builds the tree keeps a
  target directory of its own, and several of them fill `/tmp` - which is a
  tmpfs of sixteen gigabytes - until a write fails with an I/O error and the
  turn dies. Clear the finished workers' target directories when a worker
  delivers, and keep a worker's own build to `cargo build -p tjs` rather
  than the whole workspace.
* **The mount poisons files in `.git` as well as in the build.** A file
  under `.git/objects` came back as `Input/output error`, and git reported the
  object as garbage; a push then failed. The file cannot be opened and
  cannot be removed, but a **rename** does not touch the contents of what it
  names: rename the directory aside, rebuild the tree from the index
  (`git rm --cached -r <dir> && git add <dir>` restores the tree object with
  the same hash), and re-fetch what is still missing with
  `git fetch --refetch origin <branch>`. Check `git fsck` afterwards: the
  broken links it reports are the objects the mount lost.
* **A change to `crates/tjs/build.rs` forces a fresh staging of the C++
  dependencies, and the development host's NTFS mount can leave a poisoned
  file behind.** The staging copies the header-only dependencies into the
  build directory; one copied file can come back as `Input/output error`,
  which then fails the staging and cannot be removed. The build is fixed by
  renaming the build directory aside (`target/debug/build/tjs-<hash>`) and
  building again: the rename does not touch the entries inside it, and the
  fresh staging lands in a new directory. The alternative is to build with a
  target directory on a local filesystem.


### 12.1 The runtime half in Rust: what is left, and the order

The front end is Rust (`crates/tjs/src/vm/{lexer,parser,codegen}`) and the
vendored analyser, grammar and generator are gone. Behind the compile seam,
the vendored tree holds 30 227 lines across 64 files, plus the C ABI shim
(`cpp/tjs2_abi.cpp`, 4 488 lines; `cpp/tjs2_abi.h`, 1 047) and
`cpp/streams.cpp` (1 556). The runtime is in `crates/tjs/src/vm/runtime/`;
the C++ bodies that the C ABI still needs stay until that crossing goes.

The columns are the ones `docs/arch/l4.md` §8 defines, and this table says
where each stands. A column is landed when its Rust side is in the tree and
proven against the C++ it replaces; it is **retired** when its vendored body is
deleted, which for the runtime columns happens together, because the C interface
marshals their types by value and pointer (see the note below).

| column | in Rust now | what the column still owes |
|---|---|---|
| C1 the lexer — **landed, body deleted** | `vm/lexer/` | — |
| C2 the parser — **landed, body deleted** | `vm/parser/` | — |
| C3 the code generator — **landed, body deleted** | `vm/codegen/` | — |
| C4 the executor — **128 of 128 instructions, and the Rust executor is the one a script reaches** | `runtime/exec/` (17 835): the frame and its window, the layout table, the arithmetic, the member surface with its two diversions, the string and octet call members, calls, the context objects, the exception machinery, and `build.rs` — a compiled image becomes a `Block` of code records and context objects | what still runs C++ is the handle's execution entries, the class objects and the retained ids — the order that removes them is `docs/code/tjs/engine.md` §4–§5. **Retiring this column retires the inter-code bridge**, which is what deletes `tjs2_abi`, `tjs2_codegen.h`, the bytecode loader and the rest of the bridge's C++ |
| C5 the object model and the variant system — **landed in Rust** | `runtime/{string,number,hash,member,variant,octet,octet_pack,object,array,dictionary}.rs`, with the recorded oracles behind them | `octet_pack.rs` and the byte string's `unpack` member are served through the call diversion; the engine publishes no `String` class, and `new Array()` is still the engine's class. The Rust registry publishes `Array` and `Dictionary` class objects only on a global with no engine behind it (`runtime/natives/registry.rs:86-163`) — `tjsUtils` owes no rule at all (see below); the order that makes these Rust is `docs/code/tjs/engine.md` §4 |
| C6 the native dispatch — **landed in Rust, the class objects still in C++** | `runtime/natives/` (`math`, `date`, `date_parse`, `random`, `config`, `regexp`, `exception`, `string`) and the registry's six class objects (`registry.rs:86-163`) | `compat`'s 74 classes and their instance payloads still register through the C++ ABI (`docs/code/tjs/engine.md` §4, Step 4); `Config` is **not** a native class — the engine answers `undefined` for it and the vendored tree has no `TJS_BEGIN_NATIVE_MEMBERS(Config)` at all, so `tjsConfig.cpp` is helpers whose `TJS_strtod` is `runtime/number.rs`, and a game's `Config` is a script dictionary |

A column lands in **changes**, and the modules of the executor are listed in
`docs/code/tjs/interpreter.md` §6 (frame, decoder, member surface, calls,
contexts and exceptions). Those changes are the unit a review sees; the column
is the unit the design names.

**The safe value surface has no octet kind, and that is a scheduled change.** `TjsValue` carries `Void`/`Integer`/`Real`/`String`/`Object`/`Retained`; an octet answers the typed error at `lib.rs:1052`/`:1062` instead of crossing. The C surface already carries the bytes (`Value::octet_bytes`, `VAL_OCTET`), so the gap is only in the enum — but the enum is matched exhaustively in `crates/vm/src/host.rs`, `crates/vm/tests/host.rs`, `crates/compat/src/event.rs`, `crates/compat/src/natives/async_trigger.rs` and `crates/compat/examples/psb_corpus.rs`, so the kind lands as one change over the whole workspace, not inside a single-crate packet. Until then a bridge path that meets an octet names it and refuses.

**`Date` is a Rust class now, with two approximations recorded rather than hidden.** Its calendar and grammar are Rust; the native registry publishes the class object, so `new Date(...)`, the 17 getters/setters, `parse` and the class-callable `getTimezoneOffset` are Rust. Two gaps are approximations, not unobservable facts: (1) **zone fields are read and written at the zone's standard offset**, where the reference converts per instant through `localtime`/`mktime`, so a DST zone and a pre-first-transition date (LMT) differ - the fixture is pinned to DST-free `JST-9` and cannot see it, so a DST-zone fixture is owed; (2) the **zone offset is read from the host** (`TZ`, `/usr/share/zoneinfo/<name>`, `/etc/localtime`) inside `registry.rs`, which belongs to a host service: Android may have neither path, and then the constructor raises until the composition root supplies the offset.

**`tjsUtils` owes no rule.** Every helper in it that a script can observe already has a Rust home: text comparison and `escape_c` are `runtime/string.rs`, text-to-number and number-to-text are `runtime/number.rs` (with the 1 047-row fixture behind the parse), the octet list form is `octet.rs`'s `Display`, an object's text form and the coercions are `variant.rs`, the save text is `dictionary.rs`, and `sprintf` is `natives/string.rs`. The rest — two lock types, three holders, a vector list, an aligned allocator, the FP-class bits and a debug trace target — has no script surface at all, and dies with the vendored executor.

**What `tjsUtils` did find is the failure-message table, and that is C4 work.** A refused conversion raises the reference's `Cannot convert the variable type (%1 to %2)` with the value's *readable* form, its type word, and a 512-unit trim; this tree raises a shorter sentence with neither the value nor the parentheses, so `e.message` differs. The same table carries `Access denied` versus the read-only-property sentence, `RangeError` versus `The value is out of the range`, and `Invalid format string` for a bad `sprintf`. One `readable()` rule, one `Target` moved out of the generator into the variant, one message function — and the generator's duplicate of the readable form deleted.

**The extendable objects owe nothing.** `tjsObjectExtendable.{h,cpp}` (285) is the base of a native class *instance* whose class has a superclass, and nothing in the tree assigns one: `SetSuper`'s only callers are `ExtendsClass` (no callers anywhere) and a `TJS_CII_SET_SUPRECLASS` branch guarded by `SuperClass != nullptr`, and `GetSuper` has no issuers at all. So `CreateBaseTJSObject` always builds a `tTJSCustomObject`, every forwarder is `inherited::` plus a dead check, and there is no class, no member, no name — the surface dump (74 classes) mentions nothing like it. Its one script-reachable path, `invalidate` on a native class object, dereferences that null superclass (`tjsObjectExtendable.cpp:143-145`) and is an **approximation, not a rule**: this repository answers through `Dispatch::invalidate` where the reference crashes.

**`RegExp` is a pure-Rust class now, with two approximations recorded rather than hidden.** The 102 recorded answers replay through `fancy-regex`, the capture inside a lookahead (`value_exec_global_group_end`) and the surrogate-pair offsets (`value_exec_emoji`, `value_exec_emoji_global`) included, so the dialect, the encoding and the index mapping are proven by the fixture, not asserted. Two gaps are approximations, not unobservable facts: (1) a search that exhausts the backtracking VM's 1 000 000-step budget raises where the reference searches until the pattern settles — the budget is the Rust engine's, the reference sets none, and no recorded probe reaches it, so a pathological pattern a game ships is the case that would show it; (2) a pattern the engine refuses carries this engine's own message, except the unmatched-parenthesis text the probes pin (`value_literal_bad_pattern`, `value_invalid_pattern_constructor`, `value_invalid_pattern_compile`), so `e.message` differs for a malformed pattern the fixture does not record.

**The binary structure is the reference's byte for byte, with one width the vendored oracle cannot write.** `binary_form.txt` pins 27 rows — the signature, the one-item-array frame and the value, with the bytes written and the value read back — so the fixnum, the width tags, the text and octet forms and the container tags are proven instead of described. The eight-byte negative integer form (`tjsBinarySerializer.h:145-158`) is an approximation with its reference gap (D36): the same header's `:136` compares the value against `LONG_MIN`, which is 64-bit on this host, so the vendored engine truncates anything below −2³¹ into the four-byte form and reads its own file back as `2147483647`, while the shipped engine (`long` being 32 bits there) writes the eight-byte form. The Rust writer keeps the shipped form, because the truncation would corrupt a save; no recorded row covers that width, and the reader still answers a foreign tag by the tag's own bytes, which is a unit test.

**A landed part does not always delete its body in the same change.** R2 and
R3 are in Rust and proven, but the vendored variant and object are still
compiled into the binary, because their types cross the C interface by value
and pointer: the vendored executor reads a variant struct and calls through a
pointer, so it cannot yet be handed a Rust object. Those bodies are deleted with
R7, in the change that stops the interface existing. A **rule** is the
exception: the text-to-number rule is a pure function over a text and a length,
so the vendored parser calls it across the interface, and its 694 lines went at
the change that proved it; C++ now calls `tjs2_number_parse`.

**Every line of C and C++ in the tree, and what deletes it.** The tracked
native code is `crates/tjs/cpp/` and nothing else: 38 148 lines. The
`scripts/fixtures/**/*.cpp` files are inputs to the gate's own self-tests —
they are never compiled and they stay.

| artifact | lines | gone with |
|---|---|---|
| `cpp/tjs2/` — the vendored VM | 30 227 | R7, when the C ABI stops needing the executor's context and builtin classes |
| `cpp/tjs2_abi.cpp` + `tjs2_abi.h` | 5 535 | R7: `crates/vm` drives the Rust engine directly and the C surface stops existing |
| `cpp/tjs2_codegen.h` | 331 | R7: the script block image stops crossing a C ABI |
| `cpp/streams.cpp` | 1 556 | R7: it carries the compiled VM's stream factories; the Rust host already writes the container |
| `cpp/hash_order_test.cpp` | 120 | R7: it diagnoses a defect in the C++ member table, and the table it guards only dies with the seam |
| `cpp/value_bench.cpp` | 379 | the last primitive it shims: a bench shim whose other side is Rust has nothing left to compare |

and the build chain that exists only to compile them: **zig** (the C++
compiler, and the package manager that fetches fmt, spdlog, boost and
oniguruma), **libc++** and **libonig**. bison and python3 are not build
inputs: the date grammar and its word map are Rust, proved by the recorded
calendar answers. One of those needs has a Rust replacement already proved:


* **the regular expression engine** (`tjsRegExp.cpp`, 763 lines of C++, over
  Oniguruma) — **the Rust side is landed on a pure-Rust engine, and proved.**
  The class runs on `fancy-regex` in its Oniguruma mode
  (`crates/tjs/src/vm/regexp_engine.rs`): the pattern is compiled in the Perl
  syntax the reference passes to its engine (`tjsRegExp.cpp:307`, `:650`), the
  UTF-16 text is transcoded against a code-unit boundary table so a match's
  offsets come back in code units, and `ONIG_OPTION_FIND_NOT_EMPTY` is
  reproduced because the class's default flags carry it. The proof is the one
  this list asked for and it is committed: the 102 answers in
  `tests/fixtures/regexp_members.txt` replay through the Rust class
  (`crates/tjs/tests/regexp_members.rs`), the capture inside a lookahead and
  the surrogate-pair offsets included. `build.rs` still fetches and links
  `libonig`, because `cpp/tjs2/tjsRegExp.cpp` is still compiled into
  `libtjs2_core`; the C library and the oniguruma half of `deps/build.zig` go
  in the change that deletes that file, which keeps zig and the rest of the
  C++ until then. The two Oniguruma clones stay rejected on the usage bar —
  `ferroni` 60 000 downloads and `rusty_expressions` 1 300, both first
  published this year.

**The scope, decided.** The target is **zero C and C++ sources in this
repository**: `crates/tjs/cpp/` deleted, `build.rs` and `links = "tjs2"` with
it, and **zig gone** — the C++ compiler, and the package manager that fetches
fmt, spdlog, boost and oniguruma, exists only to build those files. **C libraries stay**:
FFmpeg, libopus and ALSA are dependencies of the binary, accepted as such
(`docs/arch/l1.md` §4 for the media backend), and the point of the order is
that the C++ and its zig chain leave the build before anything else does.
Oniguruma is the one that is already gone from the Rust side and outlives this
paragraph only as `tjsRegExp.cpp`'s link dependency.

When the last file goes, the toolchain list in `AGENTS.md` §1.2 shrinks to Rust
plus a C compiler for those libraries — no C++ compiler and no zig.

**The member map is not the keyed table.** `tTJSCustomObject` does not store
its members in `tTJSHashTable`: it keeps a power-of-two symbol array with its
own `RebuildHash` (`tjsObject.cpp:325-340`, `:649-756`) and enumerates it in
bucket order (`:1094-1127`), which is the order a dictionary's structured
save follows (`tjsDictionary.cpp:433`, `:499`, `:508`). `runtime::hash`
enumerates newest-first insertion order (`tjsHashSearch.h:507-518`), which is
what the message map and the script cache rely on (`tjsMessage.cpp:64`). R3
therefore ports the member map from the object itself, and R1's table serves
the message map, the script cache and the values map (`tjs.cpp:88`).

**A part is done on two measurements, not one.** Its behaviour is proven by
reference-cited unit tests for the rules, and — for everything a script can
observe — by a differential harness that drives the vendored engine through
`Tjs2Engine::eval` and records its answers, the way the corpus digest records
what the front end produced; the recorded answers are the permanent net R7's
deletion is checked against. Its **speed** is proven by the A/B harness of
`docs/perf.md` §6.5: the same inputs, the same work, the same optimisation
level, the load average reported with the numbers. A part merely as fast as the
original is not done.

### 12.2 The approximations the Rust executor records

An approximation here is a place where the reference's semantics and this
tree's differ in a way no script and no native in this tree can observe today,
recorded with the evidence that makes that true — never because a difference is
inconvenient.

**Member enumeration order is the hash walk, not a language rule -- and it is
observable.** The reference walks its member table by bucket index, then the
bucket's collision chain head-to-tail, then the primary slot
(`tjsObject.cpp:1108-1128`), filing names by Bob Jenkins' one-at-a-time hash
over UTF-16 (`tjsHashSearch.h:30-52`, `:83-104`) into a table that starts at 8
buckets (`tjsObject.h:241`, `:372`; `tjsObject.cpp:328-338`), prepends a
colliding name to its chain (`tjsObject.cpp:516-531`), rebuilds to
`2^(floor(log2(count))+2)` buckets on a rehash trigger
(`tjsObject.cpp:654-673`, `:301-303`; `SystemControl.cpp:181-185`;
`scriptsEx.cpp:993`), and moves a chain entry that a lookup finds deep
(`tjsObject.cpp:1000-1008`, `:1037-1050`). So the order changes with a read,
with `Scripts.rehash()` and with table growth: it is a property of one C++
implementation, and the 55 position differences a surface survey measured are
same-bucket collisions at 8 buckets (`cos`/`LN10` share `hash & 7 == 1`).

It is nevertheless script-observable, and must not be called unobservable:
`Dictionary.assign` then `saveStruct`/`toStructString`
(`tjsDictionary.cpp:344-386`, `:417-492`; `plugins/saveStruct.cpp:85-137`),
`Array.assign` then `saveStruct`/`join` (`tjsArray.cpp:1063-1111`, `:1114-1155`),
`Scripts.foreach` (`plugins/scriptsEx.cpp:408-431`, `:681-749`) which hands the
script the walk order directly, `Scripts.clone` on a Dictionary
(`plugins/scriptsEx.cpp:840-852`), and the instance copies those orders feed
(`tjsNative.cpp:334-375`; `tjsInterCodeExec.cpp:2708-2752`).
`Scripts.getObjectKeys` sorts before returning (`plugins/scriptsEx.cpp:438-451`)
and `Scripts.getClassNames` reads the class-name chain
(`ScriptMgnIntf.cpp:1496-1531`), so neither exposes the order.

The item is therefore ONE thing, not 55 member-level bugs: either reproduce the
walk (bucket count at the moment, insertion sequence, prepend rule,
lookup-driven moves and the rehash schedule -- which means cloning the table,
not sorting our registration) or record one approximation naming these routes
and the observed position gap. Instrument:
`crates/tjs/examples/object_surface.rs`.

**A bridged object's class list still begins with the container.** The form an
object prints is now named by the class its Rust side carries, but the anchor is
made as a dictionary, so the engine's copy of a Rust object answers a class
*question* with the container name first: `instanceof Dictionary` and the class
list read back from the engine see `Dictionary` beside the real name. Fixing the
class list needs a bare custom-object anchor whose Rust names are added first
and a marker name last, which changes what `with_store` recognises an anchor by
(`crates/tjs/src/vm/runtime/bridge/mod.rs`), so it is a change of its own rather
than a line beside the display name.

**An out-parameter write is applied when the native returns.** A native that
writes its caller's argument *i* and then reads its own argument *i* back in the
same call reads the reference's written value there and the call-time value
here: `call::execute` lays the writes a `CallerFrame` made into the caller's
registers after the call, before the answer is stored, because the instruction
holds the frame mutably while the callee is handed the arguments
(`crates/tjs/src/vm/runtime/exec/call.rs`; the reference passes
`tTJSVariant**` into the caller's own registers,
`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2076-2078`).

Unreachable in this tree, on three facts that were each checked. (1) The Rust
runtime's only out-parameter channel is `Dispatch::func_call_with_caller`
(`object.rs:424`), and the only implementation of it in the tree is a test
probe (`crates/tjs/tests/frame_bridge.rs:324`) — nothing in `crates/compat`,
`runtime/natives` or `runtime/bridge` implements it, and a script cannot ask a
native to write one. (2) The one production out-parameter, `Window.getMouseVelocity`,
goes through `Tjs2Engine::set_arg` to the vendored engine's own slots
(`crates/compat/src/natives/visual/window.rs:2145`), where the semantics are the
reference's, and it never reads its own `argv`. (3) No test probe writes an
index and then reads that index, so no recorded fixture can distinguish the two
orderings. Folding this into the entry: the aliasing chain is not modelled —
each frame lays its arguments down as copies, so a grandcallee does not write a
grandcaller's cell, only its immediate caller's register when the call returns.

**A published Rust object answers `"Dictionary"` as one of its class names.** An
object the Rust executor hands to the engine is published behind an engine
dictionary anchor, so the anchor carries the object's own class names (mirrored
by `mirror_class_names`) *after* the names the anchor itself has — `Dictionary`
from the anchor, the native bases from the base calls — and `Scripts.getClassNames`
lists them in that order rather than the engine's descendant-first one. The
divergence is name *ordering* and one extra base name; `instanceof` is
order-insensitive, so every `instanceof` answer is the engine's, which is what
`crates/compat/tests/oop.rs` pins in both directions. Removing it means either
the anchor stops being a dictionary — load-bearing: `CHandle::with_store`
recognises a published object's anchor by its `Dictionary` class name, and
`tests/async_trigger.rs` relies on it — or an ABI entry that replaces the
anchor's class-name list instead of adding to it.

**Two handles over the same engine object are not `===` in the Rust executor.** A
member read that crosses the engine answers a retained id, and the bridge builds a
fresh `CHandle` for it, so `same_handle` compares `Rc::ptr_eq` on two different
allocations and answers 0 where the engine answers 1. It is observable from a
script that compares two values it obtained through different reads of one engine
object (`a === b`), and it is why `crates/compat/tests/absolute_receiver.rs`
checks `logo.parent === base` through an engine-facing evaluation rather than
inside the script. The fix is identity on the engine's id rather than on the
allocation, which means the comparison cannot be `Rc::ptr_eq`; it needs the same
canonical id the host table already computes (`tjs2_canonical_retained_id`).

**The argument registers are copies, not pointers.** `Frame::new` copies each
declared argument once into the callee's block (`exec/frame.rs`), and the pool
the guard-free path gathers into is likewise a copy, where the reference hands
the callee pointers into the caller's registers. What a script can observe is
unchanged — the value a callee reads is the call-time value in both, and a
by-reference write reaches the immediate caller on return — so this is the same
approximation as the one above, recorded once rather than twice.

### 12.3 Two executor gaps the opcode container test records

`crates/compat/tests/scripts.rs` compiles a script for every opcode the table
names, loads the container through the Rust loader, and runs both forms to
compare answers. Two scripts cannot be run yet, and the list
(`EXECUTOR_UNRUNNABLE`) names them so the suite stays honest:

- **the property object's read and write** (`p_propass`, `p_propvariant`). A
  script `property` with a getter or a setter builds a property object, and the
  operator that reads or writes through it does not run in this executor: a read
  answers the property context object instead of invoking the getter. This is
  the same gap the script-diff rows reach from the other side.
- **`invalidate` on a dictionary or class instance under `Scripts.execStorage`**.
  The array form invalidates; the dictionary and class-instance forms fail, so
  the opcode's container loads but its body does not run.

Both are executor defects, not loader ones: the container is written and read
correctly, and every other script in the table runs both forms and answers the
same. The opcode table is `crates/compat/tests/scripts.rs`
(`EXECUTOR_UNRUNNABLE`, line 769); the reference behaviour for the property
object is `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp` and for
`invalidate` `reference/krkr2/cpp/core/tjs2/tjsObject.cpp`.

### 12.4 The C4 gate's game boot: what is evidence, and what is not

The executor column's gate asked for "the game boots through `startup.tjs`".
It does, on the game at `/mnt/DATA/Games/Others/test`, and the evidence is
two measurements rather than a claim:

- **The chain differential**: `crates/compat/examples/boot_diff.rs` runs the
  boot's script sequence — in `startup.tjs` order, through
  `Scripts.execStorage` — once per executor on the same mount and the same
  services, and reports the first script whose outcome differs. Today: 40
  scripts, both executors `ok` at every index, `startup ok`, no divergence.
  This is the measurement that has teeth: the per-script audit
  (`script_diff`) reports 55/55 on the same game and is **blind to the boot**,
  because a script run in a fresh engine can fail identically on both sides.
- **The frame run**: `--headless --frames 600` exits 0 with zero script
  failures, zero timer dispatch failures, zero handler errors and zero action
  failures, at a 16.7 ms median frame. A 60-frame run before the receiver fix
  logged 55 of those four, and they are the class of failure that leaves a
  visual novel looking alive while its transitions and tracking do nothing.

The rules that closed it, each recorded against the engine's own answer before
it was implemented:

| what failed | the rule |
|---|---|
| `Title.tjs(54)` `.setSize(...)` inside `with` | a class body's member is **defined** on the constructed instance; a write that may reach a native fallback installs it on the anchor instead |
| `k2compat.tjs(82)` `Member "require" does not exist` | a closure is an object **and** a receiver; a projection that names the same object must not drop the receiver |
| `AffineLayer.tjs(63)` `super.Layer(win,par)` | a property runs no code, so a property context is not callable and must not overwrite a native member |
| 55 timer/handler/trigger failures | a callable handed to an engine native keeps its receiver across the bridge |
| `SoundBuffer.volume` through `super` | a native property **write** through `super` reaches the receiver's anchor, as the read already did |

**What this is not.** A headless frame run is not a visual check: nothing here
says the title screen draws correctly, and no window was opened. A real run on
a real device with the log captured is still owed before any release claim
(D36), and the two `script_diff`-only green rows stay green because they
always were.**A Rust-owned callable crosses to the engine as a wrapper, and the engine formats the wrapper.** The engine
prints `(object a[t]:b[t])` from the type records it holds (`tjsVariant.cpp:189-205`, `tjsDebug.cpp:502-506`), so
a script function's form is `[unknown type]:...[the global object]` -- it has no registered type and carries the
global as its objthis. Our publication seam builds the stand-in with `inherited(TJS_W("(native function)"))`
(`crates/tjs/cpp/tjs2_abi.cpp:800-804`), so every Rust callable crosses as `(native function) (native function)`
with no objthis, and an engine-served member that formats it -- `a.erase(callable)` is the reproduction -- quotes
the wrapper where the engine quotes the original. `set_class_display` cannot express it: it always writes
`instance of class <name>`.

The change, when this seam is worth fixing rather than deleting: an ABI entry setting the object type verbatim
(`TJSObjectHashSetType`, empty string clears the bracket), a `Tjs2Engine` wrapper for it, `function_object`
setting the stand-in's type from the original's `text_type()`, `object_to_value` crossing a callable as
`VAL_OBJECT` with the original objthis, and a rule giving `NativeMethod` its own `(native function) <Class>.<member>`
identity (`natives/registry.rs`) so a GENUINE native function still prints as one. Proving it needs both
directions: a script function must print as the engine prints its own, and `Math.abs` must still print as a native
function. One sweep row (`Array_instance.erase`) and one corpus case depend on it.
### 12.5 A fuzzer for C5, which is not the same instrument as C4's

The executor's fuzzer works because a program is a tree of expressions: a generator can build one, compare two
answers, and shrink. The object model is not a tree. Its bugs live in *state* -- a member written and read back, a
property whose getter has a side effect, an object invalidated while a reference to it is still held, a class
patched after an instance was made, a subclass whose base is initialised through a native constructor. The
instrument that finds those is a random *sequence* of operations over a small set of live objects, not a random
expression.

Shape: a pool of receivers (a class object, an instance of each native class, a script class instance, a script
subclass of a native class, a dictionary, an array, an octet, a text, a function, null) and a pool of operations
(call a member with argument shapes, read, write, delete, enumerate, invalidate, `instanceof`/`typeof`/`in`,
assign, clone, pass into a native, build a subclass). Each case is a bounded sequence over that pool, with the
script text printed on a divergence. Compare value, kind, raised class and raised text, exactly as the executor's
fuzzer does.

Determinism is a harder constraint here than there, because script-visible state can depend on the clock, the
zone, the filesystem and the engine's own idle rehash. The rules: no clock read (epoch-explicit dates only), no
`Math.random` value comparison, no storage, and a sequence that would depend on member enumeration order is
either excluded or recorded as the enumeration-order item -- it must not become a flaky finding.

The same three harness rules apply, and for the same reasons: a generator digest in every report, the program
text inside each finding, and crash classification that never files an engine death as a divergence. A C5
campaign whose evidence cannot be replayed is worth nothing.
## 13. GPU memory

Open: the config-cycle growth is explained; the fixed descriptor pool is not.
Symptom (windowed Vulkan, real title, after a while of play): `failed to upload
N bitmap(s): out of GPU memory: failed to allocate a texture descriptor set`,
every frame.

1. Grow or size the Vulkan descriptor pool from the live texture count instead
   of the fixed cap (`create_descriptor_pool`,
   `crates/platform/render/src/vulkan/pipelines.rs`), or establish the
   reference's bound. It exhausts past 1024 live textures or when a texture is
   dropped without `destroy`: a hard cap, not a cache limit, and
   `System.graphicCacheLimit` bounds no layers.
2. Keep the overlay object counters (windows/layers/bitmaps/fonts/textures) as
   regression evidence; descriptor-set and `ObjectRegistry` counts are missing.
3. **The render crate hands out three process-global ids.**
   `crates/platform/render/src/texture.rs` (`NEXT_TEXTURE_ID`),
   `render_target.rs` (`NEXT_TARGET_ID`) and `effect.rs`
   (`NEXT_EFFECT_PIPELINE_ID`) are `static AtomicU64` counters that mint the
   identity of a texture, a render target and an effect pipeline. The ids key
   the resource maps that live in the per-state `RenderState` — `NullState`
   (`null.rs`) and `VulkanState` (`vulkan/mod.rs`) keep `Map<u64, …>` of
   textures and render targets — so the identity belongs to the state that owns
   the map, and an L1 crate that holds a process-global counter breaks the
   stateless rule (D9). A per-state counter is not the fix: a handle created
   against one state would then alias a different resource of another state,
   so the state's identity has to become part of the handle. That changes the
   L1 create signatures — `create_texture` and `create_render_target` take no
   state today, `create_effect_pipeline` already takes `&mut RenderState` — and
   their call sites in `engine` and `app`. The gate that would notice it does
   not yet (§15).

## 14. Android

The Android target is **never built or tested on the development host**: no NDK
is installed and none may be installed. Android-only code is reviewed here and
run on a machine that has one; anything not compiled is documented as unverified
(`AGENTS.md` §0.4).

* **No Android toolchain on the host.** Downloading or installing the Android
  SDK, the NDK, the command-line tools or any platform/build-tools package is
  not permitted. The Android build belongs to the `apk` CI job and to a
  machine that has the toolchain. Kotlin changes in `android/` are reviewed by
  reading, and the launcher UI is therefore unverified until CI or a device
  builds it.

* **On-device validation of everything (D36)**: startup, decode, render,
  MediaCodec (compile-checked, never run), `memfd`, touch mapping, surface
  recreation and **font resolution** (a requested face loads), captured in
  `<filesDir>/krkr.log`. No release without this run; the cpal audio backend has
  never played on a device.
* **The font and the window-size changes are compiled and tested on the
  host, not run on a device.** The host font directories follow the selected
  platform rather than the build target, and the window's resolution is the
  launcher's choice; both are compiled and tested under the
  `platform-android` feature on the host, and neither has run on a device.
  The APK's run on a real device is the verification they need.
* **PSB/PSD L1 crate on Android.** `forkunion` has a C++ core; the host build
  compiles, but the aarch64 Android build and run are unverified. If it fails,
  use `forkunion`'s `portable` feature and record the result.
* **A device launch can die with no report in the engine log.** On a
  device, four launches of one title ended with the app process gone a few
  seconds after the game Activity started: the launcher's log shows the
  launcher Activity being recreated, the engine's log stops mid-startup, and
  the state file is left at `starting` with a dead pid. There is no Rust
  error, no panic message and no `failed` state, so the process died outside
  the engine's error paths: a native abort or a system kill. The engine log
  cannot say which, because a native abort leaves no trace in it. The
  launcher now reads Android's record of why the process ended
  (`ApplicationExitInfo`) and names the reason, and the engine writes a
  failure when a panic unwinds out of the entry point, so the next occurrence
  is diagnosable. **Open: the underlying death is not root-caused.** The
  decisive artefact is the device's own crash record (`adb logcat -b crash`,
  or `dumpsys dropbox data_app_native_crash`), which names the faulting
  library; the engine's log cannot.
* **Platform and launcher gaps.** Nothing handles audio focus, pause/resume or
  losing focus, and surface recreation restarts the game from scratch
  (`docs.old/audits/android-jni-review.md` F5). No drift guard exists between the
  Kotlin option constants (`RuntimeOptions` in `android/.../RuntimeSettings.kt`)
  and the Rust ones (`crates/platform/api/src/config.rs`). The drag-slop
  threshold is a fixed 16 px where the reference scales by DPI, and the launcher
  UI is hardcoded English: `strings.xml` holds only `app_name`, with no
  `values-zh` (`docs.old/audits/android-ui-review.md` F5).

* **The package's size, and what is left in it.** The measured package was
  37,607,087 bytes: 24,001,412 of dex, 12,569,456 of native library, and the
  rest. The dex is the launcher - 65% of its method bytecode is Jetpack
  Compose, and 569,498 bytes of that is Material 3 the launcher never calls.
  Three things landed: R8 with a keep-rule file the release job verifies
  against the built package, the dex compressed in the package (the same bytes
  deflate to 8,285,512), and the resources shrunk. **The size of the result is
  not yet measured** - it needs the `apk` CI job, and the release job holds
  the package to 30 MiB so a build that lost the shrinker fails. The native
  library is 12,569,456 bytes: 8,673,996 of code, 1,473,828 of literals, 912,652
  of unwind tables and 458,088 of dynamic relocations, of which about 3.6 MB is
  the C and C++ the engine carries (the TJS2 virtual machine, the Opus decoder,
  oniguruma).

  **Open: the packed relocations.** The library's 19,070 relative relocations
  cost 458,088 bytes as `Elf64_Rela` and about 5 KB in the packed `DT_RELR`
  form, so the packing is worth 453 KB - 1.2% of the package. It is **not**
  enabled: the device loader's ability to read the packed form cannot be
  verified on this host, and the failure mode is an app that does not start.
  One device launch settles it; `KRKR_ANDROID_PACK_RELOCS=1` would turn it on
  (`crates/android/build-android.sh`).

* **The launcher keeps Compose, and the direction is a native UI.** The
  launcher is 4,056 lines of Kotlin, of which 1,506 are logic that no UI
  change touches and 1,771 are Compose. Replacing the toolkit with plain
  Android views would remove the dex's 65%, but the launcher is unverified on
  any device, so a rewrite nobody can see run is not a trade worth making. The
  direction is a launcher drawn by the engine's own renderer - the Vulkan
  pipeline, the text rasteriser and the font registry are already there - which
  would remove the toolkit and the dex with it. **Open: that is a project, not
  a patch.**

* **The gameplay harness's scene routes do not reach their scenes.** The
  title page's button column sits at coordinates the harness recorded before
  the logical screen became 1920x1080; the settings click at `(165, 1095)` is
  15 pixels below the bottom edge, so `--scene settings` loads `custom.ks` and
  never `option.ks`. **The title-to-settings measurement in `docs/perf.md`
  §11.8 is therefore not a scene-change measurement** - it is the same path
  the text route takes. The positions have to be read off the title page and
  made relative to the logical screen before the number means anything.

* **The harness's route never reaches a real window.** The route's clicks are
  injected as platform events and the frames are drawn into an offscreen
  target on the device: the measurement shape opens no window, and a
  measurement never puts one on the user's desktop. A defect that only a real
  window shows - a swapchain that is rebuilt, a surface that is lost, a
  window the player resizes - is therefore not caught by the route. The route
  needs a windowed variant that is a check and not a measurement: a run that
  drives the same clicks through a real window and proves the same pages.

  The harness's own click cannot show a mismatch between the picture and the
  click either: the click's device position is derived from the engine's own
  mapping, the mapping the application takes a real click back through, so
  its round trip is exact at any surface size and a wrong mapping cancels
  out. The harness proves that the click reached the script, not that the
  picture is where the script's pixels are.

## 15. Comments-gate debt

`house-style` (`scripts/krkr_gates/checks/house_style.py`) enforces the D31
rules (AGENTS §6): no external-engine citation or history narration outside
tests, and no `#[allow(clippy::…)]`/`#[expect(clippy::…)]` anywhere. Neither has
an allowlist exemption.

* **Citation and history baseline.** Pre-existing findings live in
  `scripts/allowlists/house_style_baseline.txt` — JSON Lines keyed to the
  normalized comment line, **3299 entries over 114 files** (3557 finding sites).
  The baseline is **debt**: burn it down in file batches, largest first
  (`compat/src/natives/sound.rs` 246,
  `compat/.../motion_player/player_members.rs` 150,
  `compat/.../visual/timer.rs` 124, `compat/.../system.rs` 118), deleting each
  entry as its comment is rewritten.
* **Four production comments name the reference engine's constants.**
  `crates/engine/src/layer_ops.rs` lines 436 and 439 (the `COPY_MAIN` /
  `COPY_MASK` constants) and lines 1469–1470 (the `blit_plane` doc comment)
  name `TVP_BB_COPY_MAIN` and `TVP_BB_COPY_MASK`. The house-style rule
  matches `\bTVP\b`, so an underscore-joined name is not a finding and these
  four are not in the baseline. A change is landing in that file, so the
  comments are rewritten there and not in a separate edit.
* **`unsafe` blocks with no `// SAFETY:` note.**
  `scripts/allowlists/layering_allow.txt` now baselines four files; each still
  carries the debt: `compat/.../motion_player/{emote,helpers,player_members}.rs`
  and `natives/scripts.rs`. Write a real safety argument per block (AGENTS §5;
  `docs.old/audits/unsafe-inventory.md` §2.6).
* **A process-global counter is not in the `stateless` rule list.** The check's
  patterns cover `static mut`, `thread_local!`, `lazy_static!`, `LazyLock`,
  `OnceLock` and `OnceCell` only, so the three `AtomicU64` id counters of the
  render crate (§13) are reported as clean. Add the rule when the counters are
  gone, and not before: a rule that fires on a known, recorded defect would
  turn the gate red for it.
* **The tree drops the result of about 110 file-system calls.** The shape is
  `let _ = std::fs::remove_file(...)`, `let _ = std::fs::remove_dir_all(...)`
  and `let _ = file.flush()`: the error is discarded, so a failure that is not
  a missing path is invisible. The count is `grep -rn "let _ = std::fs::"
  crates/ --include=*.rs | wc -l`: **110** sites of the `std::fs` shape, plus
  one that drops a `flush()`, 111 in all. The crates carry them as `compat`
  35, `tjs` 22, `android` 16, `engine` 13, `app` 12, `platform` 10,
  `devtools` 2. Most are test fixtures cleaning up their temporary
  directories. The runtime production sites are in the Android launcher's log
  writer - `crates/android/src/log_file.rs:143` (the flush) and `:158` (the
  rotation's oldest file), and `crates/android/src/state.rs:246`, `:251` and
  `:257` (the temporary state files) - where a dropped failure loses a log
  record or a rotation without a word; `crates/tjs/build.rs:295` and `:647`
  drop two build-time cleanups. **Open question:** the rule that covers a
  best-effort cleanup is that a missing path is success and every other
  failure is reported, and the Android's log writer already has that shape for
  its renames (`crates/android/src/log_file.rs`, `rotate`), so the tree has one
  place that does it right and many that do not. The work is to give the
  cleanup a named owner that says it once - the rule belongs in the
  error-handling rules (`AGENTS.md` §4) and in
  [`docs/rules/code_styles.md`](docs/rules/code_styles.md) §4, not in a hundred
  call sites - and to decide deliberately what the test cleanups do: a test
  that cannot remove its temporary directory has lost nothing the engine
  needs, but the decision must be said once rather than implied by 110 sites.

## 16. Deferred design work

* **The vendored reference tree and the classic engine disagree about the
  script-visible colour. The tree is the oracle; the classic is a recorded
  difference.** The tree in `reference/` is the **KrKr2 Emulator**
  (`github.com/2468785842/krkr2`), the cross-platform emulator with the
  Android build that this port is measured against; the classic engine
  (`krkrz/krkrz` @ `fd5c4baa6a2ef5978db1bd043634351f48667daf`) is the
  original KiriKiri2 the games were made for, and it differs from the tree
  in the colour domain:
  * the tree's internal pixel memory is RGBA bytes and every write path
    applies `TVP_REVRGB`
    (`reference/cpp/core/visual/LayerBitmapIntf.cpp:205` `SetPointMain`,
    `:236` `Fill`, `:385` `FillColor`), so a plain script colour is **drawn
    as named**; the classic's memory word is `0xAARRGGBB`
    (`visual/LayerBitmapIntf.cpp:218-223`) and it draws the same way.
  * the tree's *readback* returns the raw GL bytes
    (`reference/cpp/core/visual/ogl/RenderManager_ogl.cpp:1079-1087`), so its
    `getPixel` reports `0x00BBGGRR`; the classic masks the alpha off its
    `0xAARRGGBB` word (`visual/BitmapIntf.cpp:49-54`) and reports
    `0x00RRGGBB`. The port follows the tree.
  * the tree's `drawGlyph`
    (`reference/cpp/core/visual/LayerIntf.cpp:4513`) and its image
    function's text and glyph paths
    (`reference/cpp/core/visual/ImageFunction.cpp:1058`, `:1160`) do **not**
    apply `TVP_REVRGB`, so they draw the red and the blue exchanged; the
    classic has no `TVP_REVRGB` at all and draws every path as named. The
    port follows the tree.
  * the tree resolves a system colour through a table keyed by the whole
    word, with the fallback that keeps the low 24 bits
    (`reference/cpp/core/environ/Application.cpp:874-940`); the classic
    resolves it through the OS, indexed by the low byte, and an index the OS
    does not know paints black (`visual/win32/TVPColor.h:37-42`). The port
    follows the tree.
  * the tree's grey ramp weighs the channels by byte position on its word
    (`reference/cpp/core/visual/tvpgl.cpp:10350-10390`); the classic's
    weighs them by byte position on the other word, so the red and the blue
    swap places (`visual/gl/blend_functor_c.h:883-891`). The port follows
    the tree.
  A game made for the classic may observe the classic's behaviour where the
  two differ; the port implements the tree, and each difference is recorded
  here so the choice is visible rather than accidental.
* **The tree in `reference/` is the only reference; the classic engine tree is
  not a reference at all.** The tree is Kirikiroid2 - the classic
  KiriKiri2 engine built for Android and then carried to the other
  platforms - which is the engine this port is measured against; the tree
  says so itself (`reference/cpp/core/environ/android/AndroidUtils.cpp:38`,
  `org/tvp/kirikiri2/Kirikiroid2`;
  `reference/cpp/core/environ/ConfigManager/IndividualConfigManager.cpp:6`,
  `Kirikiroid2Preference.xml`;
  `reference/docs/KRKR_PLUGINS.md:30`). It is the whole classic engine,
  modernised: its own TJS2 (`reference/cpp/core/tjs2`) and its own plugin
  set. A difference from the classic engine source
  (`krkrz/krkrz` @ `fd5c4baa6a2ef5978db1bd043634351f48667daf`) is a recorded
  observation about the classic, never a deciding source: when the two
  disagree, the tree decides, and the port implements the tree. The
  comparison in the entry above is kept for that purpose only.
* **The TLG6 decoder's intermediate word uses the classic engine's layout.**
  The port's TLG5 decoder uses the tree's word layout and its TLG6 decoder uses
  the classic engine's, so the two decoders disagree with each other even
  though the decoded image is bit-identical either way. The tree decides
  (this section), and the classic engine is never a deciding source, so the
  TLG6 decoder should use the tree's layout. What the tree's own TLG6 path
  does has to be established first; the classic layout was taken from a
  matching recipe, and the port's TLG5 decoder is the reference for the
  word shape.
* **The references into `docs.old/` are known-unreachable and stay.** The
  superseded design record and the read-only audits are not part of this
  repository, so every reference to that directory resolves to nothing: 183
  mentions across 50 tracked Markdown files, and 13 more in production
  comments (Rust, Kotlin, Gradle, the manifest, CI). That is accepted: the
  directory is obsolete and untracked, and the references are the record of
  where a statement came from. Do not spend an audit on them, and do not
  reword a production comment because of one.

  The exception is a pointer to a page that **never existed in this
  repository's history** - `docs.old/android.md` was one, and it was
  referenced 38 times. A pointer to a file that was never there is not a
  record of provenance; it is a broken link that reads as one. Those are
  rewritten to name the page that holds the material now, or the sentence is
  rewritten to state what is true.
* **L2's blend kernels are keyed by the script's operation-mode numbers.**
  `crates/engine/src/layer_ops.rs` holds a `ModeKernel` per mode whose
  discriminants are the numbers the script reads and writes, and the mapping
  from a script mode to a kernel lives in L2 as well. The names are generic,
  but the numbering is the script's, so the coupling is in the wrong layer:
  the script's vocabulary belongs to L3, and L3 reaches L2 only through
  `crates/compat/src/engine_api.rs`. Moving the mapping means an L2 API change
  with a surface impact, so it is a design change of its own and not a
  cleanup.
* **The same Photoshop kernels live in three places.** The family is written
  out in the L2 path (`crates/engine/src/layer_ops.rs`), in the L1 software
  renderer (`crates/platform/render/src/cpu.rs`) and in the GPU program
  (`crates/platform/render/shaders/dst_blend.frag`). The layers forbid the L1
  renderer from calling L2 — the dependency direction runs the other way — so
  the duplication is forced; but three copies of one kernel family are free to
  drift apart, and the L1 renderer matches the reference for the whole family
  (max difference 0) while the GPU path does not (§4). The reference has one
  spelling of the family
  (`reference/cpp/core/visual/gl/blend_function.cpp:526-547`,
  `reference/cpp/core/visual/gl/blend_variation.h:63-106`), and a change to
  the family has to be made in all three copies.
* **The tree resolves a relative storage name against the media's current
  path; the port does not.** The tree keeps a current path per media
  (`reference/cpp/core/base/StorageIntf.cpp:134`), resolves a relative name
  against it (`reference/cpp/core/base/StorageIntf.cpp:367`, `path =
  mediarec->CurrentPath + path;`), and sets it through `SetCurrentDirectory`
  (`reference/cpp/core/base/StorageIntf.cpp:443-453`, exposed as
  `TVPSetCurrentDirectory` at `:535-538`). At startup the tree sets it to
  the project directory
  (`reference/cpp/core/base/impl/SysInitImpl.cpp:165`, `TVPSetCurrentDirectory(TVPProjectDir);`)
  and to the executable's directory
  (`reference/cpp/core/base/impl/SysInitImpl.cpp:131`). The port has no
  current-path notion: a relative name is resolved against the auto-path
  table and then every mounted archive, in a different order
  (§8 F3/F4). A relative name that the tree finds under the current path
  is therefore missed by the port.
* **TJS VM in Rust** (`docs.old/migration/08` §10.7) **and `streams.cpp` as a thin
  C++ adapter over it** — both deferred. `streams.cpp` is the only port-authored
  C++ besides the ABI boundary, and every save-path memory-safety defect was in
  it.
* **The all-shader transitions need their own programs.** The generic loader
  landed with the effect draw path: `engine::shader` registers a program,
  creates and caches its pipeline, and the kinds that have a program
  (`crossfade`, `scroll`) are drawn by the projection instead of being
  blended into a bitmap. What is left is a program per kind that needs a
  per-pixel rule or a coordinate warp (`universal`, `mask` and the seven
  `extrans` kinds), and the selection of a program from `engine_api` (the
  seam carries the draw today, not a program). The endpoint composite belongs
  on the device as well: the reference composites into a device texture and
  reads the source from the source layer's cache, so the transition's own
  picture is a device resource and not a bitmap the CPU blends into. L1 keeps
  only the backend mechanism and is never named by L3. The CPU transition path
  remains the null/headless implementation and the pixel oracle.
* **A GPU text path and an L3 render-target surface.** `RenderContent::Glyphs`
  is rejected by both renderers, `supports_glyph_atlas` is false everywhere, and
  `create_render_target`/`read_render_target` are plumbed by neither `engine`
  nor `compat`, so `D3DAdaptor.captureCanvas` cannot copy a rendered texture
  into its layer. Text stays CPU-rasterized into the layer bitmap (D34);
  `docs.old/optimization.md`.
* **Zero-copy image presentation** — uploads use a host-visible staging buffer;
  the surface path needs `AMediaCodec_getOutputImage`, which `ndk` lacks.
* **C++ `-O2 -flto`** — the objects become LLVM bitcode and only the
  Android link validates it, so it needs a device A/B. `-O3`,
  `-fvisibility=hidden` and `mimalloc` were measured and rejected
  (`docs.old/performance.md` §7).
* **The timer's fire boundary is a whole millisecond, the reference's
  is a sub-millisecond one.** The reference's timer thread compares the
  deadline against the wall clock in sub-millisecond units and fires when the
  clock is *strictly* past the deadline
  (`reference/cpp/core/utils/impl/TimerImpl.cpp:128`); the port's timer sees
  the engine clock's whole-millisecond value and fires at the deadline. The
  two agree everywhere except when the elapsed time lands exactly on a
  deadline, which no real frame sequence does — 100 000 frames of 16.6 ms
  never hit one. Closing it would mean handing the registry a fractional
  time, and the registry's whole-millisecond interface is the L2 surface.

## 17. Verified — do not re-open

Checked and found *correct* (or correctly inert); changing any of these needs
new evidence.

* **Engine-side defects: our side is correct, do not "fix" it to match.** Three
  divergences the differential fuzzers find are defects of the original
  implementation, recorded here so no worker changes the Rust side to reproduce
  them by accident.

  *A class object's call answer.* `tTJSNativeClass::FuncCall` never writes the
  result register (`tjsNative.cpp:305-378`; the tree's copy at
  `crates/tjs/cpp/tjs2/tjsNative.cpp:390-414`), so what a script reads back is
  whatever a previous call left there -- probes show `12345`, `-3`, an object
  from an earlier expression, depending on history. Our executor answers
  `void`, which is the only defensible answer, and nine native-fuzz findings
  (`native_fuzz` digest `6d669ddb2b0f49f3`, replays `1:104`, `1:27`, `1:0`,
  `2:66`, `2:27`, `2:82`, `2:131`, `2:37`, `2:135`) are exactly this and are
  closed as engine-side.

  *Octet to text.* Converting an octet to text in the original walks a bogus
  `Release` and dies (`tjsVariant.cpp`, `tjsVariantString.cpp`); every
  compiled-engine SIGSEGV the executor and object fuzzers report is this one
  cause, in two unwind contexts. The Rust side raises the conversion refusal the
  original's own message describes.

  *A `Date` field setter's `-1` sentinel.* The original commits the sentinel
  into the object's fields before it raises (`tjsDate.cpp:190-213`), so a
  script that catches the error can observe a half-updated date. Our side
  reproduces that observable state exactly, because a compatibility emulator
  shows a script what the original shows it -- the raise included; the
  arithmetic is already identical.

* **R6** `Font.getTextWidth`/`getTextHeight` are not rotated; only `getEsc*`
  apply the angle. **R7** `System.stayOnTop` is not a reference member. **M4**
  MIDI/CDDA are compiled out and both class sets are inert arity-checked no-ops.
  **PN9** reference-stub members stay as they are. **F7** `exists` on a
  directory matches `TVPIsExistentStorage`; **F1** a scanned archive is skipped
  with a warning, an explicit `--archive` entry is a typed error
  (`09-game-loading.md:71-75`).
* **Presentation and pixel translation are in place**: one Fit-with-letterbox
  rule (D39) and the VM↔device mapping owned by L2 (D40/D41), no
  `ScalingMode`/`--scaling` left. Render-resolution decoupling stays deferred
  (`07`).
* **The window's size report reaches the engine's surface in every mode.**
  A run's resolution is the launcher's choice - the platform's own resizable
  window, a declared resolution or a fullscreen window - but the framebuffer
  follows the window in every mode, because the swapchain's extent is the
  window's extent. The compositor's report of the window's size therefore
  reaches the engine's surface in every mode, and the presentation mapping
  the click is taken back through describes the framebuffer the picture is
  drawn at. What a run keeps fixed is the *client* size it adopts, not the
  surface it draws into.
* **The surface size and the presentation mapping are one size.** The engine
  fits the presentation to its own surface size, so the mapping's device size
  is the surface's size and the two cannot disagree; a resize that changes
  one changes the other.
* **The host font directories follow the selected platform, not the build
  target.** The platform is chosen at compile time, so the Android backend
  carries the Android directories and the desktop backend carries the
  desktop's, and the Android list is compiled and tested on the host whatever
  machine the check runs on.
* **GPU decoding is not the lever**: MediaCodec is configured with no surface,
  TLG is entropy-coded with serial dependencies, the pixels must return to CPU
  memory for `getPixel` (D34), and the renderer has no compute pipeline. The
  lever is scheduling (§1.2).
* **Parity is 100% with empty allowlists** — 0 missing and 5 extras
  (`Layer.getTextHeight`, `Layer.getTextWidth`,
  `KAGParser.multiLineTagEnabled`, `KAGParser.paramMacros`,
  `PhaseVocoder.__TvpPhaseVocoder`; `docs/native_parity.md`) — but 100% parity
  is not behaviour coverage (§6 C14, §9 PN8).
* **`VideoOverlay` frames** composite into `layer1`/`layer2`; start-up cost is
  measurable per script, native and phase (`docs.old/startup-attribution.md`).
* **The error-handling scan over-reports by design** (it cannot tell a `Result`
  receiver from an `Option` one); a site with no
  `scripts/allowlists/error_handling_allow.txt` entry fails the gate. Startup
  slowness on the game mount is environmental (FUSE), not code.


* **An archive member that carries the game's text cipher is read as text.**
  The cipher container is the three-byte signature `FE FE <mode>`, the
  mandatory UTF-16LE mark and then the payload
  (`reference/cpp/core/base/TextStream.cpp:271-280`), and the port decodes it
  in the text layer (`docs/code/compat/text.md`); the reference's text
  *reader* takes the payload one byte earlier
  (`reference/cpp/core/base/TextStream.cpp:87-89`), so such a member decodes to
  shifted garbage there. The XP3 filter is a different mechanism and is
  registered only when the application ships `xp3filter.tjs`
  (`reference/cpp/plugins/xp3filter.cpp:550-564`).
## 18. Image-pipeline follow-ups

The deferred image pool, its L3 wiring, the cache insert and the startup
counters are landed. The whole workspace suite and the static gate are green.
The six earlier failures are closed:

* the motion mesh test now evaluates the previous-frame patch in normalized
  box coordinates instead of player-pixel coordinates;
* `dispatch_ui`, `xp3_filter`, `xp3_filter_deferred` and `wuvorbis`
  link the lazy plugin that owns the member or decoder they use
  (`windowEx.dll`, `win32dialog.dll`, `fstat.dll`, `wuvorbis.dll`,
  `wutcwf.dll`) before they create the object or open the stream — lazy
  registration is the reference behavior, not a test workaround;
* `Scene::resize_bitmap` resolves a pending image before preserving the
  overlap, so `Layer.setImageSize` and `Layer.openMovie` no longer panic;
* every `layer_ex` read/write seam resolves the pending image first;
* a deferred decode enters the decoded-image cache, and the startup log adds
  the pool's decode count and time to the synchronous codec counters.

Landed in this follow-up:

* Colour-keyed loads defer like unkeyed ones: the key runs as a worker
  pass, the keyed pixels enter the cache, and a repeated load is a hit.
* Province loads allocate first, tile a smaller image up to the main size, and
  deallocate on failure, matching `LayerIntf.cpp:2893-2914` and
  `GraphicsLoaderIntf.cpp:980-1031` / `:1092-1112`.
* `GdiPlus.Image` loads through the decoded-image cache, and
  `Layer.drawImage*` accepts an `Image` argument with its rotate/flip applied.

Remaining:

* Province loads stay synchronous: the plane's raw read seams (`getProvincePixel`,
  `provinceImageBuffer*`, layer hit-testing) take `&Scene`, so making them wait
  would require every read path to become mutable and would turn the deferral
  into a frame pause. A full-colour or colour-keyed load has one owning bitmap,
  which is why it can defer. The reference's province load is synchronous, so
  this is not a compatibility gap.
* The province loader still decodes RGBA and takes the red channel; the
  reference decodes `glmPalettized` and rejects true-colour sources, so a
  palettized source's plane index is not reproduced yet. The cache key also
  omits the desired main size (output is identical; only LRU/accounting).
  These are recorded residual gaps, not silent fallbacks.
* `Layer.drawImage*` also accepts the compatibility `Layer`/`Bitmap` shapes
  in addition to the reference's `GdiPlus.Image`; that widening created the
  pending-source path and is a compatibility surface change of its own.
* The Android pacing and `AHardwareBuffer` readback paths are uncompiled and
  unverified on a device (no NDK host); one NDK build remains required.
* The pool's counters are cumulative from pool creation; the app merges them
  before the startup snapshot, so they are a startup figure, not a live
  gauge.
* The copy family's arithmetic **below the full opacity** is an
  approximation. The reference's method table gives every copy method a
  full-opacity spelling and a below-full-opacity spelling
  (`reference/cpp/core/visual/RenderManager.cpp:2396-2400`): `bmCopy` runs
  `Copy` / `CopyColor` / `ConstAlphaBlend` and `bmCopyOnAlpha` runs
  `CopyOpaqueImage` / `CopyColor` / `ConstAlphaBlend_d`. The two paths of the
  tree disagree on the alpha below the full opacity: the GL method's alpha
  blend function holds the destination's alpha
  (`reference/cpp/core/visual/ogl/RenderManager_ogl.cpp:3162-3168`) while the
  CPU twin `TVP_const_alpha_blend` drops it
  (`reference/cpp/core/visual/gl/blend_function.cpp:347`,
  `reference/cpp/core/visual/gl/blend_functor_c.h:662-672`). The port keeps
  its established `ConstAlpha` kernel, which follows the GL spelling and
  holds the destination's alpha. Recorded as an approximation with its
  reference gap, not as a verified match: it is the alpha byte alone, and the
  GL path is the tree's live one. The hold flag has no effect below the full
  opacity, because the cache's below-full-opacity spelling is the same with
  and without it; the compat passes it at the full opacity alone.
* The decoded-image cache copies the pixels it holds instead of lending them
  (`crates/engine/src/scene.rs`: the cache is at 776-857, `take_copy` at 807
  clones the entry out, and the callers clone the pixels again at 4142 and
  3471; a `DecodedImage` owns a `Vec<u8>` of RGBA8, so every clone copies
  them). Lending the pixels means that every in-place pixel write becomes a
  whole-image copy while the cache still holds a reference, because the
  `Arc<BitmapState>` alias is fixed by `layer_ops::DrawSources`
  (`crates/engine/src/layer_ops.rs:164`). The cache's key and its byte
  accounting must not change.

## 19. Pixel-translation wiring decision

The L2 mapping is required and correctly placed: `Engine::vm_size()` reads the
primary-layer rect (L2 state), `surface_size()` comes from L1, and only L2's
projection/input seam can name both spaces. L3 must not name a device pixel;
`app` only applies the value.

The audit found that the two currently test-only methods have no correct
script-visible consumer:

* `raster_scale()` is one line, but using it requires the text path to stop
  compositing glyph coverage into the VM-resolution layer bitmap; the current
  softness at `s > 1` is a permitted D34 rasterization approximation.
* `vm_pixel_region()` is the device-access mapping for a **framebuffer**
  read. Every reference read (`Bitmap.getPixel`, `Layer.piledCopy`,
  `Layer.saveLayerImage`, province images, the layer_ex raw readers) addresses
  a bitmap, not the presented frame; routing those through the device backing
  would change script-observable values away from the reference.

Decision: keep the CPU VM bitmaps for every reference read, leave
`vm_pixel_region` unused rather than wire it into `getPixel`/`piledCopy`/
`saveLayerImage`, and treat a device-resolution capture as a separate additive
capability on the existing offscreen `RenderTarget` API (never as a change to
the reference members). `raster_scale` is deferred until the GPU text path is
production.

The per-node `dst`/clip bake is gone. The presentation is one transform on the
projected render-scene root: `PixelTranslation::root_transform()` returns
`Transform2D { scale: (s, s), translate: offset }`, which L1 already composes
during traversal. The render-only overlay carries the inverse transform so its
authored device pixels stay put. No L1 API change was needed, and `Affine2`
remains the backend's internal expansion of `Transform2D`; a full matrix field
would be over-general for a Fit-only mapping.

The remaining readback question is unchanged: `vm_pixel_region(x, y)` is the
device region a VM pixel covers, but no reference read addresses the presented
frame, so it stays unused rather than changing `getPixel`/`piledCopy`/
`saveLayerImage`. A device-resolution capture is a separate additive capability
on the offscreen `RenderTarget` API; `raster_scale` is deferred until the GPU
text path is production.

## 20. The pose on the backend: two known gaps

The motion player's pose lives on the backend now: a persistent per-layer pose
surface, the projection draws it over the layer's own image, and the pixels a
script reads are the image's pixels with the pose composited over them, read
back on demand and cached per pose revision. Two gaps are open.

- **The null backend clears its offscreen target to opaque black, the Vulkan
  backend loads it.** The Vulkan's offscreen render pass uses a load operation,
  so the attachment keeps its content and the pose accumulates on it. The null
  backend's `render_scene` clears the buffer on every render, so the pose
  surface does not accumulate there. The pose surface's first draw now starts
  it transparent, which makes the two agree for the frame the surface is
  created, but the null backend still loses the accumulation. The fix is in
  the null backend: the clear belongs to the presentation path
  (`composite_presented`, which corresponds to the Vulkan's swapchain pass and
  does clear) and not to the offscreen target path.
- **The projection is rebuilt only when the scene's structure revision moves,
  and the pose surface's creation does not move it.** The node appears because
  the motion player resizes the target layer's rect on the first draw, which
  is structural. If a pose surface is ever recreated without a structural
  change, the projected node would keep the old texture handle. No test covers
  the engine's frame with a draw list:
  `crates/engine/tests/motion_draw_list_gpu.rs` drives the scene directly.

## 21. The pre-rendered font's shadow is placed one pixel off

The pre-rendered font path draws the blurred shadow at the sharp character's
origin, while the reference moves the blurred character's origin by
`-blur_width`
(`reference/krkr2/cpp/core/visual/CharacterData.cpp:141-158`,
`reference/krkr2/cpp/core/visual/LayerBitmapImpl.cpp:911-912`). The
rasterized path in this engine places it correctly, so only the `.tft` path
differs, by `blur_width` pixels (one pixel for the game's edge font).

The drawn pixels are script-observable (`getPixel`, `saveLayerImage`), so this
is a divergence from the reference and not a rounding difference. It was found
while measuring the extras route's text cost and was deliberately left alone:
the fix changes the drawn pixels, and it belongs in its own reviewed stage
rather than inside a performance change.

The fix is to place the blurred mask at `glyph.x + blurred.x()` (and the same
for the vertical offset) in the pre-rendered draw path.


## 22. The class instances keep their script evaluator

The compat's data containers - the fresh arrays and dictionaries - are built
with the VM's own constructors, behind one helper
(`crates/compat/src/natives/construct.rs`). The class instances are not, and
they are not going to be: `new Date()`, `new GdiPlus.*`, `new Bitmap`,
`new Rect`, `new MenuItem`, `new Motion.*` and the rest still reach the
script evaluator, because the VM's ABI exposes no constructor for a
registered class - only the compiler reaches one.

That limit is deliberate. Exposing a class constructor would change the VM's
API, and the API is where the mistakes would live: a constructor that does
not run the class's initializer, or that runs it in a different order, or
that lets a script observe a half-built object. The performance win does not
justify that risk, so the work stays inside L2 and L3.


## 23. The native-resolution rendering: what is left

The experimental `--native-resolution` flag is landed, and so is the filtered
sampling it asks for: the device samples every texture with a bilinear filter
instead of point-sampling it, so a magnified picture is smooth instead of
blocky. Those are stage 0 and stage 1, and the stages after them are the ones
below.

Stage 5 is landed as well: the Android launcher carries the choice in its own
settings store, under the key `native_resolution`, and an invalid value is
rejected with the option name and the accepted values. The desktop's
configuration file still cannot set it: there the choice is a launch argument
and the file is not its store.

The policy is the sampler's filter and nothing else
(`engine::RenderPolicy`): it reaches the device through the pipeline's
configuration, so the engine's policy and the device's sampler cannot
disagree. It cannot move a click either - the translation still maps the
script's pixels to the device's, so the picture and the click are the same
picture whatever the filter is.

The choice is a launch-time choice the shared runtime configuration does not
carry, the Fit-with-letterbox presentation is untouched, the logical screen
does not move, and no script-visible value changes. The architecture and the
recorded divergence are in [`docs/arch/l2.md`](docs/arch/l2.md) §4.

The stages are: stage 2, the device-scale content; stage 3, the hi-res text;
stage 4, the sampler's own details. The scale change is the design question
inside stage 2, and the measurement is what every stage needs.

What is left, in the order it should be done:

* **Stage 2: the device-scale content.** The content the engine rasterizes -
  the vector shapes and the text - is still produced at the VM resolution, so
  its edges are one VM pixel wide and the device magnifies them. Producing it
  at the device scale needs a per-layer canvas beside the VM bitmap (the
  memory is `c²` per layer with drawn content), a content handle the L3
  natives write through, and a projection that reads the canvas's texels
  instead of the bitmap's. The VM canvas stays exactly as it is, so the
  script's pixels do not move.
* **The scale change.** The content scale `c` follows the live Fit scale, so
  a window resize makes a device-scale canvas stale. The options are to pin
  the scale per layer and report the staleness, to keep a content log per
  layer and replay it at the new scale, or to rebuild the canvas by
  re-sampling the VM canvas. The first is cheap and visibly wrong after a
  resize; the second is correct and grows without bound on a layer the script
  redraws every frame.
* **Stage 3: the hi-res text.** The system-font path can rasterize the
  glyphs at `size · c`; the coverage cache is keyed by the size, so the
  device-scale glyphs are their own entries. The pre-rendered `.tft` fonts
  cannot: their glyphs are fixed-size bitmaps, so they are resampled and stay
  low-res. That limitation is a property of the format, not of the engine.
* **Stage 4: the sampler's own details.** Anisotropy (a shallow-angle texture
  still shimmers with a plain bilinear filter) and a mipmap chain (the
  minification case aliases without one) are separable from the filter
  itself.
* **The measurement.** The frame time, the VRAM and the upload bandwidth with
  the flag on and off, on a real title, on a quiet machine.

What is unverified until the APK is built and run on a device: the Kotlin
launcher side is reviewed by reading (the Android target is never built on the
development host, §14), and the effect of the choice on a real device surface
is unmeasured. The measurement the stages need is not done.

## 24. Removing the other implementation: the order, and what proves each step

The goal is a VM that is a plain Rust module: the engine constructs it,
registers classes, evaluates and executes, with no boundary and nothing to
marshal. Everything below exists to make that true without losing the ability
to tell whether a behaviour changed.

**1. A retained value is owned by Rust.** Today a retained object is resolved
through the other implementation's "most recent object" slot, so the Rust
executor cannot produce one and a discarded one is freed while in use
(`exec_script_discard_does_not_pin_its_object_result` dies). `retained.rs` and
`engine_core.rs` already hold the table; the entries in `lib.rs` have to use it.
*Proof:* `cargo test -p tjs --lib` green with production entries on the Rust
executor, and no leak in the retained map.

**2. Production runs the Rust executor.** `exec_script`, `eval` and the
retained variants run Rust; the compiled entries survive as oracle-only
entries. *Proof:* the workspace suite, plus a real game booted headless whose
output is unchanged.

**3. The oracle's answers are recorded, before the oracle is deleted.**
`script_matrix` and `member_behaviour` gain a recorded mode whose fixture is
committed with a digest over the whole recording. *Proof:* record, then check
with the engine forced absent, and **watch the check fail** on one perturbed
answer. A recording nobody has seen fail is not a guard, and a missing record
must read as a fault, not as agreement.

**4. The boundary goes.** With production on Rust, `bridge/` has no production
caller: the handle, the anchor, the retained id, the mirror and the padding
members that made the mirror's order match. *Proof:* nothing outside the
oracle entries and their harnesses names them.

**5. The other implementation goes.** `crates/tjs/cpp/`, the `build.rs` C++
step and its zig dependency, `links = "tjs2"`, and the `tjs2_*` entries in
`lib.rs`. *Proof:* the crate builds with the C++ absent and the recorded
instruments stay green.

* **The Rust executor still runs against the bridge's global, not its own.**
  Giving it its own `GlobalObject` (so the Rust path creates no compiled
  retention at all) makes a member read on an ordinary `new Array()` fail:
  `typeof a.assign` raises a void raise where the engine answers `Object`,
  and `a.count = 3` fails too, while `typeof a.count` and index access are
  fine. Four six-line probes reproduce it (a method member read on a fresh
  array); `script_matrix` drops to 701/716 and the sweep to 2038/2078. Two
  attempts were disproved by measurement -- a second class registry, and
  handing the Rust executor the compiled global -- and the failure point was
  not reached by diagnostics on `run_block` or `EngineCore::member_read`,
  so the next attempt should instrument the member-read fallback in the
  executor instead. Parked because the tree must stay green: the cost of the
  current state is two compiled retentions on the Rust path, which are
  internal and unobservable, and which disappear with `bridge/`.

* **A class migrated to the Rust registry has no compiled-side shape.** That is
  deliberate: the adapter that gave it one was a C++ native class built from our
  table, which is the other implementation's shape rebuilt in Rust. The
  consequence while production still runs on the compiled executor is that such
  a class cannot be constructed there (`new WaveSoundBuffer.PhaseVocoder()`
  raises `Not a function or invalid method/property type`), so a test of a
  migrated class must run on the Rust executor. The gap closes when the
  executor flip lands, which needs the classes in the Rust registry first.

**What is lost, and must be said out loud:** the differential fuzzers
(`diff_fuzz`, `native_fuzz`, `object_fuzz`) generate new cases and need a live
answer per case, so after step 5 they are no longer differential -- they detect
a crash or a hang, not a divergence. The regression net after deletion is the
recorded corpus, which covers the cases someone wrote down. That is a real
reduction in what can be detected, and it is the price of the deletion, not a
detail to discover afterwards.

