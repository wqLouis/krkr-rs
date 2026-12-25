//! `Layer` image / pixel operations (group 1).
//!
//! Every method composes the L2 `engine_api::layer_ops` / `engine_api::raster`
//! primitives directly (the same ones `natives/image_function.rs` uses) — it
//! never calls into `ImageFunction`. The destination is always the layer's
//! own `MainImage`; the source is resolved from a script `Layer`/`Bitmap`
//! argument.
//!
//! Reference: `tTJSNI_BaseLayer` in `reference/cpp/core/visual/LayerIntf.cpp`
//! (`ColorRect` 4338, `CopyRect` 4574, `OperateRect` 5224, `DoBoxBlur` 5691,
//! `AdjustGamma` 5715, `ApplyGaussianBlur` 5749, `DoGrayScale` 5898,
//! `LRFlip` 5910, `UDFlip` 5925, ...).
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::Arc;

use crate::engine_api::layer_ops::{
    self, GammaAdjust, RectI, extract_region, restore_region_alpha, restore_region_rgb,
};
use crate::engine_api::{BitmapState, DecodedImageKey, DecodedImageMode, DestAlpha, Scene};
use api::blend::{BlendMode, DstBlend};
use api::geometry::PixelRegion;
use api::media::DecodedImage;
use tjs::Tjs2Engine;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::{Closure, Variant};

use super::super::bitmap::{
    COLOR_KEY_NONE, ImageLoadError, install_pending_image, load_cached_storage_image,
    resolve_province_image, start_pending_decode,
};
use super::super::common::scene_mut;
use super::super::common::{
    DEFAULT_FONT_FACE, DEFAULT_FONT_HEIGHT, actual_color_bytes, argb_to_rgba, bound,
    decode_pool_mut, rgba_to_pixel_word, scene_ref, swap_red_blue,
};
use super::LayerInst;
use super::util::{
    self, Argument, clip_dest_src, layer_clip, main_bitmap, normalize_rect,
    operation_mode_from_layer_type, opt_bool, opt_f64, opt_i64, resolve_source_bitmap,
    resolve_source_layer, scale_rect, with_two_bitmaps,
};
use crate::CompatCtx;
use crate::resource::{TextDrawParams, draw_text_into_bitmap, resource_state};

/// Operation modes (`tTVPBlendOperationMode`).
const OM_OPAQUE: i64 = 1;
const OM_ALPHA: i64 = 2;
const OM_AUTO: i64 = 128;
/// Draw faces (`tTVPDrawFace`, `reference/cpp/core/visual/LayerIntf.h:59-68`).
pub(super) const DF_ALPHA: i32 = 0;
pub(super) const DF_OPAQUE: i32 = 1;
pub(super) const DF_MASK: i32 = 2;
pub(super) const DF_PROVINCE: i32 = 3;
pub(super) const DF_ADD_ALPHA: i32 = 4;
/// `dfAuto` — the face is chosen automatically from the layer type
/// (`LayerIntf.h:67`).
const DF_AUTO: i32 = 128;

// ---------------------------------------------------------------------------
// Small geometry helpers
// ---------------------------------------------------------------------------

/// Clip a source rectangle to the source image's bounds, moving the
/// destination origin with it.
///
/// A rectangle that reaches past the source image contributes only the part
/// that is inside it; the destination moves with the part that is left, so
/// the pixels that are copied stay aligned with the source.
fn clip_source_to_image(
    dx: i32,
    dy: i32,
    src: RectI,
    width: u32,
    height: u32,
) -> Option<(i32, i32, RectI)> {
    let mut dx = dx;
    let mut dy = dy;
    let (mut left, mut top, mut right, mut bottom) = (src.0, src.1, src.2, src.3);
    if left < 0 {
        dx = dx.saturating_sub(left);
        left = 0;
    }
    if top < 0 {
        dy = dy.saturating_sub(top);
        top = 0;
    }
    let (Ok(image_right), Ok(image_bottom)) = (i32::try_from(width), i32::try_from(height)) else {
        return None;
    };
    right = right.min(image_right);
    bottom = bottom.min(image_bottom);
    if right <= left || bottom <= top {
        return None;
    }
    Some((dx, dy, (left, top, right, bottom)))
}

/// The destination bitmap + `HoldAlpha` flag of a layer, or `None` when its
/// MainImage has been deallocated (`Layer.hasImage = false`).
fn dest_info(scene: &mut Scene, id: u32, method: &str) -> Result<Option<(u32, bool)>, String> {
    // The layer's fields are copied out before the scene is borrowed again:
    // the resolve below needs the whole scene.
    let (bitmap, hold_alpha) = {
        let layer = scene
            .layer(id)
            .ok_or_else(|| format!("Layer.{method}: this layer no longer exists"))?;
        (layer.bitmap, layer.hold_alpha)
    };
    let Some(bitmap) = bitmap else {
        return Ok(None);
    };
    // The image may still be decoding: every operation on it waits, and an
    // image that resolved without its pixels is a typed error rather than an
    // empty buffer for the caller to index.
    main_bitmap(scene, id, method)?;
    Ok(Some((bitmap, hold_alpha)))
}

/// Mark a layer's image modified after a pixel write. The `imageModified`
/// flag is the signal scripts read to decide whether the layer must be
/// cleared before it is drawn again.
pub(super) fn mark_image_modified(scene: &mut Scene, id: u32) {
    if let Some(layer) = scene.layer_mut(id) {
        layer.image_modified = true;
    }
}

/// Borrow the destination and the source rectangle of an operation
/// simultaneously.
///
/// The source and the destination may be the same bitmap: the source's
/// rectangle is then snapshotted — the rectangle alone, not the whole image
/// — so the operation reads stable pixels without duplicating the bitmap.
/// The rectangle the operation reads is the one the scene hands back, which
/// is the rectangle in the snapshot's own coordinates.
fn with_source_rect<R>(
    scene: &mut Scene,
    dst_id: u32,
    src_id: u32,
    src_rect: RectI,
    f: impl FnOnce(&mut BitmapState, &BitmapState, RectI) -> R,
) -> Result<R, String> {
    // Both images may still be decoding: an operation reads their pixels.
    scene.resolve_bitmap(dst_id);
    scene.resolve_bitmap(src_id);
    let Some(dst) = scene.bitmap(dst_id) else {
        return Err(format!(
            "Layer: the destination bitmap {dst_id} does not exist"
        ));
    };
    let Some(src) = scene.bitmap(src_id) else {
        return Err(format!("Layer: the source bitmap {src_id} does not exist"));
    };
    util::bitmap_holds_pixels(dst, "destination")?;
    util::bitmap_holds_pixels(src, "source")?;
    scene
        .with_source_rect(dst_id, src_id, src_rect, f)
        .ok_or_else(|| format!("Layer: the destination bitmap {dst_id} does not exist"))
}

/// The layer's effective draw face — the port of the reference
/// `UpdateDrawFace` (`reference/cpp/core/visual/LayerIntf.cpp:1525-1620`):
/// when `face == dfAuto` the face is derived from the layer type, otherwise
/// the stored face is used verbatim.
pub(super) fn draw_face(scene: &Scene, id: u32) -> i32 {
    let Some(layer) = scene.layer(id) else {
        return DF_ALPHA;
    };
    if layer.face != DF_AUTO {
        return layer.face;
    }
    blend_face(layer.blend)
}

/// `UpdateDrawFace`'s type→face table for `Face == dfAuto`
/// (`LayerIntf.cpp:1529-1618`): every Photoshop `ltPs*` type resolves to
/// `dfAlpha`, `ltAddAlpha` resolves to `dfAddAlpha`, and the remaining types
/// (`ltOpaque` and the non-Photoshop additive/subtractive/multiplicative/
/// screen/dodge/darken/lighten blends) resolve to `dfOpaque`.
const fn blend_face(blend: BlendMode) -> i32 {
    match blend {
        BlendMode::Replace => DF_OPAQUE,
        BlendMode::SourceOver
        | BlendMode::PsNormal
        | BlendMode::PsAdditive
        | BlendMode::PsSubtractive
        | BlendMode::PsMultiplicative
        | BlendMode::PsScreen => DF_ALPHA,
        BlendMode::Additive => DF_OPAQUE,
        BlendMode::Subtractive => DF_OPAQUE,
        BlendMode::Multiply => DF_OPAQUE,
        BlendMode::Screen => DF_OPAQUE,
        BlendMode::AddAlpha => DF_ADD_ALPHA,
        BlendMode::DestinationDependent(
            DstBlend::ColorDodge | DstBlend::Darken | DstBlend::Lighten,
        ) => DF_OPAQUE,
        BlendMode::DestinationDependent(
            DstBlend::ColorDodge5
            | DstBlend::ColorBurn
            | DstBlend::Difference
            | DstBlend::Difference5
            | DstBlend::Exclusion
            | DstBlend::Overlay
            | DstBlend::HardLight
            | DstBlend::SoftLight
            | DstBlend::PsColorDodge
            | DstBlend::PsDarken
            | DstBlend::PsLighten,
        ) => DF_ALPHA,
    }
}

/// `GetBltMethodFromOperationModeAndDrawFace`
/// (`reference/cpp/core/visual/LayerIntf.cpp:4118-4271`): the face-sensitive
/// modes `omAlpha` / `omAddAlpha` / `omOpaque` only know the `dfAlpha`,
/// `dfAddAlpha` and `dfOpaque` faces — any other destination face makes the
/// reference raise `TVPNotDrawableFaceType`. The face-independent modes
/// (additive, subtractive, … , every `omPs*`) accept any face.
fn check_operate_face(mode: i64, face: i32, method: &str) -> Result<(), String> {
    if FACE_SENSITIVE_MODES.contains(&mode) && !matches!(face, DF_ALPHA | DF_OPAQUE | DF_ADD_ALPHA)
    {
        return Err(unsupported_face(method));
    }
    Ok(())
}

/// The operation modes whose blend method the draw face selects: the
/// `omAlpha`, `omAddAlpha` and `omOpaque` modes. Every other mode blends
/// the same way whatever the face is.
const FACE_SENSITIVE_MODES: [i64; 3] = [OM_ALPHA, OM_OPAQUE, super::blend::LT_ADD_ALPHA];

/// The destination's stored alpha handling a draw face names.
///
/// `dfAddAlpha` is the face of a layer that stores an additive (premultiplied)
/// alpha, `dfOpaque` the face that ignores its alpha, and every other face
/// stores a straight alpha.
const fn face_dst_alpha(face: i32) -> DestAlpha {
    match face {
        DF_ADD_ALPHA => DestAlpha::Additive,
        DF_OPAQUE => DestAlpha::Opaque,
        _ => DestAlpha::Straight,
    }
}

/// The blend one (operation mode, draw face) pair selects, and what the pass
/// takes from the layer.
///
/// The pair names a blend method. The engine carries the operation mode whose
/// kernel applies, the destination's stored alpha handling selects the
/// method's "on an additive alpha" spelling where it has one, and the two
/// flags say what the layer contributes: whether the source is read as an
/// opaque image and whether the pass holds the destination's alpha.
#[derive(Clone, Copy)]
struct FaceBlend {
    /// The engine's operation mode the method runs as.
    mode: i64,
    /// Whether the source is read as an opaque image.
    treat_as_opaque: bool,
    /// Whether the pass holds the destination's alpha.
    hold_alpha: bool,
    /// The destination's stored alpha handling the method runs against.
    dst_alpha: DestAlpha,
}

impl FaceBlend {
    /// A method that blends `mode` against the destination's stored alpha.
    ///
    /// `hold_alpha` is the destination layer's hold-alpha flag and
    /// `treat_as_opaque` marks a source that is read as an opaque image; the
    /// engine picks the spelling of the method from the three.
    const fn new(
        mode: i64,
        dst_alpha: DestAlpha,
        hold_alpha: bool,
        treat_as_opaque: bool,
    ) -> FaceBlend {
        FaceBlend {
            mode,
            treat_as_opaque,
            hold_alpha,
            dst_alpha,
        }
    }
}

/// The blend one (operation mode, draw face) pair selects.
///
/// `check_operate_face` has already rejected every face these modes do not
/// know, so each arm below names an existing method for the pair. A pair whose
/// method has no implementation yields `None`: the pass leaves the
/// destination untouched.
fn face_blend(mode: i64, face: i32, layer_hold_alpha: bool) -> Option<FaceBlend> {
    let dst_alpha = face_dst_alpha(face);
    match mode {
        // `omAlpha`: the source's alpha against the destination's. The
        // destination's stored alpha handling selects the method: the alpha
        // face reads the destination's alpha, the opaque face does not, and
        // the additive-alpha face premultiplies the source first.
        OM_ALPHA => Some(FaceBlend::new(OM_ALPHA, dst_alpha, layer_hold_alpha, false)),
        // `omAddAlpha`: the additive-alpha blend.
        super::blend::LT_ADD_ALPHA => match face {
            // `bmAddAlphaOnAlpha` is the one method that is not implemented:
            // the operation leaves the destination untouched.
            DF_ALPHA => None,
            // `bmAddAlpha` and `bmAddAlphaOnAddAlpha`.
            _ => Some(FaceBlend::new(
                super::blend::LT_ADD_ALPHA,
                dst_alpha,
                layer_hold_alpha,
                false,
            )),
        },
        // `omOpaque`: the copy of the source. The opaque face copies the
        // source's own alpha; the other faces read the source as an opaque
        // image.
        OM_OPAQUE => Some(FaceBlend::new(
            OM_OPAQUE,
            dst_alpha,
            layer_hold_alpha,
            face != DF_OPAQUE,
        )),
        // Every other mode is face-independent: one method whatever the face,
        // and the destination's alpha handling is all it takes.
        _ => Some(FaceBlend::new(mode, dst_alpha, layer_hold_alpha, false)),
    }
}

/// The blend a blit method runs on a draw face.
///
/// The four blends are the plain copy, the copy of an opaque source, the
/// colour mix and the alpha-correct source-over.
#[derive(Clone, Copy)]
enum Blit {
    /// The plain copy: the source's colour and alpha replace the
    /// destination's.
    Copy,
    /// The copy of an opaque source: the source is read as an opaque image,
    /// so the source's colour replaces the destination's and the
    /// destination's alpha becomes opaque.
    CopyOnAlpha,
    /// The colour mix: the source's alpha mixes the colours and the
    /// destination's alpha is held.
    Alpha,
    /// The alpha-correct source-over: the destination's alpha takes part in
    /// the mix.
    AlphaOnAlpha,
}

impl Blit {
    /// The engine's operation mode the blend runs as.
    ///
    /// The alpha and the alpha-on-alpha blends share the alpha operation
    /// mode: the destination's stored alpha handling selects the method.
    fn mode(self) -> i64 {
        match self {
            Blit::Copy | Blit::CopyOnAlpha => OM_OPAQUE,
            Blit::Alpha | Blit::AlphaOnAlpha => OM_ALPHA,
        }
    }

    /// Whether the blend reads the source as an opaque image.
    fn reads_source_as_opaque(self) -> bool {
        matches!(self, Blit::CopyOnAlpha)
    }
}

/// The blit families: the methods that name their blend per draw face.
#[derive(Clone, Copy)]
enum BlitFamily {
    /// The pile methods: the source is mixed into the destination.
    Pile,
    /// The blend methods: the source is copied into the destination.
    Blend,
    /// The copy methods: the source is copied as it is.
    Copy,
}

/// The blend a family runs on a draw face, and the hold argument it passes.
///
/// The pile mixes the source into the destination: with the source's alpha
/// on an alpha face, and with the colour mix on an opaque face. The blend
/// copies the source: as an opaque image on an alpha face, and with its own
/// alpha on an opaque face. The copy copies the source as it is.
///
/// The copy blends take the layer's hold argument; the alpha blends ignore
/// it. The copy methods pass the hold argument on the opaque face alone —
/// the alpha faces copy the source's own alpha.
fn family_blit(family: BlitFamily, face: i32, layer_hold_alpha: bool) -> FaceBlit {
    let dst_alpha = face_dst_alpha(face);
    match family {
        BlitFamily::Pile => FaceBlit {
            blend: if face == DF_OPAQUE {
                Blit::Alpha
            } else {
                Blit::AlphaOnAlpha
            },
            hold: false,
            dst_alpha,
        },
        BlitFamily::Blend => FaceBlit {
            blend: if face == DF_OPAQUE {
                Blit::Copy
            } else {
                Blit::CopyOnAlpha
            },
            hold: layer_hold_alpha,
            dst_alpha,
        },
        BlitFamily::Copy => FaceBlit {
            blend: Blit::Copy,
            hold: face == DF_OPAQUE && layer_hold_alpha,
            dst_alpha,
        },
    }
}

/// The blend a family runs on a draw face, and the hold argument it passes.
#[derive(Clone, Copy)]
struct FaceBlit {
    /// The blend the family runs.
    blend: Blit,
    /// Whether the family passes the layer's hold argument to the blend.
    hold: bool,
    /// The destination's stored alpha handling the blend runs against.
    dst_alpha: DestAlpha,
}

/// Whether the operation mode is one the engine accepts.
///
/// The `tTVPBlendOperationMode` enum names the modes it accepts: the
/// Photoshop modes (13 to 28), the plain modes (1 to 5 and 8 to 12) and the
/// automatic mode (128). Every other number is rejected; the layer-effect
/// and layer-filter types (6 and 7) are not operation modes.
fn is_operation_mode(mode: i64) -> bool {
    matches!(mode, 1..=5 | 8..=28)
}

/// The raise an operation carries when the mode and the face name no blend
/// method.
///
/// A mode the layer does not know and a face the mode does not know raise the
/// same text, which names the member and keeps the established spelling.
fn unsupported_face(method: &str) -> String {
    format!("Not drawble face type {method}")
}

/// Resolve an `omAuto` operation mode against the source layer's blend.
fn resolve_mode(mode: i64, src_type: Option<BlendMode>, method: &str) -> Result<i64, String> {
    let mode = if mode != OM_AUTO {
        mode
    } else {
        match src_type {
            Some(blend) => operation_mode_from_layer_type(blend),
            None => {
                // A Bitmap source has no layer blend; the reference keeps `omAlpha`.
                OM_ALPHA
            }
        }
    };
    if !is_operation_mode(mode) {
        return Err(unsupported_face(method));
    }
    Ok(mode)
}

/// Build the three destination corners for the `affine`/points argument
/// convention shared by `affineCopy`/`affinePile`/`affineBlend`/
/// `operateAffine`.
fn affine_points(
    affine: bool,
    coords: &[Variant],
    src_rect: RectI,
) -> ((f64, f64), (f64, f64), (f64, f64)) {
    let c = [
        coords[0].as_real(),
        coords[1].as_real(),
        coords[2].as_real(),
        coords[3].as_real(),
        coords[4].as_real(),
        coords[5].as_real(),
    ];
    if affine {
        let [a, b, cc, d, tx, ty] = c;
        let width = f64::from(src_rect.2 - src_rect.0);
        let height = f64::from(src_rect.3 - src_rect.1);
        let map = |x: f64, y: f64| (a * x + cc * y + tx, b * x + d * y + ty);
        (
            map(-0.5, -0.5),
            map(width - 0.5, -0.5),
            map(-0.5, height - 0.5),
        )
    } else {
        ((c[0], c[1]), (c[2], c[3]), (c[4], c[5]))
    }
}

struct AffineRun<'a> {
    scene: &'a mut Scene,
    dst_id: u32,
    src_id: u32,
    corners: [(f64, f64); 3],
    src_rect: RectI,
    stretch_type: i64,
    mode: i64,
    opa: u8,
    hold_alpha: bool,
    treat_as_opaque: bool,
    dst_alpha: DestAlpha,
    clear: bool,
    neutral: [u8; 4],
    clip: RectI,
    pixel_center: bool,
}

/// Run an affine operation clipped to `clip`, emulating `HoldAlpha`.
fn affine_run(run: AffineRun<'_>) -> Result<(), String> {
    let AffineRun {
        scene,
        dst_id,
        src_id,
        corners: [p0, p1, p2],
        src_rect,
        stretch_type,
        mode,
        opa,
        hold_alpha,
        treat_as_opaque,
        dst_alpha,
        clear,
        neutral,
        clip,
        pixel_center,
    } = run;
    with_two_bitmaps(scene, dst_id, src_id, |dst, src| -> Result<(), String> {
        // The two entries differ in the corner convention alone.
        let affine = layer_ops::AffineBlit {
            corners: [p0, p1, p2],
            stretch_type,
            clear,
            clear_color: neutral,
        };
        let source = layer_ops::BlitSource {
            bitmap: src,
            rect: src_rect,
        };
        let options = layer_ops::BlitOptions {
            mode,
            opa,
            treat_as_opaque,
            hold_alpha,
            source_over: false,
        };
        if pixel_center {
            layer_ops::affine_blit_clipped_pixel_center_on(
                dst_alpha, dst, affine, source, options, clip,
            );
        } else {
            layer_ops::affine_blit_clipped_on(dst_alpha, dst, affine, source, options, clip);
        }
        Ok(())
    })??;
    Ok(())
}

// ---------------------------------------------------------------------------
// `operateRect` / `operateStretch` / `operateAffine`
// ---------------------------------------------------------------------------

/// `operateRect(dx, dy, src, sx, sy, sw, sh [, mode [, opa]])`.
pub(super) fn operate_rect(
    engine: *mut c_void,
    payload: &LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 7 {
        return Err(super::engine_error(
            "Layer.operateRect requires 7 arguments",
        ));
    }
    let id = super::layer_id(payload, "operateRect")?;
    let (host, ctx) = super::bound(engine).map_err(super::engine_error)?;
    let result: Result<(), String> = (|| {
        let dx = a[0].as_integer() as i32;
        let dy = a[1].as_integer() as i32;
        let (src_id, src_type) =
            resolve_source_bitmap(&ctx, host.engine(), &a[2], "operateRect", false)?;
        let sx = a[3].as_integer() as i32;
        let sy = a[4].as_integer() as i32;
        let sw = a[5].as_integer() as i32;
        let sh = a[6].as_integer() as i32;
        let mode = resolve_mode(opt_i64(a, 7, OM_AUTO), src_type, "operateRect")?;
        let opa = opt_i64(a, 8, 255).clamp(0, 255) as u8;
        let scene = scene_mut(&ctx)?;
        let Some((dst, layer_hold_alpha)) = dest_info(scene, id, "operateRect")? else {
            return Ok(());
        };
        let face = draw_face(scene, id);
        let clip = layer_clip(scene, id);
        let src_rect = (sx, sy, sx.saturating_add(sw), sy.saturating_add(sh));
        let Some((dx, dy, src_rect)) = clip_dest_src(dx, dy, src_rect, clip) else {
            return Ok(());
        };
        // Reference order: clip first (`LayerIntf.cpp:5232-5234`), then the
        // mode/face validation (`LayerIntf.cpp:5235-5242`).
        check_operate_face(mode, face, "operateRect")?;
        let Some(blit) = face_blend(mode, face, layer_hold_alpha) else {
            return Ok(());
        };
        // A zero opacity draws nothing.
        if opa == 0 {
            return Ok(());
        }
        with_source_rect(scene, dst, src_id, src_rect, |d, s, rect| {
            layer_ops::operate_rect_on(
                blit.dst_alpha,
                d,
                dx,
                dy,
                layer_ops::BlitSource { bitmap: s, rect },
                layer_ops::BlitOptions {
                    mode: blit.mode,
                    opa,
                    hold_alpha: blit.hold_alpha,
                    treat_as_opaque: blit.treat_as_opaque,
                    source_over: false,
                },
            );
        })?;
        mark_image_modified(scene, id);
        Ok(())
    })();
    result.map_err(super::engine_error)?;
    Ok(Variant::Void)
}

/// `operateStretch(dx, dy, dw, dh, src, sx, sy, sw, sh [, mode [, opa
/// [, type]]])`.
pub(super) fn operate_stretch(
    engine: *mut c_void,
    payload: &LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 9 {
        return Err(super::engine_error(
            "Layer.operateStretch requires 9 arguments",
        ));
    }
    let id = super::layer_id(payload, "operateStretch")?;
    let (host, ctx) = super::bound(engine).map_err(super::engine_error)?;
    let result: Result<(), String> = (|| {
        let dx = a[0].as_integer() as i32;
        let dy = a[1].as_integer() as i32;
        let dw = a[2].as_integer() as i32;
        let dh = a[3].as_integer() as i32;
        let (src_id, src_type) =
            resolve_source_bitmap(&ctx, host.engine(), &a[4], "operateStretch", false)?;
        let sx = a[5].as_integer() as i32;
        let sy = a[6].as_integer() as i32;
        let sw = a[7].as_integer() as i32;
        let sh = a[8].as_integer() as i32;
        let mode = resolve_mode(opt_i64(a, 9, OM_AUTO), src_type, "operateStretch")?;
        let opa = opt_i64(a, 10, 255).clamp(0, 255) as u8;
        let stretch_type = opt_i64(a, 11, 0);
        let scene = scene_mut(&ctx)?;
        let Some((dst, layer_hold_alpha)) = dest_info(scene, id, "operateStretch")? else {
            return Ok(());
        };
        let face = draw_face(scene, id);
        let clip = layer_clip(scene, id);
        let dst_rect = normalize_rect((dx, dy, dx.saturating_add(dw), dy.saturating_add(dh)));
        let Some(dest) = layer_ops::intersect_rect(dst_rect, clip) else {
            return Ok(());
        };
        // Reference order: clip first (`LayerIntf.cpp:5387-5390`), then the
        // mode/face validation (`LayerIntf.cpp:5392-5399`).
        check_operate_face(mode, face, "operateStretch")?;
        let Some(blit) = face_blend(mode, face, layer_hold_alpha) else {
            return Ok(());
        };
        let src_rect = (sx, sy, sx.saturating_add(sw), sy.saturating_add(sh));
        let src_trimmed = scale_rect(src_rect, dst_rect, dest);
        // The stretch resamples the source rectangle onto the destination, and
        // its sampler clamps to the source's own bounds: the rectangle is
        // read from the whole image, not from a snapshot of the rectangle.
        with_two_bitmaps(scene, dst, src_id, |d, s| {
            layer_ops::stretch_blit_on(
                blit.dst_alpha,
                d,
                dest,
                layer_ops::BlitSource {
                    bitmap: s,
                    rect: src_trimmed,
                },
                stretch_type,
                layer_ops::BlitOptions {
                    mode: blit.mode,
                    opa,
                    hold_alpha: blit.hold_alpha,
                    treat_as_opaque: blit.treat_as_opaque,
                    source_over: false,
                },
            );
        })?;
        mark_image_modified(scene, id);
        Ok(())
    })();
    result.map_err(super::engine_error)?;
    Ok(Variant::Void)
}

/// Shared body of the four affine methods.
fn affine_op(
    a: &[Variant],
    id: u32,
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    method: &str,
    kind: AffineKind,
) -> Result<(), String> {
    if a.len() < 12 {
        return Err(format!("Layer.{method} requires 12 arguments"));
    }
    // Reference source classes: `affineCopy`/`operateAffine` accept Layer or
    // Bitmap (`LayerIntf.cpp:9227-9251`, `9423-9447`), `affinePile` and
    // `affineBlend` only a Layer (`LayerIntf.cpp:9299-9316`, `9361-9378`).
    let (src_id, src_type) = resolve_source_bitmap(
        ctx,
        host,
        &a[0],
        method,
        matches!(kind, AffineKind::Pile | AffineKind::Blend),
    )?;
    let sx = a[1].as_integer() as i32;
    let sy = a[2].as_integer() as i32;
    let sw = a[3].as_integer() as i32;
    let sh = a[4].as_integer() as i32;
    let affine = a[5].as_flag();
    let src_rect = (sx, sy, sx.saturating_add(sw), sy.saturating_add(sh));
    let coords = &a[6..12];
    let (p0, p1, p2) = affine_points(affine, coords, src_rect);
    let (mode, opa, stretch_type, clear) = match kind {
        AffineKind::Copy => {
            let stretch_type = opt_i64(a, 12, 0);
            let clear = opt_bool(a, 13, false);
            (OM_OPAQUE, 255, stretch_type, clear)
        }
        AffineKind::Pile => {
            let opa = opt_i64(a, 12, 255).clamp(0, 255) as u8;
            let stretch_type = opt_i64(a, 13, 0);
            (OM_ALPHA, opa, stretch_type, false)
        }
        AffineKind::Blend => {
            let opa = opt_i64(a, 12, 255).clamp(0, 255) as u8;
            let stretch_type = opt_i64(a, 13, 0);
            (OM_ALPHA, opa, stretch_type, false)
        }
        AffineKind::Operate => {
            let mode = resolve_mode(opt_i64(a, 12, OM_AUTO), src_type, method)?;
            let opa = opt_i64(a, 13, 255).clamp(0, 255) as u8;
            let stretch_type = opt_i64(a, 14, 0);
            (mode, opa, stretch_type, false)
        }
    };
    let scene = scene_mut(ctx)?;
    let Some((dst, layer_hold_alpha)) = dest_info(scene, id, method)? else {
        return Ok(());
    };
    // Reference face gates: `AffineCopy` requires `dfAlpha`/`dfAddAlpha`/
    // `dfOpaque` (`LayerIntf.cpp:4733-4786`), `AffinePile`/`AffineBlend`
    // require `dfAlpha`/`dfOpaque` (`LayerIntf.cpp:5427-5431`),
    // `OperateAffine` validates the mode/face pair
    // (`LayerIntf.cpp:5626-5638`).
    let face = draw_face(scene, id);
    match kind {
        AffineKind::Copy => {
            if !matches!(face, DF_ALPHA | DF_ADD_ALPHA | DF_OPAQUE) {
                return Err(format!("Layer.{method}: unsupported draw face {face}"));
            }
        }
        AffineKind::Pile | AffineKind::Blend => {
            if !matches!(face, DF_ALPHA | DF_OPAQUE) {
                return Err(format!("Layer.{method}: unsupported draw face {face}"));
            }
        }
        AffineKind::Operate => {
            check_operate_face(mode, face, method)?;
        }
    }
    let clip = layer_clip(scene, id);
    let neutral_color = {
        let color = scene.layer(id).map_or(0, |l| l.neutral_color);
        argb_to_rgba(color)
    };
    // The blend an affine method runs is named by the method and the draw
    // face. The affine methods do not share the operation-mode table the
    // layer's draw path uses; each of them names its own blend method for
    // each face.
    let blit = match kind {
        AffineKind::Copy => {
            let blit = family_blit(BlitFamily::Copy, face, layer_hold_alpha);
            Some(FaceBlend {
                mode: blit.blend.mode(),
                treat_as_opaque: blit.blend.reads_source_as_opaque(),
                hold_alpha: blit.hold,
                dst_alpha: blit.dst_alpha,
            })
        }
        AffineKind::Pile => {
            let blit = family_blit(BlitFamily::Pile, face, layer_hold_alpha);
            Some(FaceBlend {
                mode: blit.blend.mode(),
                treat_as_opaque: blit.blend.reads_source_as_opaque(),
                hold_alpha: blit.hold,
                dst_alpha: blit.dst_alpha,
            })
        }
        AffineKind::Blend => {
            let blit = family_blit(BlitFamily::Blend, face, layer_hold_alpha);
            Some(FaceBlend {
                mode: blit.blend.mode(),
                treat_as_opaque: blit.blend.reads_source_as_opaque(),
                hold_alpha: blit.hold,
                dst_alpha: blit.dst_alpha,
            })
        }
        AffineKind::Operate => face_blend(mode, face, layer_hold_alpha),
    };
    let Some(blit) = blit else {
        return Ok(());
    };
    let pixel_center = affine || p0.0.fract() != 0.0 || p0.1.fract() != 0.0;
    affine_run(AffineRun {
        scene,
        dst_id: dst,
        src_id,
        corners: [p0, p1, p2],
        src_rect,
        stretch_type,
        mode: blit.mode,
        opa,
        hold_alpha: blit.hold_alpha,
        treat_as_opaque: blit.treat_as_opaque,
        dst_alpha: blit.dst_alpha,
        clear,
        neutral: neutral_color,
        clip,
        pixel_center,
    })?;
    mark_image_modified(scene, id);
    Ok(())
}

#[derive(Clone, Copy)]
enum AffineKind {
    Copy,
    Pile,
    Blend,
    Operate,
}

macro_rules! affine_method {
    ($name:ident, $method:literal, $kind:expr) => {
        pub(super) fn $name(
            engine: *mut c_void,
            payload: &LayerInst,
            a: &[Variant],
        ) -> Result<Variant, ObjectError> {
            let id = super::layer_id(payload, $method)?;
            let (host, ctx) = super::bound(engine).map_err(super::engine_error)?;
            affine_op(a, id, &ctx, host.engine(), $method, $kind).map_err(super::engine_error)?;
            Ok(Variant::Void)
        }
    };
}

affine_method!(layer_affine_copy, "affineCopy", AffineKind::Copy);
affine_method!(layer_affine_pile, "affinePile", AffineKind::Pile);
affine_method!(layer_affine_blend, "affineBlend", AffineKind::Blend);
affine_method!(layer_operate_affine, "operateAffine", AffineKind::Operate);

// ---------------------------------------------------------------------------
// `stretchCopy` / `stretchPile` / `stretchBlend`
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum StretchKind {
    Copy,
    Pile,
    Blend,
}

fn stretch_op(
    a: &[Variant],
    id: u32,
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    method: &str,
    kind: StretchKind,
) -> Result<(), String> {
    // Reference source classes: `stretchCopy` accepts Layer or Bitmap
    // (`LayerIntf.cpp:9002-9027`), `stretchPile`/`stretchBlend` only a Layer
    // (`LayerIntf.cpp:9057-9070`, `9104-9117`).
    let (src_id, _src_type) = resolve_source_bitmap(
        ctx,
        host,
        &a[4],
        method,
        matches!(kind, StretchKind::Pile | StretchKind::Blend),
    )?;
    let dx = a[0].as_integer() as i32;
    let dy = a[1].as_integer() as i32;
    let dw = a[2].as_integer() as i32;
    let dh = a[3].as_integer() as i32;
    let sx = a[5].as_integer() as i32;
    let sy = a[6].as_integer() as i32;
    let sw = a[7].as_integer() as i32;
    let sh = a[8].as_integer() as i32;
    let scene = scene_mut(ctx)?;
    let Some((dst, layer_hold_alpha)) = dest_info(scene, id, method)? else {
        return Ok(());
    };
    let face = draw_face(scene, id);
    // Reference face gates: `StretchPile`/`StretchBlend` require
    // `dfAlpha`/`dfOpaque` *before* clipping (`LayerIntf.cpp:5264-5281`,
    // `5319-5336`); `StretchCopy` validates after the clip intersection
    // (`LayerIntf.cpp:4677-4710`) and lands in its own arm below.
    if matches!(kind, StretchKind::Pile | StretchKind::Blend)
        && !matches!(face, DF_ALPHA | DF_OPAQUE)
    {
        return Err(format!("Layer.{method}: unsupported draw face {face}"));
    }
    let clip = layer_clip(scene, id);
    let dst_rect = normalize_rect((dx, dy, dx.saturating_add(dw), dy.saturating_add(dh)));
    let Some(dest) = layer_ops::intersect_rect(dst_rect, clip) else {
        return Ok(());
    };
    let src_rect = (sx, sy, sx.saturating_add(sw), sy.saturating_add(sh));
    let src_trimmed = scale_rect(src_rect, dst_rect, dest);
    match kind {
        StretchKind::Copy => {
            // `StretchCopy` throws `TVPNotDrawableFaceType` for every face
            // outside `dfAlpha`/`dfAddAlpha`/`dfOpaque`
            // (`LayerIntf.cpp:4683-4710`).
            if !matches!(face, DF_ALPHA | DF_ADD_ALPHA | DF_OPAQUE) {
                return Err(format!("Layer.{method}: unsupported draw face {face}"));
            }
            let stretch_type = opt_i64(a, 9, 0);
            let plane = if face == DF_OPAQUE && layer_hold_alpha {
                layer_ops::COPY_MAIN
            } else {
                layer_ops::COPY_MAIN | layer_ops::COPY_MASK
            };
            with_two_bitmaps(scene, dst, src_id, |d, s| {
                layer_ops::stretch_blit_plane(d, dest, s, src_trimmed, stretch_type, plane);
            })?;
        }
        StretchKind::Pile | StretchKind::Blend => {
            let opa = opt_i64(a, 9, 255).clamp(0, 255) as u8;
            let stretch_type = opt_i64(a, 10, 0);
            let family = if matches!(kind, StretchKind::Blend) {
                BlitFamily::Blend
            } else {
                BlitFamily::Pile
            };
            let blit = family_blit(family, face, layer_hold_alpha);
            // The stretch resamples the source rectangle onto the
            // destination, and its sampler clamps to the source's own
            // bounds: the rectangle is read from the whole image, not from a
            // snapshot of the rectangle.
            with_two_bitmaps(scene, dst, src_id, |d, s| {
                layer_ops::stretch_blit_on(
                    blit.dst_alpha,
                    d,
                    dest,
                    layer_ops::BlitSource {
                        bitmap: s,
                        rect: src_trimmed,
                    },
                    stretch_type,
                    layer_ops::BlitOptions {
                        mode: blit.blend.mode(),
                        opa,
                        hold_alpha: blit.hold,
                        treat_as_opaque: blit.blend.reads_source_as_opaque(),
                        source_over: false,
                    },
                );
            })?;
        }
    }
    mark_image_modified(scene, id);
    Ok(())
}

macro_rules! stretch_method {
    ($name:ident, $method:literal, $kind:expr) => {
        pub(super) fn $name(
            engine: *mut c_void,
            payload: &LayerInst,
            a: &[Variant],
        ) -> Result<Variant, ObjectError> {
            if a.len() < 9 {
                return Err(super::engine_error(concat!(
                    "Layer.",
                    $method,
                    " requires 9 arguments"
                )));
            }
            let id = super::layer_id(payload, $method)?;
            let (host, ctx) = super::bound(engine).map_err(super::engine_error)?;
            stretch_op(a, id, &ctx, host.engine(), $method, $kind).map_err(super::engine_error)?;
            Ok(Variant::Void)
        }
    };
}

stretch_method!(layer_stretch_copy, "stretchCopy", StretchKind::Copy);
stretch_method!(layer_stretch_pile, "stretchPile", StretchKind::Pile);
stretch_method!(layer_stretch_blend, "stretchBlend", StretchKind::Blend);

// ---------------------------------------------------------------------------
// `copyRect` / `pileRect` / `blendRect` / `piledCopy` / `copy9Patch`
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum RectKind {
    Copy,
    Pile,
    Blend,
    PiledCopy,
}

fn rect_op(
    a: &[Variant],
    id: u32,
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    method: &str,
    kind: RectKind,
) -> Result<(), String> {
    // Reference source classes: `copyRect` accepts Layer or Bitmap
    // (`LayerIntf.cpp:8779-8811`); `pileRect`, `blendRect` and `piledCopy`
    // only a Layer (`LayerIntf.cpp:8752-8767`, `8822-8840`, `8858-8876`).
    let (src_id, _src_type) = resolve_source_bitmap(
        ctx,
        host,
        &a[2],
        method,
        matches!(kind, RectKind::Pile | RectKind::Blend | RectKind::PiledCopy),
    )?;
    // `piledCopy` reads the source layer's composited subtree, so it also
    // needs the layer id. Resolve it before the mutable scene borrow.
    let piled_src_layer = if matches!(kind, RectKind::PiledCopy) {
        Some(resolve_source_layer(ctx, host, &a[2], method)?)
    } else {
        None
    };
    let dx = a[0].as_integer() as i32;
    let dy = a[1].as_integer() as i32;
    let sx = a[3].as_integer() as i32;
    let sy = a[4].as_integer() as i32;
    let sw = a[5].as_integer() as i32;
    let sh = a[6].as_integer() as i32;
    let scene = scene_mut(ctx)?;
    let Some((dst, hold_alpha)) = dest_info(scene, id, method)? else {
        return Ok(());
    };
    let face = draw_face(scene, id);
    let clip = layer_clip(scene, id);
    let src_rect = (sx, sy, sx.saturating_add(sw), sy.saturating_add(sh));
    let opa = opt_i64(a, 7, 255).clamp(0, 255) as u8;
    match kind {
        RectKind::PiledCopy => {
            // Copy the source layer's own MainImage composited with its
            // visible children, not its bare MainImage. A layer with no own
            // image is already rejected by the resolution above.
            let src_layer = piled_src_layer
                .ok_or_else(|| format!("Layer.{method}: the source must be a Layer object"))?;
            let content = layer_ops::render_layer_subtree(scene, src_layer)
                .ok_or_else(|| format!("Layer.{method}: cannot compose the source layer"))?;
            with_two_bitmaps(scene, dst, content, |d, s| {
                layer_ops::blit_plane(
                    d,
                    dx,
                    dy,
                    s,
                    src_rect,
                    clip,
                    layer_ops::COPY_MAIN | layer_ops::COPY_MASK,
                );
            })?;
        }
        RectKind::Copy => match face {
            DF_ALPHA | DF_ADD_ALPHA => {
                with_two_bitmaps(scene, dst, src_id, |d, s| {
                    layer_ops::blit_plane(
                        d,
                        dx,
                        dy,
                        s,
                        src_rect,
                        clip,
                        layer_ops::COPY_MAIN | layer_ops::COPY_MASK,
                    );
                })?;
            }
            DF_OPAQUE => {
                let plane = if hold_alpha {
                    layer_ops::COPY_MAIN
                } else {
                    layer_ops::COPY_MAIN | layer_ops::COPY_MASK
                };
                with_two_bitmaps(scene, dst, src_id, |d, s| {
                    layer_ops::blit_plane(d, dx, dy, s, src_rect, clip, plane);
                })?;
            }
            DF_MASK => {
                with_two_bitmaps(scene, dst, src_id, |d, s| {
                    layer_ops::blit_plane(d, dx, dy, s, src_rect, clip, layer_ops::COPY_MASK);
                })?;
            }
            DF_PROVINCE => {
                clear_province_region(scene, id, (dx, dy, sx, sy, sw, sh));
            }
            // Reference `CopyRect` has no `default:` case — any other face
            // (including a resolved-away `dfAuto`) falls through silently
            // (`reference/cpp/core/visual/LayerIntf.cpp:4574-4657`).
            _ => {}
        },
        RectKind::Pile | RectKind::Blend => {
            if face != DF_ALPHA && face != DF_OPAQUE {
                return Err(format!("Layer.{method}: unsupported draw face {face}"));
            }
            let family = if matches!(kind, RectKind::Pile) {
                BlitFamily::Pile
            } else {
                BlitFamily::Blend
            };
            let blit = family_blit(family, face, hold_alpha);
            // A zero opacity draws nothing.
            if opa == 0 {
                return Ok(());
            }
            // The destination rectangle is clipped to the layer's clip
            // rectangle before the source rectangle is read.
            let Some((dx, dy, src_rect)) = clip_dest_src(dx, dy, src_rect, clip) else {
                return Ok(());
            };
            // The source rectangle is clipped to the source image's own
            // bounds: the pixels the source does not hold are the
            // transparent miss value, the way a source pixel outside the
            // source bitmap reads.
            let (src_width, src_height) = scene
                .bitmap(src_id)
                .map_or((0, 0), |bitmap| (bitmap.width, bitmap.height));
            let clipped = clip_source_to_image(dx, dy, src_rect, src_width, src_height);
            let source_rect = clipped.map_or(src_rect, |(_, _, rect)| rect);
            with_source_rect(scene, dst, src_id, source_rect, |d, s, rect| {
                let Some((dx, dy, _)) = clipped else {
                    return;
                };
                layer_ops::operate_rect_on(
                    blit.dst_alpha,
                    d,
                    dx,
                    dy,
                    layer_ops::BlitSource { bitmap: s, rect },
                    layer_ops::BlitOptions {
                        mode: blit.blend.mode(),
                        opa,
                        hold_alpha: blit.hold,
                        treat_as_opaque: blit.blend.reads_source_as_opaque(),
                        source_over: false,
                    },
                );
            })?;
        }
    }
    mark_image_modified(scene, id);
    Ok(())
}

/// Zero the province plane over the destination region (`copyRect` on the
/// `dfProvince` face with no province source).
fn clear_province_region(scene: &mut Scene, id: u32, args: (i32, i32, i32, i32, i32, i32)) {
    let (dx, dy, _sx, _sy, sw, sh) = args;
    let clip = scene
        .layer(id)
        .map_or(crate::engine_api::layer_ops::clip_rect(None), |l| {
            crate::engine_api::layer_ops::clip_rect(l.clip)
        });
    let Some((dx, dy, src_rect)) = clip_dest_src(dx, dy, (0, 0, sw, sh), clip) else {
        return;
    };
    let Some(layer) = scene.layer_mut(id) else {
        return;
    };
    let (Some(province), pw) = (layer.province.as_deref_mut(), layer.province_width) else {
        return;
    };
    let ph = layer.province_height;
    for y in dy.max(0)..dy.saturating_add(src_rect.3 - src_rect.1).min(ph as i32) {
        for x in dx.max(0)..dx.saturating_add(src_rect.2 - src_rect.0).min(pw as i32) {
            province[y as usize * pw as usize + x as usize] = 0;
        }
    }
    layer.image_modified = true;
}

macro_rules! rect_method {
    ($name:ident, $method:literal, $kind:expr) => {
        pub(super) fn $name(
            engine: *mut c_void,
            payload: &LayerInst,
            a: &[Variant],
        ) -> Result<Variant, ObjectError> {
            if a.len() < 7 {
                return Err(super::engine_error(concat!(
                    "Layer.",
                    $method,
                    " requires 7 arguments"
                )));
            }
            let id = super::layer_id(payload, $method)?;
            let (host, ctx) = super::bound(engine).map_err(super::engine_error)?;
            rect_op(a, id, &ctx, host.engine(), $method, $kind).map_err(super::engine_error)?;
            Ok(Variant::Void)
        }
    };
}

rect_method!(layer_copy_rect, "copyRect", RectKind::Copy);
rect_method!(layer_pile_rect, "pileRect", RectKind::Pile);
rect_method!(layer_blend_rect, "blendRect", RectKind::Blend);
rect_method!(layer_piled_copy, "piledCopy", RectKind::PiledCopy);

/// `copy9Patch(src)` → the margin `Rect` or `void`.
///
/// The source is a `Layer` (its MainImage is copied) or a `Bitmap`; the
/// margins are the stretchable region, answered as a `Rect`
/// object.
pub(super) fn copy_9patch(
    engine: *mut c_void,
    payload: &LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = a.first() else {
        return Err(super::engine_error("Layer.copy9Patch requires 1 argument"));
    };
    let id = super::layer_id(payload, "copy9Patch")?;
    let (host, ctx) = super::bound(engine).map_err(super::engine_error)?;
    let (src_id, _) = resolve_source_bitmap(&ctx, host.engine(), value, "copy9Patch", false)
        .map_err(super::engine_error)?;
    let scene = scene_mut(&ctx).map_err(super::engine_error)?;
    let dst = main_bitmap(scene, id, "copy9Patch").map_err(super::engine_error)?;
    let margins = with_two_bitmaps(scene, dst, src_id, layer_ops::copy_9patch)
        .map_err(super::engine_error)?;
    util::rect_ltrb_variant(&ctx, margins)
}

// ---------------------------------------------------------------------------
// `colorRect`
// ---------------------------------------------------------------------------

/// `colorRect(x, y, w, h, color [, opa])`.
pub(super) fn layer_color_rect(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 5 {
        return Err(super::engine_error("Layer.colorRect requires 5 arguments"));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.colorRect: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.colorRect: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        let x = crate::native_util::variant_i64(&a[0]) as i32;
        let y = crate::native_util::variant_i64(&a[1]) as i32;
        let w = crate::native_util::variant_i64(&a[2]) as i32;
        let h = crate::native_util::variant_i64(&a[3]) as i32;
        let script_color = crate::native_util::variant_i64(&a[4]);
        let color = argb_to_rgba(script_color);
        let rgb = actual_color_bytes(script_color);
        let resolved_color = [rgb[0], rgb[1], rgb[2], 0];
        let opa = opt_i64(a, 5, 255).clamp(-255, 255) as i32;
        let scene = scene_mut(&ctx)?;
        let Some((dst, _hold_alpha)) = dest_info(scene, id, "colorRect")? else {
            return Ok(());
        };
        let face = draw_face(scene, id);
        let clip = layer_clip(scene, id);
        let Some(dest) =
            layer_ops::intersect_rect((x, y, x.saturating_add(w), y.saturating_add(h)), clip)
        else {
            return Ok(());
        };
        if face == DF_PROVINCE {
            let dest = {
                let bitmap = scene
                    .bitmap(dst)
                    .ok_or_else(|| "Layer.colorRect: this layer has no main image".to_string())?;
                layer_ops::intersect(bitmap, dest)
            };
            if let Some(dest) = dest {
                fill_province_region(scene, id, dest, color[2]);
            }
            return Ok(());
        }
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| "Layer.colorRect: this layer has no main image".to_string())?;
        let Some(dest) = layer_ops::intersect(bitmap, dest) else {
            return Ok(());
        };
        let modified = match face {
            DF_ALPHA => {
                if opa > 0 {
                    layer_ops::fill_color_on_alpha(bitmap, dest, resolved_color, opa);
                } else {
                    layer_ops::remove_const_opacity(bitmap, dest, -opa);
                }
                opa != 0
            }
            DF_ADD_ALPHA => {
                if opa < 0 {
                    return Err(
                        "Layer.colorRect: Negative opacity not supported on this face".into(),
                    );
                }
                layer_ops::fill_color_on_add_alpha(bitmap, dest, resolved_color, opa);
                opa > 0
            }
            DF_OPAQUE => {
                layer_ops::fill_color_hold_alpha(bitmap, dest, resolved_color, opa);
                opa > 0
            }
            DF_MASK => {
                layer_ops::fill_mask(bitmap, dest, color[2]);
                true
            }
            _ => false,
        };
        if modified {
            mark_image_modified(scene, id);
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

pub(super) fn fill_province_region(scene: &mut Scene, id: u32, dest: RectI, value: u8) {
    let Some(layer) = scene.layer_mut(id) else {
        return;
    };
    if layer.province.is_none() {
        scene.allocate_province_image(id);
    }
    let Some(layer) = scene.layer_mut(id) else {
        return;
    };
    let (Some(province), pw, ph) = (
        layer.province.as_deref_mut(),
        layer.province_width,
        layer.province_height,
    ) else {
        return;
    };
    for y in dest.1.max(0)..dest.3.min(ph as i32) {
        for x in dest.0.max(0)..dest.2.min(pw as i32) {
            province[y as usize * pw as usize + x as usize] = value;
        }
    }
    layer.image_modified = true;
}

// ---------------------------------------------------------------------------
// `convertType` / flips / blur / gamma / gray / light
// ---------------------------------------------------------------------------

/// `convertType(fromtype)`.
pub(super) fn layer_convert_type(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.is_empty() {
        return Err(super::engine_error("Layer.convertType requires 1 argument"));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.convertType: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.convertType: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        let fromtype = crate::native_util::variant_i64(&a[0]) as i32;
        let scene = scene_mut(&ctx)?;
        let Some((dst, _)) = dest_info(scene, id, "convertType")? else {
            return Ok(());
        };
        let face = draw_face(scene, id);
        let clip = layer_clip(scene, id);
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| "Layer.convertType: this layer has no main image".to_string())?;
        if face == DF_ADD_ALPHA && fromtype == DF_ALPHA {
            layer_ops::convert_alpha_to_add_alpha(bitmap, clip);
        } else if face == DF_ALPHA && fromtype == DF_ADD_ALPHA {
            layer_ops::convert_add_alpha_to_alpha(bitmap, clip);
        } else {
            return Err(
                "Layer.convertType: cannot convert the layer type in the given direction".into(),
            );
        }
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

/// `flipLR()`.
pub(super) fn layer_flip_lr(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _a: &[Variant],
) -> Result<Variant, ObjectError> {
    flip_axis(engine, inst, true)
}

/// `flipUD()`.
pub(super) fn layer_flip_ud(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _a: &[Variant],
) -> Result<Variant, ObjectError> {
    flip_axis(engine, inst, false)
}

fn flip_axis(
    engine: *mut c_void,
    inst: &LayerInst,
    horizontal: bool,
) -> Result<Variant, ObjectError> {
    let method = if horizontal { "flipLR" } else { "flipUD" };
    let Some(id) = inst.id else {
        return Err(super::engine_error(format!(
            "Layer.{method}: this layer is not constructed"
        )));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error(format!("Layer.{method}: compat context is not bound")))?;
    let result: Result<(), String> = (|| {
        let scene = scene_mut(&ctx)?;
        let Some((dst, _)) = dest_info(scene, id, method)? else {
            return Ok(());
        };
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| format!("Layer.{method}: this layer has no main image"))?;
        if horizontal {
            layer_ops::flip_lr(bitmap);
        } else {
            layer_ops::flip_ud(bitmap);
        }
        if horizontal {
            flip_province(scene, id, true);
        } else {
            flip_province(scene, id, false);
        }
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

fn flip_province(scene: &mut Scene, id: u32, horizontal: bool) {
    let Some(layer) = scene.layer_mut(id) else {
        return;
    };
    let (Some(province), pw, ph) = (
        layer.province.as_deref_mut(),
        layer.province_width as usize,
        layer.province_height as usize,
    ) else {
        return;
    };
    if horizontal {
        for y in 0..ph {
            for x in 0..pw / 2 {
                province.swap(y * pw + x, y * pw + (pw - 1 - x));
            }
        }
    } else {
        for y in 0..ph / 2 {
            for x in 0..pw {
                province.swap(y * pw + x, (ph - 1 - y) * pw + x);
            }
        }
    }
}

/// `doBoxBlur([xblur [, yblur]])`.
pub(super) fn layer_do_box_blur(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.doBoxBlur: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.doBoxBlur: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        let xblur = opt_i64(a, 0, 1) as i32;
        let yblur = opt_i64(a, 1, 1) as i32;
        if xblur == 0 && yblur == 0 {
            return Ok(());
        }
        let scene = scene_mut(&ctx)?;
        let Some((dst, _)) = dest_info(scene, id, "doBoxBlur")? else {
            return Ok(());
        };
        let face = draw_face(scene, id);
        let clip = layer_clip(scene, id);
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| "Layer.doBoxBlur: this layer has no main image".to_string())?;
        let Some(region) = layer_ops::intersect(bitmap, clip) else {
            return Ok(());
        };
        let mut scratch = extract_region(bitmap, region);
        if face != DF_ALPHA {
            restore_region_alpha(bitmap, &mut scratch, region);
        }
        layer_ops::blur_bitmap_in_place(&mut scratch, xblur.unsigned_abs(), yblur.unsigned_abs());
        if face == DF_ALPHA {
            restore_region_rgb(bitmap, &mut scratch, region);
        }
        let width = (region.2 - region.0) as u32;
        let height = (region.3 - region.1) as u32;
        layer_ops::blit_copy(
            bitmap,
            region.0,
            region.1,
            &scratch,
            (0, 0, width as i32, height as i32),
        );
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

/// `adjustGamma(rgamma, rfloor, rceil, ggamma, gfloor, gceil, bgamma,
/// bfloor, bceil)`.
pub(super) fn layer_adjust_gamma(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.adjustGamma: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.adjustGamma: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        if a.is_empty() {
            return Ok(());
        }
        let data = GammaAdjust {
            r_gamma: opt_f64(a, 0, 1.0),
            r_floor: opt_i64(a, 1, 0) as i32,
            r_ceil: opt_i64(a, 2, 255) as i32,
            g_gamma: opt_f64(a, 3, 1.0),
            g_floor: opt_i64(a, 4, 0) as i32,
            g_ceil: opt_i64(a, 5, 255) as i32,
            b_gamma: opt_f64(a, 6, 1.0),
            b_floor: opt_i64(a, 7, 0) as i32,
            b_ceil: opt_i64(a, 8, 255) as i32,
        };
        let scene = scene_mut(&ctx)?;
        let Some((dst, _)) = dest_info(scene, id, "adjustGamma")? else {
            return Ok(());
        };
        let face = draw_face(scene, id);
        let clip = layer_clip(scene, id);
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| "Layer.adjustGamma: this layer has no main image".to_string())?;
        if face == DF_ADD_ALPHA {
            layer_ops::convert_add_alpha_to_alpha(bitmap, clip);
            layer_ops::adjust_gamma(bitmap, clip, data);
            layer_ops::convert_alpha_to_add_alpha(bitmap, clip);
        } else {
            layer_ops::adjust_gamma(bitmap, clip, data);
        }
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

/// `gaussianBlur(radius [, sigma])`.
pub(super) fn layer_gaussian_blur(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.is_empty() {
        return Err(super::engine_error("Layer.gaussianBlur requires a radius"));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.gaussianBlur: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.gaussianBlur: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        let radius = opt_i64(a, 0, 1) as i32;
        if radius <= 0 {
            return Err("Layer.gaussianBlur: radius must be positive".into());
        }
        let sigma = match a.get(1) {
            Some(v) if !matches!(v, Variant::Void) => crate::native_util::variant_f64(v) as f32,
            Some(_) => 1.0,
            None => (radius as f32 / 2.5).max(1.0),
        };
        if sigma <= 0.0 {
            return Err("Layer.gaussianBlur: sigma must be positive".into());
        }
        let scene = scene_mut(&ctx)?;
        let has_image = scene
            .layer(id)
            .ok_or_else(|| "Layer.gaussianBlur: this layer no longer exists".to_string())?
            .bitmap
            .is_some();
        if !has_image {
            return Ok(());
        }
        let Some((dst, _)) = dest_info(scene, id, "gaussianBlur")? else {
            return Ok(());
        };
        let clip = layer_clip(scene, id);
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| "Layer.gaussianBlur: this layer has no main image".to_string())?;
        layer_ops::gaussian_blur(bitmap, clip, radius, sigma);
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

/// `doGrayScale()`.
pub(super) fn layer_do_gray_scale(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _a: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.doGrayScale: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.doGrayScale: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        let scene = scene_mut(&ctx)?;
        let Some((dst, _)) = dest_info(scene, id, "doGrayScale")? else {
            return Ok(());
        };
        let clip = layer_clip(scene, id);
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| "Layer.doGrayScale: this layer has no main image".to_string())?;
        layer_ops::do_gray_scale(bitmap, clip);
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

/// `light(brightness, contrast)`.
pub(super) fn layer_light(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 2 {
        return Err(super::engine_error("Layer.light requires 2 arguments"));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.light: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.light: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        let brightness = opt_i64(a, 0, 0) as i32;
        let contrast = opt_i64(a, 1, 0) as i32;
        let scene = scene_mut(&ctx)?;
        let has_image = scene
            .layer(id)
            .ok_or_else(|| "Layer.light: this layer no longer exists".to_string())?
            .bitmap
            .is_some();
        if !has_image {
            return Ok(());
        }
        let Some((dst, _)) = dest_info(scene, id, "light")? else {
            return Ok(());
        };
        let clip = layer_clip(scene, id);
        let bitmap = scene
            .bitmap_mut(dst)
            .ok_or_else(|| "Layer.light: this layer has no main image".to_string())?;
        layer_ops::light_contrast(bitmap, clip, brightness, contrast);
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

// ---------------------------------------------------------------------------
// Pixel accessors / province / bitmap copy / dump
// ---------------------------------------------------------------------------

/// `getMainPixel(x, y)` → the pixel's packed colour word: the red in the low
/// byte, the green in the second, the blue in the third.
pub(super) fn layer_get_main_pixel(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 2 {
        return Err(super::engine_error(
            "Layer.getMainPixel requires 2 arguments",
        ));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.getMainPixel: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.getMainPixel: compat context is not bound"))?;
    let x = crate::native_util::variant_i64(&a[0]) as i32;
    let y = crate::native_util::variant_i64(&a[1]) as i32;
    let scene = super::super::common::scene_mut(&ctx).map_err(super::engine_error)?;
    let value = main_bitmap(scene, id, "getMainPixel")
        .ok()
        .and_then(|dst| scene.bitmap(dst))
        .and_then(|b| read_pixel(b, x, y))
        .map_or(0, |px| rgba_to_pixel_word(px) & 0x00ff_ffff);
    Ok(Variant::Integer(value))
}

/// `setMainPixel(x, y, color)` (the red, green and blue planes written, the
/// mask plane held).
pub(super) fn layer_set_main_pixel(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 3 {
        return Err(super::engine_error(
            "Layer.setMainPixel requires 3 arguments",
        ));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.setMainPixel: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.setMainPixel: compat context is not bound"))?;
    let x = crate::native_util::variant_i64(&a[0]) as i32;
    let y = crate::native_util::variant_i64(&a[1]) as i32;
    let color = actual_color_bytes(crate::native_util::variant_i64(&a[2]));
    let scene = scene_mut(&ctx).map_err(super::engine_error)?;
    let dst = main_bitmap(scene, id, "setMainPixel").map_err(super::engine_error)?;
    let clip = layer_clip(scene, id);
    if x < clip.0 || y < clip.1 || x >= clip.2 || y >= clip.3 {
        return Ok(Variant::Void);
    }
    if let Some(bitmap) = scene.bitmap_mut(dst)
        && let Some(offset) = bitmap.pixel_offset(x as u32, y as u32)
        && let Some(pixel) = bitmap.rgba.get_mut(offset..offset + 3)
    {
        pixel.copy_from_slice(&color);
        bitmap.mark_dirty_rect(PixelRegion::new(x as u32, y as u32, 1, 1));
    }
    if let Some(layer) = scene.layer_mut(id) {
        layer.image_modified = true;
    }
    Ok(Variant::Void)
}

/// `getMaskPixel(x, y)` → alpha.
pub(super) fn layer_get_mask_pixel(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 2 {
        return Err(super::engine_error(
            "Layer.getMaskPixel requires 2 arguments",
        ));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.getMaskPixel: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.getMaskPixel: compat context is not bound"))?;
    let x = crate::native_util::variant_i64(&a[0]) as i32;
    let y = crate::native_util::variant_i64(&a[1]) as i32;
    let scene = super::super::common::scene_mut(&ctx).map_err(super::engine_error)?;
    let value = main_bitmap(scene, id, "getMaskPixel")
        .ok()
        .and_then(|dst| scene.bitmap(dst))
        .and_then(|b| read_pixel(b, x, y))
        .map_or(0, |px| i64::from(px[3]));
    Ok(Variant::Integer(value))
}

/// `setMaskPixel(x, y, alpha)`.
pub(super) fn layer_set_mask_pixel(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.len() < 3 {
        return Err(super::engine_error(
            "Layer.setMaskPixel requires 3 arguments",
        ));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.setMaskPixel: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.setMaskPixel: compat context is not bound"))?;
    let x = crate::native_util::variant_i64(&a[0]) as i32;
    let y = crate::native_util::variant_i64(&a[1]) as i32;
    let mask = crate::native_util::variant_i64(&a[2]) as u8;
    let scene = scene_mut(&ctx).map_err(super::engine_error)?;
    let dst = main_bitmap(scene, id, "setMaskPixel").map_err(super::engine_error)?;
    let clip = layer_clip(scene, id);
    if x < clip.0 || y < clip.1 || x >= clip.2 || y >= clip.3 {
        return Ok(Variant::Void);
    }
    if let Some(bitmap) = scene.bitmap_mut(dst)
        && let Some(offset) = bitmap.pixel_offset(x as u32, y as u32)
        && let Some(alpha) = bitmap.rgba.get_mut(offset + 3)
    {
        *alpha = mask;
        bitmap.mark_dirty_rect(PixelRegion::new(x as u32, y as u32, 1, 1));
    }
    if let Some(layer) = scene.layer_mut(id) {
        layer.image_modified = true;
    }
    Ok(Variant::Void)
}

/// Read one bitmap pixel as straight-alpha RGBA, or `None` when the image
/// holds no pixel there.
fn read_pixel(bitmap: &BitmapState, x: i32, y: i32) -> Option<[u8; 4]> {
    let offset = bitmap.pixel_offset(u32::try_from(x).ok()?, u32::try_from(y).ok()?)?;
    let pixel = bitmap.rgba.get(offset..offset + 4)?;
    Some([pixel[0], pixel[1], pixel[2], pixel[3]])
}

/// `independProvinceImage([copy])`.
pub(super) fn layer_independ_province_image(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    let copy = match a.first() {
        Some(v) if !matches!(v, Variant::Void) => crate::native_util::variant_bool(v),
        _ => true,
    };
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.independProvinceImage: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine).map_err(|_| {
        super::engine_error("Layer.independProvinceImage: compat context is not bound")
    })?;
    let scene = scene_mut(&ctx).map_err(super::engine_error)?;
    if !copy {
        scene.deallocate_province_image(id);
    }
    scene.allocate_province_image(id);
    Ok(Variant::Void)
}

/// `Layer.copyToBitmapFromMainImage(bitmap)` — copy the layer's MainImage
/// into the destination bitmap, replacing its pixels.
pub(super) fn copy_to_bitmap_from_main_image(
    engine: *mut c_void,
    payload: &LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(super::engine_error(
            "Layer.copyToBitmapFromMainImage requires a Bitmap",
        ));
    };
    let id = super::layer_id(payload, "copyToBitmapFromMainImage")?;
    let (host, ctx) = super::bound(engine).map_err(super::engine_error)?;
    let dst_id = super::object_argument_id(
        host.engine(),
        value,
        &["Bitmap"],
        "Layer.copyToBitmapFromMainImage: the argument is not a Bitmap",
    )?
    .ok_or_else(|| {
        super::engine_error("Layer.copyToBitmapFromMainImage: the argument is not a Bitmap")
    })?;
    let scene = scene_mut(&ctx).map_err(super::engine_error)?;
    let src_id =
        main_bitmap(scene, id, "copyToBitmapFromMainImage").map_err(super::engine_error)?;
    // Both images may still be decoding: the source is copied and the
    // destination replaced from the resolved pixels.
    let (width, height, rgba) =
        super::resolved_bitmap_pixels(scene, src_id, "Layer.copyToBitmapFromMainImage")
            .map_err(super::engine_error)?;
    if scene.bitmap(dst_id).is_none() {
        return Err(super::engine_error(format!(
            "Layer.copyToBitmapFromMainImage: the destination bitmap {dst_id} does not exist"
        )));
    }
    // The copy replaces the destination's pixels: a decode the destination
    // still carries is cancelled, so the copied pixels are not overwritten by
    // the stale image.
    if !scene.replace_bitmap_image(dst_id, width, height, rgba) {
        return Err(super::engine_error(format!(
            "Layer.copyToBitmapFromMainImage: the destination bitmap {dst_id} could not be \
             replaced"
        )));
    }
    Ok(Variant::Void)
}

/// `dump()` — log the layer structure (the reference `DumpStructure`).
pub(super) fn layer_dump(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _a: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.dump: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.dump: compat context is not bound"))?;
    let scene = super::super::common::scene_ref(&ctx).map_err(super::engine_error)?;
    if let Some(layer) = scene.layer(id) {
        log::debug!(
            "Layer.dump: id={} window={} parent={:?} rect=({},{},{}x{}) visible={} \
             enabled={} focusable={} name={:?} bitmap={:?} children={:?}",
            layer.id,
            layer.window,
            layer.parent,
            layer.rect.x,
            layer.rect.y,
            layer.rect.w,
            layer.rect.h,
            layer.visible,
            layer.enabled,
            layer.focusable,
            layer.name,
            layer.bitmap,
            layer.children,
        );
    }
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Deferred members (typed errors, never silent stubs)
// ---------------------------------------------------------------------------

/// `loadImages(name [, colorkey])` — load the MainImage from a storage image
/// and, when the storage holds it, its province image.
///
/// The result is the graphic metainfo, which is `null` when the format
/// carries none (the common case): returning `void` would make a caller's
/// `ret != null` guard pass and then fault on `ret.mode`.
pub(super) fn load_images(
    engine: *mut c_void,
    payload: &LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = a.first() else {
        return Err(super::engine_error("Layer.loadImages requires 1 argument"));
    };
    let name = super::variant_text(value);
    let colorkey = a
        .get(1)
        .filter(|value| !value.is_void())
        .map_or(COLOR_KEY_NONE, |value| value.as_integer() as u32);
    let id = super::layer_id(payload, "loadImages")?;
    let (_host, ctx) = super::bound(engine).map_err(super::engine_error)?;
    load_layer_image(&ctx, id, &name, colorkey)
        .map_err(|error| super::engine_error(error.message_with("Layer.loadImages: ")))?;
    // The graphic's province image, when the storage holds it.
    load_auto_province(&ctx, id, &name)
        .map_err(|error| super::engine_error(error.message_with("Layer.loadImages: ")))?;
    Ok(Variant::Object(Closure::null()))
}

/// Loads the province image that belongs to a loaded graphic, when the
/// storage holds it.
///
/// The province image of a graphic is the graphic whose name carries `_p`
/// before the extension (`foo.png` → `foo_p.png`), and a load takes it when
/// the storage has it. A storage without that file leaves the layer's plane
/// empty; a file that is there but cannot be read is a failure of the load.
fn load_auto_province(ctx: &CompatCtx, layer_id: u32, name: &str) -> Result<(), ImageLoadError> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its service pointer is valid for `load_auto_province`.
    let services = unsafe { ctx.services() };
    let Some(storage) = services.storage() else {
        // The main image could not have been loaded either.
        return Ok(());
    };
    // SAFETY: `attach_storage` guarantees the pointer stays valid.
    let Some(province_name) = resolve_province_image(ctx, unsafe { &*storage }, name)? else {
        return Ok(());
    };
    load_layer_province(ctx, layer_id, &province_name)
}

/// Reads, decodes and installs `name` as the layer's main image, reusing the
/// layer's existing bitmap so repeated loads do not leak scene bitmaps.
///
/// The name is resolved through the shared image-extension list: the plain
/// name first, then each extension of the list, and the first that resolves
/// wins. The resolved name is what the decoder is handed, so its extension
/// selects the decoder.
///
/// Installing the image is followed by the image-size adjustment, which shrinks
/// the layer rectangle to a smaller image, clamps the image offsets and resets
/// the clip.
fn load_layer_image(
    ctx: &CompatCtx,
    layer_id: u32,
    name: &str,
    colorkey: u32,
) -> Result<(), ImageLoadError> {
    log::debug!("load_layer_image: layer {layer_id} <- {name:?}");
    // The decoded-image cache comes first: a hit is installed synchronously,
    // exactly as a cached graphic is installed.
    let key = DecodedImageKey::new(name, colorkey, DecodedImageMode::Full, 0, 0);
    let cached = {
        let scene = scene_mut(ctx)?;
        scene.lookup_decoded_image(&key)
    };
    if let Some(image) = cached {
        return install_layer_image(ctx, layer_id, image.width, image.height, image.rgba)
            .map_err(ImageLoadError::Message);
    }
    // The pool takes the decode when it can: the layer's image size is
    // known now, from the header probe, and its pixels land later.
    if let Some((width, height, pending)) =
        start_pending_decode(ctx, name, colorkey, DecodedImageMode::Full)?
    {
        let existing = {
            let scene = scene_mut(ctx)?;
            scene.layer(layer_id).and_then(|layer| layer.bitmap)
        };
        let id = install_pending_image(ctx, existing, width, height, pending)?;
        let scene = scene_mut(ctx)?;
        if let Some(layer) = scene.layer_mut(layer_id) {
            layer.bitmap = Some(id);
        }
        if !scene.internal_set_image_size(layer_id, width, height) {
            return Err(ImageLoadError::Message(
                "the layer image could not be sized".to_string(),
            ));
        }
        return Ok(());
    }
    // The synchronous path: the decode runs here and the cache keeps it.
    let image = load_cached_storage_image(ctx, name, colorkey, DecodedImageMode::Full)?;
    install_layer_image(ctx, layer_id, image.width, image.height, image.rgba)
        .map_err(ImageLoadError::Message)
}

/// Installs a decoded image as the layer's main image.
///
/// The image size follows the decoded one, and the layer's clip is reset to
/// it, exactly as a load does.
fn install_layer_image(
    ctx: &CompatCtx,
    layer_id: u32,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<(), String> {
    let scene = scene_mut(ctx)?;
    if scene.layer(layer_id).is_none() {
        return Err("the layer no longer exists".to_string());
    }
    match scene.layer(layer_id).and_then(|layer| layer.bitmap) {
        Some(id) => {
            scene.replace_bitmap_image(id, width, height, rgba);
        }
        None => {
            let id = scene.add_bitmap(width, height, rgba);
            if let Some(layer) = scene.layer_mut(layer_id) {
                layer.bitmap = Some(id);
            }
        }
    }
    if !scene.internal_set_image_size(layer_id, width, height) {
        return Err("the layer image could not be sized".to_string());
    }
    Ok(())
}

/// `loadProvinceImage(name)` — load an 8-bit province (mask) plane matching
/// the main image's size (reference `tTJSNI_BaseLayer::LoadProvinceImage`).
pub(super) fn layer_load_province_image(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.is_empty() {
        return Err(super::engine_error(
            "Layer.loadProvinceImage requires 1 argument",
        ));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.loadProvinceImage: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.loadProvinceImage: compat context is not bound"))?;
    let name = crate::native_util::variant_string(&a[0]);
    load_layer_province(&ctx, id, &name)
        .map(|()| Variant::Void)
        .map_err(|error| {
            super::engine_error(format!("Layer.loadProvinceImage: {}", error.message()))
        })
}

/// Reads and installs `name` as the layer's province plane. The decoded image
/// must not be larger than the main image; a smaller image is tiled up to the
/// main size. The image is the 8-bit index plane — the palette index of a
/// palettized image, not the colour the palette maps it to — and its red
/// channel becomes the 8-bit province value.
fn load_layer_province(ctx: &CompatCtx, layer_id: u32, name: &str) -> Result<(), ImageLoadError> {
    let (main_w, main_h) = {
        let scene = scene_mut(ctx)?;
        let dimensions = scene
            .layer(layer_id)
            .and_then(|layer| layer.bitmap)
            .and_then(|id| scene.bitmap(id))
            .map(|bitmap| (bitmap.width, bitmap.height))
            .ok_or_else(|| ImageLoadError::Message("the layer has no main image".to_string()))?;
        // The plane is allocated before the load and dropped when the load
        // fails.
        scene.resize_province_image(layer_id, dimensions.0, dimensions.1);
        dimensions
    };
    let image =
        match load_cached_storage_image(ctx, name, COLOR_KEY_NONE, DecodedImageMode::Province) {
            Ok(image) => image,
            Err(error) => {
                return Err(discard_province_plane(ctx, layer_id, error));
            }
        };
    let plane = match province_plane(&image, main_w, main_h) {
        Ok(plane) => plane,
        Err(error) => {
            return Err(discard_province_plane(
                ctx,
                layer_id,
                ImageLoadError::Message(error),
            ));
        }
    };
    let scene = scene_mut(ctx)?;
    let sized = scene.layer(layer_id).is_some_and(|layer| {
        layer.province_width == main_w
            && layer.province_height == main_h
            && layer
                .province
                .as_deref()
                .is_some_and(|province| province.len() == plane.len())
    });
    if !sized {
        scene.deallocate_province_image(layer_id);
        return Err(ImageLoadError::Message(
            "the province plane could not be sized to the main image".to_string(),
        ));
    }
    let Some(layer) = scene.layer_mut(layer_id) else {
        return Err(ImageLoadError::Message(
            "the layer has no main image".to_string(),
        ));
    };
    let Some(province) = layer.province.as_mut() else {
        return Err(ImageLoadError::Message(
            "the province plane is missing".to_string(),
        ));
    };
    province.copy_from_slice(&plane);
    layer.image_modified = true;
    Ok(())
}

/// Drops the layer's province plane after a failed load and returns `error`
/// for the caller to raise. A plane that cannot be dropped is reported; it
/// does not replace the load's failure.
fn discard_province_plane(ctx: &CompatCtx, layer_id: u32, error: ImageLoadError) -> ImageLoadError {
    match scene_mut(ctx) {
        Ok(scene) => scene.deallocate_province_image(layer_id),
        Err(drop_error) => log::error!(
            "loadProvinceImage: the province plane of layer {layer_id} could not be dropped: {drop_error}"
        ),
    }
    error
}

/// Extracts the plane values of `image` into a province plane of `width` x
/// `height`, tiling a smaller image to the destination size.
///
/// `image` is the decoded 8-bit index plane, carried as a gray image: its
/// red channel is the plane value.
fn province_plane(image: &DecodedImage, width: u32, height: u32) -> Result<Vec<u8>, String> {
    if image.width > width || image.height > height {
        return Err(format!(
            "the province image is {}x{} but the main image is {width}x{height}",
            image.width, image.height,
        ));
    }
    if image.width == 0 || image.height == 0 {
        return Err("the province image has an empty dimension".to_string());
    }
    if !image.is_consistent() {
        return Err("the decoded image is malformed".to_string());
    }
    let image_width = usize::try_from(image.width)
        .map_err(|_| "the province image width is not representable".to_string())?;
    let image_height = usize::try_from(image.height)
        .map_err(|_| "the province image height is not representable".to_string())?;
    let width = usize::try_from(width)
        .map_err(|_| "the main image width is not representable".to_string())?;
    let height = usize::try_from(height)
        .map_err(|_| "the main image height is not representable".to_string())?;
    let byte_count = width
        .checked_mul(height)
        .ok_or_else(|| "the province plane size is not representable".to_string())?;
    let mut plane = Vec::new();
    plane
        .try_reserve_exact(byte_count)
        .map_err(|_| "the province plane is too large to allocate".to_string())?;
    plane.resize(byte_count, 0);
    for y in 0..height {
        let source_y = y % image_height;
        for x in 0..width {
            let source_x = x % image_width;
            let source = (source_y * image_width + source_x) * 4;
            let Some(value) = image.rgba.get(source).copied() else {
                return Err("the province image is malformed".to_string());
            };
            plane[y * width + x] = value;
        }
    }
    Ok(plane)
}

/// `saveLayerImage(name [, type])` — encode the layer's main image through
/// the host image codec and write it through the attached storage.
pub(super) fn layer_save_layer_image(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    if a.is_empty() {
        return Err(super::engine_error("Layer.saveLayerImage requires a name"));
    }
    let name = crate::native_util::variant_string(&a[0]);
    let type_name = match a.get(1) {
        Some(value) if !matches!(value, Variant::Void) => {
            let text = crate::native_util::variant_string(value);
            if text.is_empty() {
                "bmp".to_string()
            } else {
                text
            }
        }
        _ => "bmp".to_string(),
    };
    let Some(id) = inst.id else {
        return Err(super::engine_error(
            "Layer.saveLayerImage: this layer is not constructed",
        ));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error("Layer.saveLayerImage: compat context is not bound"))?;
    let result: Result<(), String> = (|| {
        let scene = scene_mut(&ctx)?;
        let bitmap_id = scene
            .layer(id)
            .and_then(|layer| layer.bitmap)
            .ok_or_else(|| {
                "Layer.saveLayerImage: unsupported layer type (no main image)".to_string()
            })?;
        let (width, height, rgba) =
            super::resolved_bitmap_pixels(scene, bitmap_id, "Layer.saveLayerImage")?;
        let pool = decode_pool_mut(&ctx);
        resource_state(&ctx)
            .submit_save(pool, &name, &type_name, width, height, Arc::new(rgba))
            .map_err(|error| format!("Layer.saveLayerImage: {error}"))
    })();
    result.map_err(super::engine_error)?;
    // SAFETY: `ctx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    if let Some(storage) = services.storage() {
        // SAFETY: the host keeps the attached storage alive for the lifetime of the binding.
        unsafe { &*storage }.invalidate_disk_listings();
    }
    Ok(Variant::Void)
}

/// `drawText(...)` — draw a text run into the layer's main image.
pub(super) fn layer_draw_text(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    layer_draw_text_common(
        engine,
        inst,
        a,
        TextKind {
            method: "drawText",
            glyph: false,
        },
    )
}

/// `drawGlyph(...)` — draw the glyph's text into the layer's main image.
pub(super) fn layer_draw_glyph(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    layer_draw_text_common(
        engine,
        inst,
        a,
        TextKind {
            method: "drawGlyph",
            glyph: true,
        },
    )
}

struct TextKind<'a> {
    method: &'a str,
    glyph: bool,
}

/// `getTextWidth(text)` — the layer font's unrotated text width.
///
/// A mapped pre-rendered font contributes each character's `Inc`; otherwise
/// the width is the sum of the rasterizer advances.
pub(super) fn layer_get_text_width(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    layer_text_metric(engine, inst, a, true)
}

/// `getTextHeight(text)` — the absolute height of the layer's current font.
pub(super) fn layer_get_text_height(
    engine: *mut c_void,
    inst: &mut LayerInst,
    a: &[Variant],
) -> Result<Variant, ObjectError> {
    layer_text_metric(engine, inst, a, false)
}

/// Shared body of `getTextWidth`/`getTextHeight`: copy the layer font, then
/// measure outside the scene borrow.
fn layer_text_metric(
    engine: *mut c_void,
    inst: &LayerInst,
    a: &[Variant],
    width: bool,
) -> Result<Variant, ObjectError> {
    let method = if width {
        "getTextWidth"
    } else {
        "getTextHeight"
    };
    let Some(first) = a.first() else {
        return Err(super::engine_error(format!(
            "Layer.{method} requires a text argument"
        )));
    };
    let text = crate::native_util::variant_string(first);
    let Some(id) = inst.id else {
        return Err(super::engine_error(format!(
            "Layer.{method}: this layer is not constructed"
        )));
    };
    let result: Result<i64, String> = (|| {
        let (face, height, bold, italic, angle) = {
            let (_resolved, ctx) =
                bound(engine).map_err(|error| format!("Layer.{method}: {error}"))?;
            let scene = scene_ref(&ctx).map_err(|error| format!("Layer.{method}: {error}"))?;
            let layer = scene
                .layer(id)
                .ok_or_else(|| format!("Layer.{method}: this layer no longer exists"))?;
            match layer.font_id.and_then(|font_id| scene.font(font_id)) {
                Some(font) => (
                    font.face.clone(),
                    font.height,
                    font.bold,
                    font.italic,
                    font.angle,
                ),
                None => (
                    DEFAULT_FONT_FACE.to_string(),
                    DEFAULT_FONT_HEIGHT,
                    false,
                    false,
                    0.0,
                ),
            }
        };
        let font = super::super::font::MeasuredFont {
            size_px: height.unsigned_abs() as f32,
            height: height.unsigned_abs() as i32,
            face,
            bold,
            italic,
            angle,
        };
        let (width_px, height_px) = super::super::font::measure_layer_text(
            engine,
            &font,
            &text,
            &format!("Layer.{method}"),
        )?;
        Ok(i64::from(if width { width_px } else { height_px }))
    })();
    result.map(Variant::Integer).map_err(super::engine_error)
}

/// Shared body of `drawText`/`drawGlyph` (the glyph argument only differs in
/// how the text is extracted).
fn layer_draw_text_common(
    engine: *mut c_void,
    inst: &LayerInst,
    a: &[Variant],
    kind: TextKind<'_>,
) -> Result<Variant, ObjectError> {
    let TextKind { method, glyph } = kind;
    if a.len() < 4 {
        return Err(super::engine_error(format!(
            "Layer.{method} requires 4 arguments"
        )));
    }
    let Some(id) = inst.id else {
        return Err(super::engine_error(format!(
            "Layer.{method}: this layer is not constructed"
        )));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|_| super::engine_error(format!("Layer.{method}: compat context is not bound")))?;
    let text = if glyph {
        crate::resource::glyph_text_variant(&a[2]).ok_or_else(|| {
            super::engine_error(format!("Layer.{method}: unsupported glyph argument"))
        })?
    } else {
        crate::native_util::variant_string(&a[2])
    };
    let result: Result<(), String> = (|| {
        let x = crate::native_util::variant_i64(&a[0]) as i32;
        let y = crate::native_util::variant_i64(&a[1]) as i32;
        let rgb = actual_color_bytes(crate::native_util::variant_i64(&a[3]));
        let mut color = [rgb[0], rgb[1], rgb[2], 255];
        let opacity = opt_i64(a, 4, 255) as i32;
        {
            let scene = scene_mut(&ctx)?;
            let text_face = draw_face(scene, id);
            if !matches!(text_face, DF_ALPHA | DF_ADD_ALPHA | DF_OPAQUE) {
                return Err(format!("Layer.{method}: unsupported draw face {text_face}"));
            }
            if text_face == DF_ADD_ALPHA && opacity < 0 {
                return Err(format!(
                    "Layer.{method}: Negative opacity not supported on this face"
                ));
            }
        }
        let opacity = opacity.clamp(0, 255);
        let antialias = opt_bool(a, 5, true);
        let shadow_level = opt_i64(a, 6, 0) as i32;
        let mut shadow_color = argb_to_rgba(opt_i64(a, 7, 0));
        shadow_color[3] = 255;
        if glyph {
            color = swap_red_blue(color);
            shadow_color = swap_red_blue(shadow_color);
        }
        let shadow_width = opt_i64(a, 8, 0) as i32;
        let shadow_offset = (opt_i64(a, 9, 0) as i32, opt_i64(a, 10, 0) as i32);
        let params = TextDrawParams {
            text: &text,
            x,
            y,
            color,
            opacity,
            antialias,
            shadow_level,
            shadow_color,
            shadow_width,
            shadow_offset,
        };
        let (bitmap_id, face, size_px, bold, italic, angle, clip) = {
            let scene = scene_mut(&ctx)?;
            let bitmap_id = ensure_layer_bitmap(scene, id, method)?;
            let layer = scene
                .layer(id)
                .ok_or_else(|| format!("Layer.{method}: this layer no longer exists"))?;
            let font = layer.font_id.and_then(|font_id| scene.font(font_id));
            let face = font
                .map(|font| font.face.clone())
                .filter(|face| !face.is_empty())
                .unwrap_or_else(|| DEFAULT_FONT_FACE.to_string());
            let size_px = font
                .map(|font| font.height.unsigned_abs() as f32)
                .filter(|size| *size > 0.0)
                .unwrap_or(DEFAULT_FONT_HEIGHT as f32);
            let bold = font.is_some_and(|font| font.bold);
            let italic = font.is_some_and(|font| font.italic);
            let angle = font.map_or(0.0, |font| font.angle);
            let clip = layer_clip(scene, id);
            (bitmap_id, face, size_px, bold, italic, angle, clip)
        };
        let ink = {
            let mut resolver = resource_state(&ctx);
            let scene = scene_mut(&ctx)?;
            let bitmap = scene
                .bitmap_mut(bitmap_id)
                .ok_or_else(|| format!("Layer.{method}: this layer has no main image"))?;
            draw_text_into_bitmap(
                &mut resolver,
                &ctx,
                bitmap,
                crate::resource::FaceSpec {
                    face: &face,
                    size_px,
                    bold,
                    italic,
                    angle_tenths: angle,
                },
                clip,
                &params,
            )?
        };
        if ink.is_some() {
            let scene = scene_mut(&ctx)?;
            if let Some(layer) = scene.layer_mut(id) {
                layer.image_modified = true;
            }
        }
        Ok(())
    })();
    result.map(|()| Variant::Void).map_err(super::engine_error)
}

/// Ensure the layer has a main-image bitmap, allocating a transparent one
/// sized from the layer rectangle when it does not. Returns the bitmap id.
fn ensure_layer_bitmap(scene: &mut Scene, layer_id: u32, method: &str) -> Result<u32, String> {
    let Some(layer) = scene.layer(layer_id) else {
        return Err(format!("Layer.{method}: this layer no longer exists"));
    };
    let width = layer.rect.w;
    let height = layer.rect.h;
    let existing = layer.bitmap;
    if let Some(id) = existing {
        // The image may still be decoding: the text is drawn into the decoded
        // pixels, and an image that resolved without them is an error rather
        // than a silently dropped text.
        scene.resolve_bitmap(id);
        let bitmap = scene
            .bitmap(id)
            .ok_or_else(|| format!("Layer.{method}: the layer has no main image"))?;
        util::bitmap_holds_pixels(bitmap, "layer image")?;
        return Ok(id);
    }
    if width == 0 || height == 0 {
        return Err(format!(
            "Layer.{method}: unsupported layer type (no main image)"
        ));
    }
    if !scene.ensure_layer_image(layer_id, width, height) {
        return Err(format!("Layer.{method}: the layer rectangle is too large"));
    }
    scene
        .layer(layer_id)
        .and_then(|layer| layer.bitmap)
        .ok_or_else(|| format!("Layer.{method}: the layer has no main image"))
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------
