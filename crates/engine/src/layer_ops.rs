//! In-place CPU pixel operations on the layer system's [`BitmapState`]s.
//!
//! The scene stores straight-alpha RGBA8 (`r, g, b, a` per pixel), the same
//! pixel model [`crate::raster::blend_pixel`] uses; these operations run on
//! those straight-alpha channels directly.
//!
//! This is L2 state: the caller owns the [`Scene`]/[`BitmapState`] and every
//! function is a free function with no hidden state.
//!
//! | function | operation |
//! |---|---|
//! | [`fill_color_on_alpha`] | source-over a constant color, considering the destination alpha |
//! | [`fill_color_on_add_alpha`] | additive-alpha (premultiplied) fill |
//! | [`fill_color_hold_alpha`] | set RGB to a constant color, holding the destination alpha |
//! | [`fill_mask`] | replace the alpha channel with a constant |
//! | [`remove_const_opacity`] | multiply the alpha by `255 - level`, keeping the low byte of the product |
//! | [`colorize`] | reblend hue and saturation, preserving lightness |
//! | [`noise`] | add uniform per-channel noise, holding alpha |
//! | [`blit_copy`] | copy a source region over the destination |
//! | [`tile_rect`] | tile a source bitmap over a rectangle with a phase |
//!
//! `colorize` / `noise` operate on the layer's current clip rectangle (the
//! effect rebases its buffer on the clip), so the callers pass the
//! already-clipped region.

use std::sync::Arc;

use api::blend::{BlendMode, DstBlend};
use api::error::RenderError;
use api::geometry::{Affine2, PixelRegion, RectF};
use render::Texture;
use render::blend::PhotoshopBlend;
use render::scene::{Clip, RenderContent, RenderNode, RenderScene};
use render::{
    RenderPipeline, RenderState, RenderTarget, read_render_target, render_to_target,
    unpremultiply_rgba8,
};

use crate::hasher::Map;
use crate::raster::blend_pixel_at;
use crate::scene::{BitmapState, Rect, Scene};
use crate::trans::DestAlpha;

/// Half-open pixel rectangle `[x0, x1) x [y0, y1)`.
pub type RectI = (i32, i32, i32, i32);

/// A source bitmap and the sub-rectangle a blit reads from it.
#[derive(Clone, Copy)]
pub struct BlitSource<'a> {
    /// Source bitmap.
    pub bitmap: &'a BitmapState,
    /// Sub-rectangle of the source to read.
    pub rect: RectI,
}

/// The blend state shared by the blit operations.
#[derive(Clone, Copy, Debug, Default)]
pub struct BlitOptions {
    /// Numeric blend-operation mode; ignored by [`blit_over`], which always
    /// composites source-over.
    pub mode: i64,
    /// Source opacity, `0..=255`.
    pub opa: u8,
    /// Treat the source as fully opaque and let `opa` supply the coverage;
    /// [`blit_over`] only.
    pub treat_as_opaque: bool,
    /// Keep the destination alpha channel; unused by [`affine_blit`].
    pub hold_alpha: bool,
    /// Composite with the plain source-over instead of the mode's kernel.
    ///
    /// The layer-tree cache and the plugin draws composite their content with
    /// a source-over, which is not one of the operation-mode blends: the
    /// operation-mode alpha blend reads the destination's alpha and loses a
    /// level on an opaque source.
    pub source_over: bool,
}

/// One textured draw: a source rectangle placed on the destination by an
/// affine map and composited with the draw's own opacity and blend.
///
/// The draw is the generic form of a pose: a run of textured draws a caller
/// composites onto a bitmap. The engine renders a list of them with
/// [`draw_ops`]; a backend that can draw the list draws it instead, and the
/// two draw the same picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageDraw {
    /// The id of the source the draw reads.
    pub source: u32,
    /// The rectangle of the source the draw reads.
    pub rect: RectI,
    /// The three corners of the mapped rectangle: the origin, the origin's
    /// neighbour on the first axis and the origin's neighbour on the second.
    ///
    /// The map is the one the affine blit takes: the source rectangle's
    /// corner maps to the origin, its far corner on the first axis to the
    /// first neighbour and its far corner on the second axis to the second.
    pub corners: [(f64, f64); 3],
    /// The draw's opacity, `0..=255`.
    pub opacity: u8,
    /// The operation mode the draw composites with.
    pub mode: i64,
    /// Whether the draw is the plain source-over.
    pub source_over: bool,
}

/// A source rectangle composited onto the destination at a position.
///
/// The source is a surface the caller rendered on its own: a clip leaf or a
/// composed group. The composite is the one draw that places a surface, so it
/// carries the opacity and the blend the surface is composited with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositeDraw {
    /// The id of the source the draw reads.
    pub source: u32,
    /// The rectangle of the source the draw reads.
    pub rect: RectI,
    /// The destination position of the source's rectangle.
    pub x: i32,
    /// The destination position of the source's rectangle.
    pub y: i32,
    /// The composite's opacity, `0..=255`.
    pub opacity: u8,
    /// The operation mode the composite uses.
    pub mode: i64,
    /// Whether the composite is the plain source-over.
    pub source_over: bool,
}

/// A polygon filled with one colour.
///
/// The fill is the plain one the rasterizer draws: the colour is composited
/// over the destination with the colour's own alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct FillDraw {
    /// The polygon's points, in destination pixels.
    pub points: Vec<(f64, f64)>,
    /// The colour the polygon is filled with, `[r, g, b, a]`.
    pub color: [u8; 4],
}

/// One step of a draw list.
#[derive(Clone, Debug, PartialEq)]
pub enum DrawOp {
    /// An affine textured quad composited onto the destination.
    Image(ImageDraw),
    /// A source rectangle composited onto the destination at a position.
    Composite(CompositeDraw),
    /// A polygon filled with one colour.
    Fill(FillDraw),
    /// A draw confined to a rectangle of the destination.
    ///
    /// The rectangle is a half-open `[x0, x1) x [y0, y1)` region in the
    /// destination's own pixels, and the draw reaches the pixels inside it
    /// alone. The pixels outside keep what they hold.
    Clipped {
        /// The rectangle of the destination the draw is confined to.
        clip: RectI,
        /// The draw the rectangle confines.
        draw: Box<DrawOp>,
    },
}

impl DrawOp {
    /// The source the draw reads, or `None` for a fill.
    pub fn source(&self) -> Option<u32> {
        match self {
            Self::Image(draw) => Some(draw.source),
            Self::Composite(draw) => Some(draw.source),
            Self::Fill(_) => None,
            Self::Clipped { draw, .. } => draw.source(),
        }
    }

    /// The rectangle of the destination the draw is confined to, or `None`
    /// when the draw reaches every pixel it covers.
    pub fn clip(&self) -> Option<RectI> {
        match self {
            Self::Image(_) | Self::Composite(_) | Self::Fill(_) => None,
            Self::Clipped { clip, .. } => Some(*clip),
        }
    }
}

/// The sources a draw list reads, by id.
pub type DrawSources = Map<u32, Arc<BitmapState>>;

/// Draws a list of draw operations onto `dst`, in order.
///
/// The list is drawn the way the calls it replaces drew: an affine textured
/// quad is placed by its own map and composited with its own opacity and
/// blend, a source rectangle is composited at its own position, and a polygon
/// is filled with its own colour. A draw whose source is missing is skipped:
/// the source was released before the list was drawn.
pub fn draw_ops(dst: &mut BitmapState, ops: &[DrawOp], sources: &DrawSources) {
    for op in ops {
        match op {
            DrawOp::Image(draw) => {
                let Some(source) = sources.get(&draw.source) else {
                    continue;
                };
                draw_image(dst, draw, source);
            }
            DrawOp::Composite(draw) => {
                let Some(source) = sources.get(&draw.source) else {
                    continue;
                };
                operate_rect(
                    dst,
                    draw.x,
                    draw.y,
                    BlitSource {
                        bitmap: source,
                        rect: draw.rect,
                    },
                    BlitOptions {
                        mode: draw.mode,
                        opa: draw.opacity,
                        treat_as_opaque: false,
                        hold_alpha: false,
                        source_over: draw.source_over,
                    },
                );
            }
            DrawOp::Fill(draw) => {
                crate::raster::fill_polygon(dst, &draw.points, draw.color);
            }
            DrawOp::Clipped { clip, draw } => {
                draw_clipped_op(dst, *clip, draw, sources);
            }
        }
    }
}

/// Draws one draw confined to a rectangle of the destination.
///
/// The rectangle holds the pixels the draw reaches: the pixels outside it
/// keep what they hold. A draw that is already confined is drawn inside the
/// narrower of the two rectangles.
fn draw_clipped_op(dst: &mut BitmapState, clip: RectI, op: &DrawOp, sources: &DrawSources) {
    match op {
        DrawOp::Image(draw) => {
            let Some(source) = sources.get(&draw.source) else {
                return;
            };
            draw_image_clipped(dst, draw, source, Some(clip));
        }
        DrawOp::Composite(draw) => {
            let Some(source) = sources.get(&draw.source) else {
                return;
            };
            operate_rect_clipped(
                dst,
                draw.x,
                draw.y,
                BlitSource {
                    bitmap: source,
                    rect: draw.rect,
                },
                BlitOptions {
                    mode: draw.mode,
                    opa: draw.opacity,
                    treat_as_opaque: false,
                    hold_alpha: false,
                    source_over: draw.source_over,
                },
                Some(clip),
            );
        }
        DrawOp::Fill(draw) => {
            crate::raster::fill_polygon_clipped(dst, &draw.points, draw.color, Some(clip));
        }
        DrawOp::Clipped { clip: inner, draw } => {
            let Some(narrower) = intersect_rect(clip, *inner) else {
                return;
            };
            draw_clipped_op(dst, narrower, draw, sources);
        }
    }
}

/// Draws one affine textured quad onto `dst`.
///
/// An axis-aligned, unit-scale, whole-pixel placement maps source texels onto
/// destination pixels one to one, so it takes the direct blit path. Every
/// other placement keeps the inverse-mapped affine resampler.
pub fn draw_image(dst: &mut BitmapState, draw: &ImageDraw, source: &BitmapState) {
    draw_image_clipped(dst, draw, source, None);
}

/// [`draw_image`] confined to a rectangle of the destination.
///
/// The rectangle holds the pixels the draw reaches: the pixels outside it
/// keep what they hold.
fn draw_image_clipped(
    dst: &mut BitmapState,
    draw: &ImageDraw,
    source: &BitmapState,
    clip: Option<RectI>,
) {
    let width = draw.rect.2 - draw.rect.0;
    let height = draw.rect.3 - draw.rect.1;
    if let Some((x, y)) = unit_axis_aligned_origin(draw.corners, width, height) {
        // The unit axis-aligned placement blends with the draw's operation
        // mode, so the same kernel as the affine pass applies.
        operate_rect_clipped(
            dst,
            x,
            y,
            BlitSource {
                bitmap: source,
                rect: draw.rect,
            },
            BlitOptions {
                mode: draw.mode,
                opa: draw.opacity,
                treat_as_opaque: false,
                hold_alpha: false,
                source_over: draw.source_over,
            },
            clip,
        );
        return;
    }
    affine_blit_clipped(
        dst,
        AffineBlit {
            corners: draw.corners,
            // The nearest texel of the source is sampled.
            stretch_type: 0,
            clear: false,
            clear_color: [0, 0, 0, 0],
        },
        BlitSource {
            bitmap: source,
            rect: draw.rect,
        },
        BlitOptions {
            mode: draw.mode,
            opa: draw.opacity,
            treat_as_opaque: false,
            hold_alpha: false,
            source_over: draw.source_over,
        },
        clip_bounds(clip),
    );
}

/// The rectangle a draw is confined to, as the half-open pixel rectangle the
/// operations take. `None` means the whole destination, expressed as the
/// full `i32` range so the operation still clips to the bitmap's own
/// bounds.
fn clip_bounds(clip: Option<RectI>) -> RectI {
    clip.unwrap_or((i32::MIN, i32::MIN, i32::MAX, i32::MAX))
}

/// The destination origin of a unit-scale, axis-aligned, whole-pixel
/// placement, or `None` for a placement the affine resampler must handle.
fn unit_axis_aligned_origin(
    corners: [(f64, f64); 3],
    width: i32,
    height: i32,
) -> Option<(i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let [origin, right, down] = corners;
    // The quad spans exactly its own size, runs along the axes and starts on a
    // whole pixel.
    if right.0 - origin.0 != f64::from(width)
        || down.1 - origin.1 != f64::from(height)
        || right.1 != origin.1
        || down.0 != origin.0
        || origin.0.fract() != 0.0
        || origin.1.fract() != 0.0
    {
        return None;
    }
    let (x, y) = (origin.0, origin.1);
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&x)
        || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&y)
    {
        return None;
    }
    Some((x as i32, y as i32))
}

/// The render tree a draw list is drawn as.
///
/// The list is the generic form of a pose, and the tree is the generic form
/// the backend draws: an image draw is a textured quad placed by its own
/// affine map, a composite is a textured quad at its own position, and a fill
/// is a solid quad. The tree carries no layer properties, so a backend that
/// draws it draws the same picture the CPU pass draws.
///
/// A draw confined to a rectangle of the destination is a node that carries
/// the rectangle and holds the draw as its child: the rectangle is in the
/// node's own space, and the node's space is the destination's, so the
/// rectangle is the one the draw is confined to.
///
/// A draw whose source has no texture is not in the tree: the source was
/// released before the list was drawn. The draw's own order is the tree's
/// draw order, so the draws composite in the order the list names them.
pub fn draw_ops_scene(ops: &[DrawOp], textures: &Map<u32, Texture>) -> RenderScene {
    let mut scene = RenderScene::with_root_node();
    let root = scene.root;
    for op in ops {
        let (clip, draw) = confined_draw(op);
        let Some(node) = draw_op_node(draw, textures) else {
            continue;
        };
        let id = match clip {
            Some(clip) => {
                // The node that carries the rectangle holds the draw as its
                // child, so the rectangle confines the draw and the pixels
                // the draw's own subtree reaches.
                let container = RenderNode {
                    content: RenderContent::None,
                    dst: RectF::new(0.0, 0.0, 1.0, 1.0),
                    clip: Some(Clip::Rect(clip_rect_f(clip))),
                    ..RenderNode::default()
                };
                let container_id = scene.push(container);
                let child_id = scene.push(node);
                if let Some(parent) = scene.node_mut(container_id) {
                    parent.children.push(child_id);
                }
                container_id
            }
            None => scene.push(node),
        };
        if let Some(parent) = scene.node_mut(root) {
            parent.children.push(id);
        }
    }
    scene
}

/// The rectangle a draw is confined to and the draw itself.
///
/// A draw that is confined twice is confined to the narrower of the two
/// rectangles, and an empty intersection confines it to nothing: the tree
/// carries one rectangle, and the CPU pass draws the same pixels.
fn confined_draw(op: &DrawOp) -> (Option<RectI>, &DrawOp) {
    match op {
        DrawOp::Clipped { clip, draw } => {
            let (inner, draw) = confined_draw(draw);
            let clip = match inner {
                Some(inner) => intersect_rect(*clip, inner).unwrap_or((0, 0, 0, 0)),
                None => *clip,
            };
            (Some(clip), draw)
        }
        _ => (None, op),
    }
}

/// The node a draw is drawn as, or `None` when the draw is not drawn.
fn draw_op_node(op: &DrawOp, textures: &Map<u32, Texture>) -> Option<RenderNode> {
    match op {
        DrawOp::Image(draw) => {
            let texture = textures.get(&draw.source)?;
            let blend = draw_blend(draw.mode, draw.source_over)?;
            Some(RenderNode {
                content: RenderContent::Texture(texture.clone()),
                src: source_region(draw.rect),
                dst: RectF::new(0.0, 0.0, 1.0, 1.0),
                affine: Some(affine_from_corners(draw.corners)),
                opacity: f32::from(draw.opacity) / 255.0,
                blend,
                ..RenderNode::default()
            })
        }
        DrawOp::Composite(draw) => {
            let texture = textures.get(&draw.source)?;
            let blend = draw_blend(draw.mode, draw.source_over)?;
            let (x0, y0, x1, y1) = draw.rect;
            let (x, y) = (draw.x, draw.y);
            Some(RenderNode {
                content: RenderContent::Texture(texture.clone()),
                src: source_region(draw.rect),
                dst: RectF::new(x as f32, y as f32, (x1 - x0) as f32, (y1 - y0) as f32),
                opacity: f32::from(draw.opacity) / 255.0,
                blend,
                ..RenderNode::default()
            })
        }
        DrawOp::Fill(draw) => {
            let [origin, right, _corner, down] = draw.points.as_slice() else {
                return None;
            };
            Some(RenderNode {
                content: RenderContent::Solid([
                    f32::from(draw.color[0]),
                    f32::from(draw.color[1]),
                    f32::from(draw.color[2]),
                    f32::from(draw.color[3]) / 255.0,
                ]),
                dst: RectF::new(0.0, 0.0, 1.0, 1.0),
                affine: Some(affine_from_corners([*origin, *right, *down])),
                ..RenderNode::default()
            })
        }
        DrawOp::Clipped { .. } => {
            // A confined draw is peeled before the node is built, so the
            // draw a node is built from is never confined itself.
            None
        }
    }
}

/// The rectangle of the destination a draw is confined to, as the render
/// tree's clip.
fn clip_rect_f(clip: RectI) -> RectF {
    let (x0, y0, x1, y1) = clip;
    RectF::new(x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32)
}

/// The source rectangle of a draw, as the render tree's region.
///
/// The rectangle is the source's own sub-rectangle, so the tree samples the
/// texels the draw names. A rectangle that reaches outside the source is
/// clamped to it, so the tree never names a texel the source does not hold.
fn source_region(rect: RectI) -> PixelRegion {
    let (x0, y0, x1, y1) = rect;
    let (x0, y0) = (x0.max(0), y0.max(0));
    let (x1, y1) = (x1.max(x0), y1.max(y0));
    PixelRegion::from_min_max(x0 as u32, y0 as u32, x1 as u32, y1 as u32)
}

/// The affine that places the unit quad on the three corners.
///
/// The corners are the origin, the origin's neighbour on the first axis and
/// the origin's neighbour on the second, so the map is the one the CPU pass
/// uses: `x = tx + m11·u + m12·v` and `y = ty + m21·u + m22·v`. The map is
/// general, so a sheared placement is placed as it is.
fn affine_from_corners(corners: [(f64, f64); 3]) -> Affine2 {
    let [origin, right, down] = corners;
    Affine2 {
        m11: (right.0 - origin.0) as f32,
        m12: (down.0 - origin.0) as f32,
        m21: (right.1 - origin.1) as f32,
        m22: (down.1 - origin.1) as f32,
        tx: origin.0 as f32,
        ty: origin.1 as f32,
    }
}

/// The blend a draw composites with, in the render tree's vocabulary.
///
/// The plain source-over is the tree's own source-over. The operation modes
/// the motion player's nodes use map onto the tree's fixed-function modes;
/// the alpha face's source-over is the tree's source-over as well, because
/// the tree's composite is the tree's own: the tree does not divide the
/// colour by the resulting alpha.
///
/// A mode the tree has no blend for is `None`: the draw is not drawn, and
/// the caller reports it.
fn draw_blend(mode: i64, source_over: bool) -> Option<BlendMode> {
    if source_over {
        return Some(BlendMode::SourceOver);
    }
    match mode {
        2 => Some(BlendMode::SourceOver),
        14 => Some(BlendMode::Additive),
        15 => Some(BlendMode::Subtractive),
        16 => Some(BlendMode::Multiply),
        17 => Some(BlendMode::Screen),
        _ => None,
    }
}

/// The corner map, resampler and background of [`affine_blit`].
#[derive(Clone, Copy, Debug)]
pub struct AffineBlit {
    /// Destination coordinates the source rect's LT/RT/LB corners map to.
    pub corners: [(f64, f64); 3],
    /// Resampler selector.
    pub stretch_type: i64,
    /// Whether to fill the destination bounding box first.
    pub clear: bool,
    /// Colour written when `clear` is set.
    pub clear_color: [u8; 4],
}

/// `TVP_BB_COPY_MAIN`: copy the RGB plane only, holding the destination alpha
/// (the `CopyColor` operation).
pub const COPY_MAIN: u8 = 1;
/// `TVP_BB_COPY_MASK`: copy the alpha plane only, holding the destination RGB
/// (the `CopyMask` operation).
pub const COPY_MASK: u8 = 2;

/// Intersect `rect` with the bitmap's bounds, returning `None` when empty.
pub fn intersect(bitmap: &BitmapState, rect: RectI) -> Option<RectI> {
    let (x0, y0, x1, y1) = rect;
    let ix0 = x0.max(0);
    let iy0 = y0.max(0);
    let ix1 = x1.min(bitmap.width as i32);
    let iy1 = y1.min(bitmap.height as i32);
    (ix0 < ix1 && iy0 < iy1).then_some((ix0, iy0, ix1, iy1))
}

/// Intersect two half-open rectangles, returning `None` when empty.
pub fn intersect_rect(a: RectI, b: RectI) -> Option<RectI> {
    let r = (a.0.max(b.0), a.1.max(b.1), a.2.min(b.2), a.3.min(b.3));
    (r.0 < r.2 && r.1 < r.3).then_some(r)
}

/// A layer's `ClipRect` ([`Rect`]) as the half-open pixel rectangle the
/// operations here take. `None` means the whole image, expressed as the full
/// `i32` range so the operation still clips to the bitmap's own bounds.
pub fn clip_rect(clip: Option<Rect>) -> RectI {
    match clip {
        Some(c) => (
            c.x,
            c.y,
            c.x.saturating_add(c.w as i32),
            c.y.saturating_add(c.h as i32),
        ),
        None => (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
    }
}

/// The per-channel color blend shared by the `_d`/`_a` constant-color
/// routines: `d + ((s - d) * alpha >> 8)` with an arithmetic (flooring)
/// shift, matching the C unsigned-shift trick.
fn blend_channel(d: u8, s: u8, alpha: u8) -> u8 {
    let out = i32::from(d) + (((i32::from(s) - i32::from(d)) * i32::from(alpha)) >> 8);
    out.clamp(0, 255) as u8
}

/// Whether a bitmap's buffer holds every pixel its declared size names.
///
/// A bitmap can carry a size with no pixels behind it: a decode that has not
/// landed keeps the probed size and an empty buffer, and a blank image that
/// could not be allocated leaves the same state. The pixel primitives treat
/// such a bitmap as empty: they read the miss value and write nothing, so a
/// declared size can never index past the buffer.
fn pixels_present(bitmap: &BitmapState) -> bool {
    (bitmap.width as usize)
        .checked_mul(bitmap.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .is_some_and(|bytes| bytes <= bitmap.rgba.len())
}

/// Whether `bitmap` may take part in `operation`, reporting a declared size
/// its buffer does not cover.
///
/// The report is issued once for the operation, not once for every pixel it
/// would have touched.
fn pixels_usable(bitmap: &BitmapState, operation: &str) -> bool {
    if pixels_present(bitmap) {
        return true;
    }
    log::error!(
        "engine.scene: {operation} met a {}x{} bitmap holding {} pixel bytes; the operation is skipped",
        bitmap.width,
        bitmap.height,
        bitmap.rgba.len()
    );
    false
}

fn write_pixel(bitmap: &mut BitmapState, x: i32, y: i32, rgba: [u8; 4]) {
    if let Some(i) = bitmap.pixel_offset(x as u32, y as u32)
        && let Some(pixel) = bitmap.rgba.get_mut(i..i + 4)
    {
        pixel.copy_from_slice(&rgba);
    }
}

/// The pixel at `(x, y)`, or the transparent miss value when the bitmap holds
/// no pixel there.
fn read_pixel(bitmap: &BitmapState, x: i32, y: i32) -> [u8; 4] {
    let Some(i) = bitmap.pixel_offset(x as u32, y as u32) else {
        return [0, 0, 0, 0];
    };
    match bitmap.rgba.get(i..i + 4) {
        Some(pixel) => [pixel[0], pixel[1], pixel[2], pixel[3]],
        None => [0, 0, 0, 0],
    }
}

/// Clamp a `u32` pixel dimension to a non-negative `i32` (a plain `as i32`
/// would wrap for sizes above `i32::MAX`).
fn dim_i32(v: u32) -> i32 {
    v.min(i32::MAX as u32) as i32
}

/// The number of bytes one row of a clipped rectangle holds.
///
/// The rectangle comes from [`intersect`], so it lies inside the bitmap's
/// own bounds and every one of its rows holds the same number of bytes.
fn row_bytes(rect: RectI) -> Option<usize> {
    let width = i64::from(rect.2).checked_sub(i64::from(rect.0))?;
    let width = usize::try_from(width).ok()?;
    width.checked_mul(4)
}

/// Walks the rows of a clipped rectangle of a bitmap and hands each row's
/// bytes to the operation.
///
/// A row is the rectangle's own columns of the bitmap's row, as a byte
/// slice. The operation reads and writes the bytes alone: no pixel offset is
/// computed and no bounds are checked per pixel.
///
/// The rectangle comes from [`intersect`], so it lies inside the bitmap's
/// own bounds and every row of it holds [`row_bytes`] bytes.
fn walk_rows(bitmap: &mut BitmapState, rect: RectI, mut row: impl FnMut(&mut [u8])) {
    let Some(bytes) = row_bytes(rect) else {
        return;
    };
    let Some(pitch) = usize::try_from(bitmap.width)
        .ok()
        .and_then(|width| width.checked_mul(4))
    else {
        return;
    };
    let Some(left) = usize::try_from(rect.0)
        .ok()
        .and_then(|column| column.checked_mul(4))
    else {
        return;
    };
    for y in rect.1..rect.3 {
        let Ok(index) = usize::try_from(y) else {
            continue;
        };
        let Some(start) = index
            .checked_mul(pitch)
            .and_then(|row| row.checked_add(left))
        else {
            continue;
        };
        let Some(end) = start.checked_add(bytes) else {
            continue;
        };
        let Some(destination) = bitmap.rgba.get_mut(start..end) else {
            continue;
        };
        row(destination);
    }
}

/// Fills a clipped rectangle with one constant pixel.
///
/// The constant is one pixel repeated, so a row of the rectangle is one
/// pattern and the fill copies that pattern into every row: a canvas-wide
/// fill runs at the copy's speed and not at the per-pixel store's.
fn fill_constant(bitmap: &mut BitmapState, rect: RectI, rgba: [u8; 4]) {
    let Some(bytes) = row_bytes(rect) else {
        return;
    };
    let mut pattern = vec![0u8; bytes];
    for pixel in pattern.as_chunks_mut::<4>().0 {
        pixel.copy_from_slice(&rgba);
    }
    walk_rows(bitmap, rect, |row| {
        // The pattern holds one row of the rectangle's pixels, and the row
        // holds the same number of bytes, so the copy fills it exactly.
        row.copy_from_slice(&pattern);
    });
}

/// `FillColorOnAlpha`: source-over a constant color that **considers the
/// destination alpha**.
///
/// `color` is straight RGBA. `opa` semantics follow `ColorRect`:
/// * `opa <= 0` does nothing,
/// * `opa >= 255` writes the RGB with a forced `255` alpha (`FillARGB`),
/// * otherwise RGB is blended with the destination's effective opacity while
///   the output alpha is the negative-multiplication table's entry for the
///   opacity and the destination's alpha,
///   `255 - (255 - dst_a) * (255 - opa) / 255`.
pub fn fill_color_on_alpha(bitmap: &mut BitmapState, rect: RectI, color: [u8; 4], opa: i32) {
    if opa <= 0 {
        return;
    }
    if !pixels_usable(bitmap, "fillColorOnAlpha") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    if opa >= 255 {
        // The full opacity is one constant pixel over the whole rectangle.
        fill_constant(bitmap, clipped, [color[0], color[1], color[2], 255]);
    } else {
        let opa = opa as usize;
        let tables = blend_tables();
        let row_opacity = &tables.opacity_on_opacity[opa << 8..][..256];
        let row_neg = &tables.negative_mul[opa << 8..][..256];
        walk_rows(bitmap, clipped, |row| {
            for pixel in row.as_chunks_mut::<4>().0 {
                let da = pixel[3] as usize;
                let alpha = row_opacity[da];
                let out_a = row_neg[da];
                pixel[0] = blend_channel(pixel[0], color[0], alpha);
                pixel[1] = blend_channel(pixel[1], color[1], alpha);
                pixel[2] = blend_channel(pixel[2], color[2], alpha);
                pixel[3] = out_a;
            }
        });
    }
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// Saturating per-channel addition of packed 8-bit values (four lanes packed
/// into `a`/`b`), without carry propagation between lanes.
///
/// The word arithmetic wraps like the C's 32-bit unsigned lanes, so a word
/// whose alpha lane is set does not overflow.
fn saturated_add(a: u32, b: u32) -> u32 {
    let mut tmp = (a & b).wrapping_add(((a ^ b) >> 1) & 0x7f7f_7f7f) & 0x8080_8080;
    tmp = tmp.wrapping_shl(1).wrapping_sub(tmp >> 7);
    a.wrapping_add(b).wrapping_sub(tmp) | tmp
}

/// `FillColorOnAddAlpha`: additive-alpha (premultiplied) fill.
///
/// The full opacity is the plain ARGB fill, on this face as well: the
/// colour is written as it is and the alpha is 255.
pub fn fill_color_on_add_alpha(bitmap: &mut BitmapState, rect: RectI, color: [u8; 4], opa: i32) {
    if opa <= 0 {
        return;
    }
    if !pixels_usable(bitmap, "fillColorOnAddAlpha") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    if opa >= 255 {
        // The full opacity is one constant pixel over the whole rectangle.
        fill_constant(bitmap, clipped, [color[0], color[1], color[2], 255]);
    } else {
        let opa = opa.min(255) as u32;
        // Scale each RGB channel by `(channel * opa) >> 8`.
        let src = (((color[0] as u32 * opa) >> 8) << 16)
            | (((color[1] as u32 * opa) >> 8) << 8)
            | ((color[2] as u32 * opa) >> 8);
        let opa_inv = opa ^ 0xff;
        walk_rows(bitmap, clipped, |row| {
            for pixel in row.as_chunks_mut::<4>().0 {
                let mut dest = (u32::from(pixel[3]) << 24)
                    | (u32::from(pixel[0]) << 16)
                    | (u32::from(pixel[1]) << 8)
                    | u32::from(pixel[2]);
                let mut dopa = dest >> 24;
                dopa = dopa + opa - ((dopa * opa) >> 8);
                dopa -= dopa >> 8;
                let scaled = ((((dest & 0x00ff_00ff) * opa_inv) >> 8) & 0x00ff_00ff)
                    + ((((dest & 0x0000_ff00) * opa_inv) >> 8) & 0x0000_ff00);
                dest = (dopa << 24) + saturated_add(scaled, src);
                pixel[0] = ((dest >> 16) & 0xff) as u8;
                pixel[1] = ((dest >> 8) & 0xff) as u8;
                pixel[2] = (dest & 0xff) as u8;
                pixel[3] = ((dest >> 24) & 0xff) as u8;
            }
        });
    }
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// `FillColor`: set the RGB to `color` while **holding the destination
/// alpha**. `opa` 0 does nothing; `255` replaces RGB; otherwise the channels
/// blend as `(d * (255 - opa) + s * opa) >> 8`.
pub fn fill_color_hold_alpha(bitmap: &mut BitmapState, rect: RectI, color: [u8; 4], opa: i32) {
    if opa <= 0 {
        return;
    }
    if !pixels_usable(bitmap, "fillColor") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    let opa = opa.min(255) as u32;
    if opa == 255 {
        walk_rows(bitmap, clipped, |row| {
            for pixel in row.as_chunks_mut::<4>().0 {
                pixel[0] = color[0];
                pixel[1] = color[1];
                pixel[2] = color[2];
            }
        });
    } else {
        let inv = 255 - opa;
        let mut lut_r = [0u8; 256];
        let mut lut_g = [0u8; 256];
        let mut lut_b = [0u8; 256];
        let cr = u32::from(color[0]) * opa;
        let cg = u32::from(color[1]) * opa;
        let cb = u32::from(color[2]) * opa;
        for d in 0..256u32 {
            let d_inv = d * inv;
            lut_r[d as usize] = (((d_inv + cr) >> 8) & 0xff) as u8;
            lut_g[d as usize] = (((d_inv + cg) >> 8) & 0xff) as u8;
            lut_b[d as usize] = (((d_inv + cb) >> 8) & 0xff) as u8;
        }
        walk_rows(bitmap, clipped, |row| {
            for pixel in row.as_chunks_mut::<4>().0 {
                pixel[0] = lut_r[pixel[0] as usize];
                pixel[1] = lut_g[pixel[1] as usize];
                pixel[2] = lut_b[pixel[2] as usize];
            }
        });
    }
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// `FillMask`: replace the alpha channel with `value`, holding the RGB. In
/// this engine the alpha channel *is* the mask plane.
pub fn fill_mask(bitmap: &mut BitmapState, rect: RectI, value: u8) {
    if !pixels_usable(bitmap, "fillMask") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            pixel[3] = value;
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// `RemoveConstOpacity`: multiply the alpha by `255 - level` and keep the
/// low byte of the product, so the alpha left is
/// `(alpha * (255 - level)) & 0xff`. `level <= 0` does nothing, `level >= 255`
/// clears the alpha.
pub fn remove_const_opacity(bitmap: &mut BitmapState, rect: RectI, level: i32) {
    if level <= 0 {
        return;
    }
    if !pixels_usable(bitmap, "removeConstOpacity") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    let strength = 255 - level.min(255) as u32;
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            let alpha = (u32::from(pixel[3]) * strength) & 0xff;
            pixel[3] = alpha as u8;
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// RGB → HSL with the byte ranges used by `layerExImage` (`H`, `S`, `L`
/// are all 0..=255, `H` is 0..=255 ≈ 0..=360°).
fn hue_to_rgb(n1: f32, n2: f32, mut hue: f32) -> f32 {
    if hue > 360.0 {
        hue -= 360.0;
    } else if hue < 0.0 {
        hue += 360.0;
    }
    if hue < 60.0 {
        n1 + (n2 - n1) * hue / 60.0
    } else if hue < 180.0 {
        n2
    } else if hue < 240.0 {
        n1 + (n2 - n1) * (240.0 - hue) / 60.0
    } else {
        n1
    }
}

/// HSL → RGB (the `layerExImage` byte-packed variant).
fn hsl_to_rgb(h: u8, s: u8, l: u8) -> (u8, u8, u8) {
    let h = f32::from(h) * 360.0 / 255.0;
    let s = f32::from(s) / 255.0;
    let l = f32::from(l) / 255.0;
    let m2 = if l <= 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let m1 = 2.0 * l - m2;
    if s == 0.0 {
        let v = (l * 255.0) as u8;
        (v, v, v)
    } else {
        (
            (hue_to_rgb(m1, m2, h + 120.0) * 255.0) as u8,
            (hue_to_rgb(m1, m2, h) * 255.0) as u8,
            (hue_to_rgb(m1, m2, h - 120.0) * 255.0) as u8,
        )
    }
}

/// `layerExImage::colorize(hue, sat, blend)` — replace/reblend the hue and
/// saturation while preserving lightness. Operates in place on the
/// already-clipped region.
pub fn colorize(bitmap: &mut BitmapState, rect: RectI, hue: i32, sat: i32, blend: f64) {
    if !pixels_usable(bitmap, "colorize") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    let blend = blend.clamp(0.0, 1.0);
    let a0 = (256.0 * blend) as i32;
    let a1 = 256 - a0;
    let full = blend > 0.999;
    // `hue` and `sat` are constant across the rectangle, and `rgb_to_hsl` only
    // contributes its 8-bit lightness `l`, so a 256-entry LUT replaces both
    // `rgb_to_hsl` and `hsl_to_rgb` in the pixel loop.
    let mut lut = [[0u8; 3]; 256];
    let h_u8 = hue as u8;
    let s_u8 = sat as u8;
    for (l, entry) in lut.iter_mut().enumerate() {
        let (r, g, b) = hsl_to_rgb(h_u8, s_u8, l as u8);
        *entry = [r, g, b];
    }
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            let r = u32::from(pixel[0]);
            let g = u32::from(pixel[1]);
            let b = u32::from(pixel[2]);
            let c_max = r.max(g).max(b);
            let c_min = r.min(g).min(b);
            let l = (((c_max + c_min) * 255 + 255) / 510) as usize;
            let [hr, hg, hb] = lut[l];
            if full {
                pixel[0] = hr;
                pixel[1] = hg;
                pixel[2] = hb;
            } else {
                pixel[0] = ((i32::from(hr) * a0 + i32::from(pixel[0]) * a1) >> 8) as u8;
                pixel[1] = ((i32::from(hg) * a0 + i32::from(pixel[1]) * a1) >> 8) as u8;
                pixel[2] = ((i32::from(hb) * a0 + i32::from(pixel[2]) * a1) >> 8) as u8;
            }
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// SplitMix64 finalizer: spreads the caller's seed bits into a 32-bit seed.
fn mix64(mut x: u64) -> u32 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x as u32
}

/// `layerExImage::noise(level)` — add `±level/2` uniform noise to each RGB
/// channel, holding alpha. Operates in place on the clipped region.
///
/// `seed` drives the generator instead of process-wide random state: the
/// caller, which owns the state, passes a fresh value per call. The same
/// `seed` reproduces the same noise.
pub fn noise(bitmap: &mut BitmapState, rect: RectI, level: i32, seed: u64) {
    if level <= 0 {
        return;
    }
    if !pixels_usable(bitmap, "noise") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    let mut rng_state = mix64(seed);
    let level_f32 = level as f32;
    let scale = level_f32 / (1u32 << 24) as f32;
    let half_level = 0.5 * level_f32;
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            let mut x = rng_state;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n0 = ((x >> 8) as f32 * scale - half_level) as i32;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n1 = ((x >> 8) as f32 * scale - half_level) as i32;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n2 = ((x >> 8) as f32 * scale - half_level) as i32;
            rng_state = x;
            pixel[0] = (i32::from(pixel[0]) + n0).clamp(0, 255) as u8;
            pixel[1] = (i32::from(pixel[1]) + n1).clamp(0, 255) as u8;
            pixel[2] = (i32::from(pixel[2]) + n2).clamp(0, 255) as u8;
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// `CopyRect(dx, dy, src, sx, sy, sw, sh)` — copy a source region
/// (`src_rect` = `[sx, sy, sx+sw, sy+sh)`) to `(dx, dy)` on `dst`, clipping
/// against both bitmaps.
pub fn blit_copy(dst: &mut BitmapState, dx: i32, dy: i32, src: &BitmapState, src_rect: RectI) {
    blit_copy_clipped(
        dst,
        dx,
        dy,
        src,
        src_rect,
        (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
    );
}

/// [`blit_copy`] additionally clipped against a layer `ClipRect`.
pub fn blit_copy_clipped(
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    src: &BitmapState,
    src_rect: RectI,
    clip: RectI,
) {
    let Some(in_bounds) = intersect(
        dst,
        (
            dx,
            dy,
            dx.saturating_add(src_rect.2.saturating_sub(src_rect.0)),
            dy.saturating_add(src_rect.3.saturating_sub(src_rect.1)),
        ),
    ) else {
        return;
    };
    let Some(dest_clip) = intersect_rect(in_bounds, clip) else {
        return;
    };
    if src.width == 0 || src.height == 0 {
        return;
    }
    if !pixels_usable(dst, "copyRect") || !pixels_usable(src, "copyRect") {
        return;
    }
    // A rectangle whose source rows are all in bounds is a row copy, not a
    // per-pixel read/write walk. The bytes are identical; the row copy is the
    // path the full-screen UI copies take.
    if copy_rows_within(dst, dest_clip, src, src_rect, dx, dy) {
        return;
    }
    for y in dest_clip.1..dest_clip.3 {
        for x in dest_clip.0..dest_clip.2 {
            let sx = src_rect.0 + (x - dx);
            let sy = src_rect.1 + (y - dy);
            if sx < 0 || sy < 0 || sx as u32 >= src.width || sy as u32 >= src.height {
                continue;
            }
            let color = read_pixel(src, sx, sy);
            write_pixel(dst, x, y, color);
        }
    }
    // The pass wrote inside the clipped destination rectangle only, so the
    // upload needs that rectangle and not the whole bitmap.
    dst.mark_dirty_rect(clipped_region(dest_clip));
}

/// Copy the destination rectangle from the matching source rows when every
/// source row is inside the source bitmap. Returns whether the row copy ran; a
/// partial source row keeps the per-pixel path that skips out-of-bounds texels.
fn copy_rows_within(
    dst: &mut BitmapState,
    dest: RectI,
    src: &BitmapState,
    src_rect: RectI,
    dx: i32,
    dy: i32,
) -> bool {
    let width = i64::from(dest.2) - i64::from(dest.0);
    let rows = i64::from(dest.3) - i64::from(dest.1);
    let src_left = i64::from(src_rect.0) + i64::from(dest.0) - i64::from(dx);
    let src_top = i64::from(src_rect.1) + i64::from(dest.1) - i64::from(dy);
    if width <= 0
        || rows <= 0
        || src_left < 0
        || src_top < 0
        || src_left + width > i64::from(src.width)
        || src_top + rows > i64::from(src.height)
    {
        return false;
    }
    let (Ok(width), Ok(rows), Ok(src_left), Ok(src_top)) = (
        usize::try_from(width),
        usize::try_from(rows),
        usize::try_from(src_left),
        usize::try_from(src_top),
    ) else {
        return false;
    };
    let (Some(row_bytes), Some(src_pitch), Some(dst_pitch)) = (
        width.checked_mul(4),
        usize::try_from(src.width)
            .ok()
            .and_then(|w| w.checked_mul(4)),
        usize::try_from(dst.width)
            .ok()
            .and_then(|w| w.checked_mul(4)),
    ) else {
        return false;
    };
    let Some(src_x) = src_left.checked_mul(4) else {
        return false;
    };
    let Some(dst_x) = usize::try_from(dest.0).ok().and_then(|x| x.checked_mul(4)) else {
        return false;
    };
    let Ok(dst_y) = usize::try_from(dest.1) else {
        return false;
    };
    for row in 0..rows {
        let Some(source_start) = (src_top + row)
            .checked_mul(src_pitch)
            .and_then(|start| start.checked_add(src_x))
        else {
            return false;
        };
        let Some(source_end) = source_start.checked_add(row_bytes) else {
            return false;
        };
        let Some(dest_start) = (dst_y + row)
            .checked_mul(dst_pitch)
            .and_then(|start| start.checked_add(dst_x))
        else {
            return false;
        };
        let Some(dest_end) = dest_start.checked_add(row_bytes) else {
            return false;
        };
        let (Some(source), Some(target)) = (
            src.rgba.get(source_start..source_end),
            dst.rgba.get_mut(dest_start..dest_end),
        ) else {
            return false;
        };
        target.copy_from_slice(source);
    }
    dst.mark_dirty_rect(clipped_region(dest));
    true
}

/// `Blt` source-over: composite `src[src_rect]` onto `dst` at `(dx, dy)`,
/// clipping the destination both to the bitmap and to the layer's `clip`
/// rect. Each pixel is blended with the straight-alpha source-over math
/// ([`blend_pixel`]); `opa` scales the source alpha.
///
/// This is the pixel work behind `Layer.copyRect` and, with a different
/// `mode`, `operateRect`.
pub fn blit_over(
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    source: BlitSource<'_>,
    clip: RectI,
    options: BlitOptions,
) {
    let BlitSource {
        bitmap: src,
        rect: src_rect,
    } = source;
    let BlitOptions { opa, .. } = options;
    let sw = src_rect.2.saturating_sub(src_rect.0);
    let sh = src_rect.3.saturating_sub(src_rect.1);
    if sw <= 0 || sh <= 0 || opa == 0 || src.width == 0 || src.height == 0 {
        return;
    }
    if !pixels_usable(dst, "blt") || !pixels_usable(src, "blt") {
        return;
    }
    let Some(in_bounds) = intersect(dst, (dx, dy, dx.saturating_add(sw), dy.saturating_add(sh)))
    else {
        return;
    };
    let Some(dc) = intersect_rect(in_bounds, clip) else {
        return;
    };
    let rows = (dc.3 - dc.1) as usize;
    let columns = (dc.2 - dc.0) as usize;
    let threads = affine_thread_count(rows, columns);
    let row_bytes = match usize::try_from(dst.width)
        .ok()
        .and_then(|w| w.checked_mul(4))
    {
        Some(width) => width,
        None => return,
    };
    let band_start = (dc.1 as usize).saturating_mul(row_bytes);
    let band_len = rows.saturating_mul(row_bytes);
    let Some(band) = dst
        .rgba
        .get_mut(band_start..band_start.saturating_add(band_len))
    else {
        return;
    };
    if threads <= 1 {
        blit_over_band(
            band,
            dc.1,
            dst.width as i32,
            BlitOverArea { clip: dc, dx, dy },
            BlitSource {
                bitmap: src,
                rect: src_rect,
            },
            options,
        );
    } else {
        let rows_per_band = rows.div_ceil(threads);
        let chunk_bytes = rows_per_band.saturating_mul(row_bytes);
        let chunks: Vec<&mut [u8]> = band.chunks_mut(chunk_bytes).collect();
        let dst_width = dst.width as i32;
        std::thread::scope(|scope| {
            for (index, chunk) in chunks.into_iter().enumerate() {
                let first_row = dc.1 + (index * rows_per_band) as i32;
                scope.spawn(move || {
                    blit_over_band(
                        chunk,
                        first_row,
                        dst_width,
                        BlitOverArea { clip: dc, dx, dy },
                        BlitSource {
                            bitmap: src,
                            rect: src_rect,
                        },
                        options,
                    );
                });
            }
        });
    }
    // The pass wrote inside the clipped destination rectangle only, so the
    // upload needs that rectangle and not the whole bitmap.
    dst.mark_dirty_rect(clipped_region(dc));
}

/// The destination window of one [`blit_over`] call: the clipped rectangle
/// plus the source placement.
#[derive(Clone, Copy)]
struct BlitOverArea {
    /// Clipped destination rectangle the pass writes inside.
    clip: RectI,
    /// Source origin on the destination.
    dx: i32,
    /// Source origin on the destination.
    dy: i32,
}

/// One contiguous band of destination rows for [`blit_over`].
///
/// A band owns whole rows, so the pixel loop can address its destination row
/// directly instead of resolving a scene offset per pixel. The parallel pass
/// splits the clipped rows into bands and runs this function per band.
fn blit_over_band(
    band: &mut [u8],
    first_row: i32,
    dst_width: i32,
    area: BlitOverArea,
    source: BlitSource<'_>,
    options: BlitOptions,
) {
    let BlitSource {
        bitmap: src,
        rect: src_rect,
    } = source;
    let BlitOptions {
        opa,
        treat_as_opaque,
        hold_alpha,
        ..
    } = options;
    let (x0, x1) = (area.clip.0, area.clip.2);
    let (dx, dy) = (area.dx, area.dy);
    let (Ok(dst_width), Ok(src_width), Ok(src_height)) = (
        usize::try_from(dst_width),
        usize::try_from(src.width),
        usize::try_from(src.height),
    ) else {
        return;
    };
    let (Some(dst_pitch), Some(src_pitch)) = (dst_width.checked_mul(4), src_width.checked_mul(4))
    else {
        return;
    };
    for (row_index, row) in band.chunks_mut(dst_pitch).enumerate() {
        let Ok(row_index) = i32::try_from(row_index) else {
            break;
        };
        let y = first_row.saturating_add(row_index);
        let sy = src_rect.1.saturating_add(y.saturating_sub(dy));
        let Ok(sy) = usize::try_from(sy) else {
            continue;
        };
        if sy >= src_height {
            continue;
        }
        let columns = usize::try_from(x1.saturating_sub(x0)).ok();
        let source_x = usize::try_from(src_rect.0.saturating_add(x0.saturating_sub(dx))).ok();
        let dest_x = usize::try_from(x0).ok();
        if let (Some(columns), Some(source_x), Some(dest_x)) = (columns, source_x, dest_x)
            && source_x.saturating_add(columns) <= src_width
            && let (Some(source_start), Some(dest_start), Some(len)) = (
                sy.checked_mul(src_pitch)
                    .and_then(|row| row.checked_add(source_x.checked_mul(4)?)),
                dest_x.checked_mul(4),
                columns.checked_mul(4),
            )
            && let (Some(source), Some(destination)) = (
                src.rgba.get(source_start..source_start.saturating_add(len)),
                row.get_mut(dest_start..dest_start.saturating_add(len)),
            )
        {
            #[cfg(feature = "simd-experiment")]
            if opa == 255 && !treat_as_opaque && !hold_alpha {
                // An all-opaque row copies verbatim; the block-wise pass
                // handles the rows whose blocks are wholly opaque or wholly
                // transparent; a row with partial alpha is split into its
                // exact runs, and only the partial pixels are blended.
                if !crate::simd::copy_opaque_row(source, destination)
                    && !crate::simd::source_over_row(source, destination)
                {
                    source_over_runs(source, destination, opa);
                }
                continue;
            }
            for (src_px, dst_px) in source
                .as_chunks::<4>()
                .0
                .iter()
                .zip(destination.as_chunks_mut::<4>().0.iter_mut())
            {
                let mut color = *src_px;
                if treat_as_opaque {
                    color[3] = 255;
                }
                let old_alpha = dst_px[3];
                blend_pixel_at(dst_px, color, 255, opa);
                if hold_alpha {
                    dst_px[3] = old_alpha;
                }
            }
            continue;
        }
        for x in x0..x1 {
            let sx = src_rect.0.saturating_add(x.saturating_sub(dx));
            if sx < 0 || usize::try_from(sx).map_or(true, |sx| sx >= src_width) {
                continue;
            }
            let (Ok(sx), Ok(x)) = (usize::try_from(sx), usize::try_from(x)) else {
                continue;
            };
            let Some(source_start) = sy
                .checked_mul(src_pitch)
                .and_then(|row| row.checked_add(sx.checked_mul(4)?))
            else {
                continue;
            };
            let Some(source) = src.rgba.get(source_start..source_start.saturating_add(4)) else {
                continue;
            };
            let mut color = [source[0], source[1], source[2], source[3]];
            if treat_as_opaque {
                // `bmCopyOnAlpha`/`bmAlpha` treat the source as a fully
                // opaque image; the constant `opa` supplies the coverage.
                color[3] = 255;
            }
            let Some(dest_start) = x.checked_mul(4) else {
                continue;
            };
            let Some(destination) = row.get(dest_start..dest_start.saturating_add(4)) else {
                continue;
            };
            // `holdAlpha` suppresses the write to the destination alpha
            // channel entirely; capture it first so the composite math still
            // sees the real destination alpha.
            let old_alpha = destination[3];
            let mut pixel = [
                destination[0],
                destination[1],
                destination[2],
                destination[3],
            ];
            blend_pixel_at(&mut pixel, color, 255, opa);
            if hold_alpha {
                pixel[3] = old_alpha;
            }
            if let Some(destination) = row.get_mut(dest_start..dest_start.saturating_add(4)) {
                destination.copy_from_slice(&pixel);
            }
        }
    }
}

/// Copies the rectangle `dc` row by row when every destination row maps to
/// one contiguous source run. Returns false when the mapping needs the
/// per-pixel bounds checks, leaving the destination untouched for the caller's
/// scalar pass.
fn copy_plane_rows(
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    src: &BitmapState,
    src_rect: RectI,
    dc: RectI,
) -> bool {
    let (Some(columns), Some(rows)) = (
        usize::try_from(dc.2 - dc.0).ok(),
        usize::try_from(dc.3 - dc.1).ok(),
    ) else {
        return false;
    };
    if columns == 0 || rows == 0 {
        return false;
    }
    let (Some(offset_x), Some(offset_y)) = (dc.0.checked_sub(dx), dc.1.checked_sub(dy)) else {
        return false;
    };
    let (Some(src_x), Some(src_y)) = (
        src_rect.0.checked_add(offset_x),
        src_rect.1.checked_add(offset_y),
    ) else {
        return false;
    };
    if src_x < 0 || src_y < 0 {
        return false;
    }
    let (Ok(src_x), Ok(src_y), Ok(src_w), Ok(src_h), Ok(dst_w)) = (
        usize::try_from(src_x),
        usize::try_from(src_y),
        usize::try_from(src.width),
        usize::try_from(src.height),
        usize::try_from(dst.width),
    ) else {
        return false;
    };
    let (Some(end_x), Some(end_y)) = (src_x.checked_add(columns), src_y.checked_add(rows)) else {
        return false;
    };
    if end_x > src_w || end_y > src_h {
        return false;
    }
    let (Some(src_pitch), Some(dst_pitch), Some(row_bytes)) = (
        src_w.checked_mul(4),
        dst_w.checked_mul(4),
        columns.checked_mul(4),
    ) else {
        return false;
    };
    let (Ok(dst_x), Ok(dst_y)) = (usize::try_from(dc.0), usize::try_from(dc.1)) else {
        return false;
    };
    let (Some(src_x_bytes), Some(dst_x_bytes)) = (src_x.checked_mul(4), dst_x.checked_mul(4))
    else {
        return false;
    };
    // Reject a short buffer before writing any row, so a failure leaves the
    // destination to the caller's scalar pass unchanged.
    let (Some(last_src_start), Some(last_dst_start)) = (
        src_y
            .checked_add(rows - 1)
            .and_then(|y| y.checked_mul(src_pitch))
            .and_then(|start| start.checked_add(src_x_bytes)),
        dst_y
            .checked_add(rows - 1)
            .and_then(|y| y.checked_mul(dst_pitch))
            .and_then(|start| start.checked_add(dst_x_bytes)),
    ) else {
        return false;
    };
    let (Some(last_src_end), Some(last_dst_end)) = (
        last_src_start.checked_add(row_bytes),
        last_dst_start.checked_add(row_bytes),
    ) else {
        return false;
    };
    if last_src_end > src.rgba.len() || last_dst_end > dst.rgba.len() {
        return false;
    }
    for row in 0..rows {
        let (Some(src_start), Some(dst_start)) = (
            src_y
                .checked_add(row)
                .and_then(|y| y.checked_mul(src_pitch))
                .and_then(|start| start.checked_add(src_x_bytes)),
            dst_y
                .checked_add(row)
                .and_then(|y| y.checked_mul(dst_pitch))
                .and_then(|start| start.checked_add(dst_x_bytes)),
        ) else {
            return false;
        };
        let (Some(src_end), Some(dst_end)) = (
            src_start.checked_add(row_bytes),
            dst_start.checked_add(row_bytes),
        ) else {
            return false;
        };
        let (Some(src_row), Some(dst_row)) = (
            src.rgba.get(src_start..src_end),
            dst.rgba.get_mut(dst_start..dst_end),
        ) else {
            return false;
        };
        dst_row.copy_from_slice(src_row);
    }
    true
}

/// `CopyRect` with an explicit `plane` selection (`TVP_BB_COPY_MAIN` /
/// `TVP_BB_COPY_MASK`), the primitive behind `Layer.copyRect`.
///
/// * `COPY_MAIN` — `CopyColor`: destination RGB = source RGB, destination
///   alpha held.
/// * `COPY_MASK` — `CopyMask`: destination alpha = source alpha, destination
///   RGB held.
/// * `COPY_MAIN | COPY_MASK` — `Copy`: straight copy of the source rect,
///   including its alpha.
pub fn blit_plane(
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    src: &BitmapState,
    src_rect: RectI,
    clip: RectI,
    plane: u8,
) {
    if !pixels_usable(dst, "copyRect") || !pixels_usable(src, "copyRect") {
        return;
    }
    if plane & (COPY_MAIN | COPY_MASK) == (COPY_MAIN | COPY_MASK) {
        // `Copy` writes the source rect straight over the destination (RGB
        // *and* alpha), transparent source pixels included — NOT a source-over
        // blend. Games rely on this to make old pixels vanish when they redraw
        // over existing content (e.g. `system/album.tjs::drawCompleteNumber`
        // redraws the percentage digits over the previous frame; a blend
        // leaves the old strokes).
        let sw = src_rect.2.saturating_sub(src_rect.0);
        let sh = src_rect.3.saturating_sub(src_rect.1);
        if sw <= 0 || sh <= 0 || src.width == 0 || src.height == 0 {
            return;
        }
        let Some(in_bounds) =
            intersect(dst, (dx, dy, dx.saturating_add(sw), dy.saturating_add(sh)))
        else {
            return;
        };
        let Some(dc) = intersect_rect(in_bounds, clip) else {
            return;
        };
        // The common copy is a whole rectangle whose rows map one to one;
        // copy each row as a run instead of resolving every pixel.
        if !copy_plane_rows(dst, dx, dy, src, src_rect, dc) {
            blend_pass(
                dst,
                dc,
                RowPixels::new(src, src_rect, (dx, dy)),
                PlaneBlend {
                    plane: COPY_MAIN | COPY_MASK,
                },
                ModeKernel::Copy,
                255,
                Unreached::Keep,
            );
        }
        // The pass wrote inside the clipped destination rectangle only, so the
        // upload needs that rectangle and not the whole bitmap.
        dst.mark_dirty_rect(clipped_region(dc));
        return;
    }
    let sw = src_rect.2.saturating_sub(src_rect.0);
    let sh = src_rect.3.saturating_sub(src_rect.1);
    if sw <= 0 || sh <= 0 || src.width == 0 || src.height == 0 {
        return;
    }
    let Some(in_bounds) = intersect(dst, (dx, dy, dx.saturating_add(sw), dy.saturating_add(sh)))
    else {
        return;
    };
    let Some(dc) = intersect_rect(in_bounds, clip) else {
        return;
    };
    blend_pass(
        dst,
        dc,
        RowPixels::new(src, src_rect, (dx, dy)),
        PlaneBlend { plane },
        ModeKernel::Copy,
        255,
        Unreached::Keep,
    );
    // The pass wrote inside the clipped destination rectangle only, so the
    // upload needs that rectangle and not the whole bitmap.
    dst.mark_dirty_rect(clipped_region(dc));
}

/// `layerExImage`/`AddAutoPath`-style tile: repeated `copyRect` of the
/// `tile` source over `[left, top, left+width, top+height)`, starting at the
/// phase `(x, y)` (both `<= 0` after the SDK's modulo normalization).
///
/// Returns the phase-normalized `(x, y)` so a caller that wants the
/// `fillOperateRect` composition can reuse it.
pub fn tile_rect(
    dst: &mut BitmapState,
    dest: Rect,
    tile: &BitmapState,
    tile_rect: RectI,
    phase: (i32, i32),
) {
    if !pixels_usable(dst, "tileRect") || !pixels_usable(tile, "tileRect") {
        return;
    }
    let Rect {
        x: left,
        y: top,
        w: width,
        h: height,
    } = dest;
    let (x, y) = phase;
    let tw = (tile_rect.2 - tile_rect.0).max(1);
    let th = (tile_rect.3 - tile_rect.1).max(1);
    let mut x = x % tw;
    if x > 0 {
        x -= tw;
    }
    let mut y = y % th;
    if y > 0 {
        y -= th;
    }
    let mut ty = y;
    while ty < height as i32 {
        let mut tx = x;
        while tx < width as i32 {
            let (mut sx, mut sy) = (tile_rect.0, tile_rect.1);
            let (mut sw, mut sh) = (tw, th);
            let mut dx = tx;
            let mut dy = ty;
            if dx < 0 {
                sx -= dx;
                sw += dx;
                dx = 0;
            }
            if dy < 0 {
                sy -= dy;
                sh += dy;
                dy = 0;
            }
            if dx.saturating_add(sw) > dim_i32(width) {
                sw = dim_i32(width) - dx;
            }
            if dy.saturating_add(sh) > dim_i32(height) {
                sh = dim_i32(height) - dy;
            }
            if sw > 0 && sh > 0 {
                // Clip the tile against the destination bitmap too.
                let dest_x = left.saturating_add(dx);
                let dest_y = top.saturating_add(dy);
                let src_rect = (sx, sy, sx.saturating_add(sw), sy.saturating_add(sh));
                let Some(dc) = intersect(
                    dst,
                    (
                        dest_x,
                        dest_y,
                        dest_x.saturating_add(sw),
                        dest_y.saturating_add(sh),
                    ),
                ) else {
                    tx += tw;
                    continue;
                };
                let adjusted = (
                    src_rect.0 + (dc.0 - dest_x),
                    src_rect.1 + (dc.1 - dest_y),
                    src_rect.0 + (dc.2 - dest_x),
                    src_rect.1 + (dc.3 - dest_y),
                );
                blit_copy(dst, dc.0, dc.1, tile, adjusted);
            }
            tx += tw;
        }
        ty += th;
    }
}

/// The horizontal box sum for one row: `out[x]` receives the sum of
/// `rgba[y][max(0, x-rx) ..= min(w-1, x+rx)]` (four channels). Uses a sliding
/// running sum, so the row costs `O(w)`.
fn horizontal_box_sum(rgba: &[u8], w: usize, y: usize, rx: usize, out: &mut [[u64; 4]]) {
    let Some(row_bytes) = w.checked_mul(4) else {
        return;
    };
    let Some(base) = y.checked_mul(row_bytes) else {
        return;
    };
    let Some(src) = base
        .checked_add(row_bytes)
        .and_then(|end| rgba.get(base..end))
    else {
        return;
    };
    let mut running = [0u64; 4];
    for x in 0..=rx.min(w - 1) {
        let i = x * 4;
        for c in 0..4 {
            running[c] += u64::from(src[i + c]);
        }
    }
    for (x, slot) in out.iter_mut().enumerate() {
        *slot = running;
        // Slide to `x + 1`: the left edge moves off `x - rx` (when it has
        // entered) and the right edge moves onto `x + 1 + rx` (when it is
        // still inside the row).
        if x >= rx {
            let i = (x - rx) * 4;
            for c in 0..4 {
                running[c] -= u64::from(src[i + c]);
            }
        }
        let add = x.saturating_add(1).saturating_add(rx);
        if add < w {
            let i = add * 4;
            for c in 0..4 {
                running[c] += u64::from(src[i + c]);
            }
        }
    }
}

fn horizontal_box_sum_u32(src: &[u8], w: usize, rx: usize, out: &mut [[u32; 4]]) {
    let px = src.as_chunks::<4>().0;
    let mut running = [0u32; 4];
    for p in &px[..=rx.min(w - 1)] {
        running[0] += u32::from(p[0]);
        running[1] += u32::from(p[1]);
        running[2] += u32::from(p[2]);
        running[3] += u32::from(p[3]);
    }
    for (x, slot) in out.iter_mut().enumerate() {
        *slot = running;
        if x >= rx {
            let p = px[x - rx];
            running[0] -= u32::from(p[0]);
            running[1] -= u32::from(p[1]);
            running[2] -= u32::from(p[2]);
            running[3] -= u32::from(p[3]);
        }
        let add = x + 1 + rx;
        if add < w {
            let p = px[add];
            running[0] += u32::from(p[0]);
            running[1] += u32::from(p[1]);
            running[2] += u32::from(p[2]);
            running[3] += u32::from(p[3]);
        }
    }
}

/// A local **separable running-sum box blur** over the whole bitmap with a
/// window clamped to the image edges.
///
/// This is `O(w · h)` and reads the source in place into one scratch output
/// buffer (no full `rgba.clone()`). The two passes keep *sums* rather than
/// averages, so the final single integer division yields the exact box mean,
/// including at the clamped edges where the window is smaller.
pub fn blur_bitmap_in_place(bitmap: &mut BitmapState, xradius: u32, yradius: u32) {
    if bitmap.width == 0 || bitmap.height == 0 || (xradius == 0 && yradius == 0) {
        return;
    }
    if !pixels_usable(bitmap, "blurBitmapInPlace") {
        return;
    }
    let w = bitmap.width as usize;
    let h = bitmap.height as usize;
    // A radius wider than the image already covers the whole axis; clamping
    // keeps the sums and indices small without changing the result.
    let rx = (xradius as usize).min(w - 1);
    let ry = (yradius as usize).min(h - 1);

    let mut out = vec![0u8; bitmap.rgba.len()];
    let ring_rows = 2 * ry + 1;
    let max_kernel_area = (2 * rx + 1).saturating_mul(ring_rows);
    if ring_rows <= 128 && max_kernel_area <= 16_843_009 {
        blur_bitmap_ring_u32(&bitmap.rgba, &mut out, w, h, rx, ry);
        std::mem::swap(&mut bitmap.rgba, &mut out);
        bitmap.mark_dirty();
        return;
    }

    let mut row = vec![[0u64; 4]; w];
    let mut acc = vec![[0u64; 4]; w];
    let window = |x: usize, r: usize| -> u64 {
        x.saturating_add(r).min(w - 1) as u64 - x.saturating_sub(r) as u64 + 1
    };

    // Seed the sliding column accumulator with the first row window.
    for y in 0..=ry {
        horizontal_box_sum(&bitmap.rgba, w, y, rx, &mut row);
        for (a, r) in acc.iter_mut().zip(row.iter()) {
            for c in 0..4 {
                a[c] += r[c];
            }
        }
    }

    for y in 0..h {
        let y0 = y.saturating_sub(ry);
        let cy = y.saturating_add(ry).min(h - 1) as u64 - y0 as u64 + 1;
        let base = y * w * 4;
        for (x, acc_x) in acc.iter().enumerate() {
            let count = window(x, rx) * cy;
            let i = base + x * 4;
            for c in 0..4 {
                out[i + c] = (acc_x[c] / count).min(255) as u8;
            }
        }
        // Slide to `y + 1`.
        if y >= ry {
            horizontal_box_sum(&bitmap.rgba, w, y - ry, rx, &mut row);
            for (a, r) in acc.iter_mut().zip(row.iter()) {
                for c in 0..4 {
                    a[c] -= r[c];
                }
            }
        }
        let add = y.saturating_add(1).saturating_add(ry);
        if add < h {
            horizontal_box_sum(&bitmap.rgba, w, add, rx, &mut row);
            for (a, r) in acc.iter_mut().zip(row.iter()) {
                for c in 0..4 {
                    a[c] += r[c];
                }
            }
        }
    }
    std::mem::swap(&mut bitmap.rgba, &mut out);
    bitmap.mark_dirty();
}

/// Fast `u32` ring-buffer box blur: computes each row's horizontal box sum
/// once and hoists the interior division into a 32-bit fixed-point reciprocal.
fn blur_bitmap_ring_u32(src: &[u8], out: &mut [u8], w: usize, h: usize, rx: usize, ry: usize) {
    let row_bytes = w * 4;
    let ring_rows = 2 * ry + 1;
    let mut ring = vec![[0u32; 4]; ring_rows * w];
    let mut acc = vec![[0u32; 4]; w];
    for y in 0..=ry {
        let slot = (y % ring_rows) * w;
        let ring_row = &mut ring[slot..slot + w];
        horizontal_box_sum_u32(&src[y * row_bytes..][..row_bytes], w, rx, ring_row);
        for (a, r) in acc.iter_mut().zip(ring_row.iter()) {
            a[0] += r[0];
            a[1] += r[1];
            a[2] += r[2];
            a[3] += r[3];
        }
    }
    let inner_start = rx.min(w);
    let inner_end = w.saturating_sub(rx).max(inner_start);
    let full_wx = (2 * rx + 1) as u32;
    let window =
        |x: usize| -> u32 { (x.saturating_add(rx).min(w - 1) - x.saturating_sub(rx) + 1) as u32 };
    for y in 0..h {
        let y0 = y.saturating_sub(ry);
        let cy = (y.saturating_add(ry).min(h - 1) - y0 + 1) as u32;
        let dst_px = out[y * row_bytes..][..row_bytes].as_chunks_mut::<4>().0;
        for x in 0..inner_start {
            let count = window(x) * cy;
            let a = acc[x];
            dst_px[x] = [
                (a[0] / count).min(255) as u8,
                (a[1] / count).min(255) as u8,
                (a[2] / count).min(255) as u8,
                (a[3] / count).min(255) as u8,
            ];
        }
        let inner_count = full_wx * cy;
        if inner_count <= 4096 {
            let recip = ((1u64 << 32) + u64::from(inner_count) - 1) / u64::from(inner_count);
            for (dst, a) in dst_px[inner_start..inner_end]
                .iter_mut()
                .zip(&acc[inner_start..inner_end])
            {
                *dst = [
                    ((u64::from(a[0]) * recip) >> 32).min(255) as u8,
                    ((u64::from(a[1]) * recip) >> 32).min(255) as u8,
                    ((u64::from(a[2]) * recip) >> 32).min(255) as u8,
                    ((u64::from(a[3]) * recip) >> 32).min(255) as u8,
                ];
            }
        } else {
            for (dst, a) in dst_px[inner_start..inner_end]
                .iter_mut()
                .zip(&acc[inner_start..inner_end])
            {
                *dst = [
                    (a[0] / inner_count).min(255) as u8,
                    (a[1] / inner_count).min(255) as u8,
                    (a[2] / inner_count).min(255) as u8,
                    (a[3] / inner_count).min(255) as u8,
                ];
            }
        }
        for x in inner_end..w {
            let count = window(x) * cy;
            let a = acc[x];
            dst_px[x] = [
                (a[0] / count).min(255) as u8,
                (a[1] / count).min(255) as u8,
                (a[2] / count).min(255) as u8,
                (a[3] / count).min(255) as u8,
            ];
        }
        if y >= ry {
            let sub_slot = ((y - ry) % ring_rows) * w;
            for (a, r) in acc.iter_mut().zip(&ring[sub_slot..sub_slot + w]) {
                a[0] -= r[0];
                a[1] -= r[1];
                a[2] -= r[2];
                a[3] -= r[3];
            }
        }
        let add = y + 1 + ry;
        if add < h {
            let add_slot = (add % ring_rows) * w;
            let ring_row = &mut ring[add_slot..add_slot + w];
            horizontal_box_sum_u32(&src[add * row_bytes..][..row_bytes], w, rx, ring_row);
            for (a, r) in acc.iter_mut().zip(ring_row.iter()) {
                a[0] += r[0];
                a[1] += r[1];
                a[2] += r[2];
                a[3] += r[3];
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Stretch / tone operations (the thumbnail pipeline)
// ---------------------------------------------------------------------------

/// Clamp a sample coordinate to `rect` (a half-open source region) or, when
/// `rect` is empty, to the whole bitmap. The `stRefNoClip` stretch flag allows
/// sampling outside the given rectangle, so callers pass the whole image as
/// `rect` in that case.
fn read_pixel_rect(bitmap: &BitmapState, rect: RectI, x: i32, y: i32) -> [u8; 4] {
    if bitmap.width == 0 || bitmap.height == 0 {
        return [0, 0, 0, 0];
    }
    let (x0, y0, x1, y1) = if rect.2 > rect.0 && rect.3 > rect.1 {
        rect
    } else {
        (0, 0, dim_i32(bitmap.width), dim_i32(bitmap.height))
    };
    read_pixel(bitmap, x.clamp(x0, x1 - 1), y.clamp(y0, y1 - 1))
}

/// The normalized sinc-based Lanczos window of order `a`.
fn lanczos(t: f32, a: f32) -> f32 {
    if t.abs() < 1e-6 {
        1.0
    } else if t.abs() >= a {
        0.0
    } else {
        let pt = std::f32::consts::PI * t;
        a * pt.sin() * (pt / a).sin() / (pt * pt)
    }
}

/// Catmull-Rom cubic kernel (support radius 2).
fn cubic_kernel(t: f32) -> f32 {
    let x = t.abs();
    if x < 1.0 {
        1.5 * x * x * x - 2.5 * x * x + 1.0
    } else if x < 2.0 {
        -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
    } else {
        0.0
    }
}

/// Gather samples around `(fx, fy)` with a separable kernel `k` of the given
/// `radius` (samples to each side). Out-of-range samples clamp to the edge of
/// `rect`.
fn sample_kernel(
    bitmap: &BitmapState,
    rect: RectI,
    fx: f32,
    fy: f32,
    radius: i32,
    k: impl Fn(f32) -> f32,
) -> [u8; 4] {
    let cx = fx.floor() as i32;
    let cy = fy.floor() as i32;
    let mut acc = [0.0f32; 4];
    let mut wsum = 0.0f32;
    for j in -radius..=radius {
        let wy = k(fy - (cy + j) as f32);
        if wy == 0.0 {
            continue;
        }
        for i in -radius..=radius {
            let w = wy * k(fx - (cx + i) as f32);
            if w == 0.0 {
                continue;
            }
            let p = read_pixel_rect(bitmap, rect, cx + i, cy + j);
            for (c, a) in acc.iter_mut().enumerate() {
                *a += f32::from(p[c]) * w;
            }
            wsum += w;
        }
    }
    if wsum.abs() < 1e-6 {
        return read_pixel_rect(bitmap, rect, fx.round() as i32, fy.round() as i32);
    }
    let mut out = [0u8; 4];
    for (c, &a) in acc.iter().enumerate() {
        out[c] = (a / wsum).round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Area-average sample (`stAreaAvg`): the mean of every source pixel whose
/// center lies inside the destination pixel's footprint. `src` maps the
/// destination onto the source; `rect` clamps the samples.
fn sample_area(
    bitmap: &BitmapState,
    rect: RectI,
    src: RectI,
    dest: RectI,
    x: i32,
    y: i32,
) -> [u8; 4] {
    let dw = (dest.2 - dest.0) as f32;
    let dh = (dest.3 - dest.1) as f32;
    let sw = (src.2 - src.0) as f32;
    let sh = (src.3 - src.1) as f32;
    let sx0 = src.0 as f32 + (x as f32 - dest.0 as f32) / dw * sw;
    let sx1 = src.0 as f32 + (x as f32 + 1.0 - dest.0 as f32) / dw * sw;
    let sy0 = src.1 as f32 + (y as f32 - dest.1 as f32) / dh * sh;
    let sy1 = src.1 as f32 + (y as f32 + 1.0 - dest.1 as f32) / dh * sh;
    let ix0 = sx0.floor() as i32;
    let ix1 = (sx1.ceil() as i32).max(ix0 + 1);
    let iy0 = sy0.floor() as i32;
    let iy1 = (sy1.ceil() as i32).max(iy0 + 1);
    let mut acc = [0u64; 4];
    let mut count = 0u64;
    for yy in iy0..iy1 {
        for xx in ix0..ix1 {
            let p = read_pixel_rect(bitmap, rect, xx, yy);
            for (c, a) in acc.iter_mut().enumerate() {
                *a += u64::from(p[c]);
            }
            count += 1;
        }
    }
    let mut out = [0u8; 4];
    let n = count.max(1);
    for (c, &a) in acc.iter().enumerate() {
        out[c] = (a / n) as u8;
    }
    out
}

/// The source's horizontal position a destination column maps to.
///
/// The mapping divides the destination's offset by the destination's width,
/// which every pixel of the pass shares, so the division belongs to the
/// column and not to the pixel.
fn stretch_column(src: RectI, dest: RectI, x: i32) -> f32 {
    let dw = (dest.2 - dest.0) as f32;
    let sw = (src.2 - src.0) as f32;
    let u = (x as f32 - dest.0 as f32 + 0.5) / dw;
    src.0 as f32 + u * sw - 0.5
}

/// The source's vertical position a destination row maps to.
///
/// The mapping divides the destination's offset by the destination's height,
/// which every pixel of the pass shares, so the division belongs to the row
/// and not to the pixel.
fn stretch_row(src: RectI, dest: RectI, y: i32) -> f32 {
    let dh = (dest.3 - dest.1) as f32;
    let sh = (src.3 - src.1) as f32;
    let v = (y as f32 - dest.1 as f32 + 0.5) / dh;
    src.1 as f32 + v * sh - 0.5
}

/// The source position a destination pixel maps to.
#[derive(Clone, Copy)]
struct StretchPosition {
    /// The source's horizontal position.
    fx: f32,
    /// The source's vertical position.
    fy: f32,
}

/// Sample the source at dest-pixel center `(x, y)` at the source's position.
/// `stretch_type` is a numeric stretch type: the low 16 bits select the
/// resampler, the `stRefNoClip` (0x10000) flag lets the kernel read outside
/// `src`. Unknown resamplers fall back to bilinear rather than throwing.
fn stretch_sample_at(
    bitmap: &BitmapState,
    src: RectI,
    dest: RectI,
    position: StretchPosition,
    x: i32,
    y: i32,
    stretch_type: i64,
) -> [u8; 4] {
    let kind = stretch_type & 0xffff;
    let ref_no_clip = stretch_type & 0x1_0000 != 0;
    let rect = if ref_no_clip {
        (0, 0, dim_i32(bitmap.width), dim_i32(bitmap.height))
    } else {
        src
    };
    // Area average needs the destination footprint; every other resampler
    // is a pure kernel evaluation.
    if kind == 14 || kind == 15 {
        return sample_area(bitmap, rect, src, dest, x, y);
    }
    sample_kind(bitmap, rect, position.fx, position.fy, kind)
}

/// Sample the source at dest-pixel center `(x, y)` using the mapping from the
/// destination rect onto the source rect. `stretch_type` is a numeric stretch
/// type: the low 16 bits select the resampler, the `stRefNoClip` (0x10000)
/// flag lets the kernel read outside `src`. Unknown resamplers fall back to
/// bilinear rather than throwing.
fn stretch_sample(
    bitmap: &BitmapState,
    src: RectI,
    dest: RectI,
    x: i32,
    y: i32,
    stretch_type: i64,
) -> [u8; 4] {
    let fx = stretch_column(src, dest, x);
    let fy = stretch_row(src, dest, y);
    stretch_sample_at(
        bitmap,
        src,
        dest,
        StretchPosition { fx, fy },
        x,
        y,
        stretch_type,
    )
}

/// Fast 2x2 bilinear sample clamped to `rect` (or the whole bitmap when `rect`
/// is empty).
fn sample_bilinear(bitmap: &BitmapState, rect: RectI, fx: f32, fy: f32) -> [u8; 4] {
    if bitmap.width == 0 || bitmap.height == 0 {
        return [0, 0, 0, 0];
    }
    let (x0_b, y0_b, x1_b, y1_b) = if rect.2 > rect.0 && rect.3 > rect.1 {
        rect
    } else {
        (0, 0, dim_i32(bitmap.width), dim_i32(bitmap.height))
    };
    let rx0 = x0_b.max(0);
    let ry0 = y0_b.max(0);
    let rx1 = x1_b.min(dim_i32(bitmap.width));
    let ry1 = y1_b.min(dim_i32(bitmap.height));
    if rx1 <= rx0 || ry1 <= ry0 {
        return [0, 0, 0, 0];
    }
    let cx = fx.floor() as i32;
    let cy = fy.floor() as i32;
    let wx1 = fx - cx as f32;
    let wx0 = 1.0 - wx1;
    let wy1 = fy - cy as f32;
    let wy0 = 1.0 - wy1;
    let x0 = cx.clamp(rx0, rx1 - 1) as usize;
    let x1 = (cx + 1).clamp(rx0, rx1 - 1) as usize;
    let y0 = cy.clamp(ry0, ry1 - 1) as usize;
    let y1 = (cy + 1).clamp(ry0, ry1 - 1) as usize;
    let pitch = bitmap.width as usize * 4;
    let row0 = bitmap.rgba[y0 * pitch..][..pitch].as_chunks::<4>().0;
    let row1 = bitmap.rgba[y1 * pitch..][..pitch].as_chunks::<4>().0;
    let w00 = wy0 * wx0;
    let w10 = wy0 * wx1;
    let w01 = wy1 * wx0;
    let w11 = wy1 * wx1;
    let p00 = row0[x0];
    let p10 = row0[x1];
    let p01 = row1[x0];
    let p11 = row1[x1];
    [
        (f32::from(p00[0]) * w00
            + f32::from(p10[0]) * w10
            + f32::from(p01[0]) * w01
            + f32::from(p11[0]) * w11)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f32::from(p00[1]) * w00
            + f32::from(p10[1]) * w10
            + f32::from(p01[1]) * w01
            + f32::from(p11[1]) * w11)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f32::from(p00[2]) * w00
            + f32::from(p10[2]) * w10
            + f32::from(p01[2]) * w01
            + f32::from(p11[2]) * w11)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f32::from(p00[3]) * w00
            + f32::from(p10[3]) * w10
            + f32::from(p01[3]) * w01
            + f32::from(p11[3]) * w11)
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

/// Apply a numeric stretch type (low 16 bits) kernel at source position
/// `(fx, fy)`, clamping samples to `rect`. `stAreaAvg` is handled by the
/// caller ([`sample_area`]) because it needs the destination footprint.
fn sample_kind(bitmap: &BitmapState, rect: RectI, fx: f32, fy: f32, kind: i64) -> [u8; 4] {
    match kind {
        // stNearest
        0 => read_pixel_rect(
            bitmap,
            rect,
            (fx + 0.5).floor() as i32,
            (fy + 0.5).floor() as i32,
        ),
        // stFastLinear(1)/stLinear(2)/stSemiFastLinear(4).
        1 | 2 | 4 => sample_bilinear(bitmap, rect, fx, fy),
        // stCubic(3)/stFastCubic(5) and the spline kernels.
        3 | 5 | 10..=13 => sample_kernel(bitmap, rect, fx, fy, 2, cubic_kernel),
        // stLanczos2(6)/stFastLanczos2(7).
        6 | 7 => sample_kernel(bitmap, rect, fx, fy, 2, |t| lanczos(t, 2.0)),
        // stLanczos3(8)/stFastLanczos3(9).
        8 | 9 => sample_kernel(bitmap, rect, fx, fy, 3, |t| lanczos(t, 3.0)),
        // stAreaAvg(14)/stFastAreaAvg(15) fall back to bilinear when sampled
        // directly (affine has no destination footprint); `stretch_sample`
        // routes these to `sample_area`.
        14 | 15 => sample_bilinear(bitmap, rect, fx, fy),
        // stGaussian(16)/stFastGaussian(17).
        16 | 17 => sample_kernel(bitmap, rect, fx, fy, 3, |t| (-t * t / 2.0).exp()),
        // stBlackmanSinc(18)/stFastBlackmanSinc(19).
        18 | 19 => sample_kernel(bitmap, rect, fx, fy, 3, |t| {
            if t.abs() >= 3.0 {
                0.0
            } else {
                let w = 0.42
                    + 0.5 * (std::f32::consts::PI * t / 3.0).cos()
                    + 0.08 * (2.0 * std::f32::consts::PI * t / 3.0).cos();
                w * lanczos(t, 3.0)
            }
        }),
        // Unknown: bilinear.
        _ => sample_bilinear(bitmap, rect, fx, fy),
    }
}

/// `StretchBlt` copy: resample `src[src_rect]` into `dst[dest]`, replacing
/// pixels. `dest`/`src_rect` are half-open; `dest` is clipped to the bitmap.
/// The straight-copy path is the operation behind `saveLayerImage` thumbnails.
pub fn stretch_blit(
    dst: &mut BitmapState,
    dest: RectI,
    src: &BitmapState,
    src_rect: RectI,
    stretch_type: i64,
) {
    stretch_blit_plane(
        dst,
        dest,
        src,
        src_rect,
        stretch_type,
        COPY_MAIN | COPY_MASK,
    );
}

/// [`stretch_blit`] with an explicit `plane` selection, which picks whether
/// the copy includes the alpha plane.
pub fn stretch_blit_plane(
    dst: &mut BitmapState,
    dest: RectI,
    src: &BitmapState,
    src_rect: RectI,
    stretch_type: i64,
    plane: u8,
) {
    let dw = dest.2 - dest.0;
    let dh = dest.3 - dest.1;
    let sw = src_rect.2 - src_rect.0;
    let sh = src_rect.3 - src_rect.1;
    if dw <= 0 || dh <= 0 || sw <= 0 || sh <= 0 {
        return;
    }
    if !pixels_usable(dst, "stretchBlt") || !pixels_usable(src, "stretchBlt") {
        return;
    }
    let Some(dc) = intersect(dst, dest) else {
        return;
    };
    blend_pass(
        dst,
        dc,
        Sampled::new(move |x, y| Some(stretch_sample(src, src_rect, dest, x, y, stretch_type))),
        PlaneBlend { plane },
        ModeKernel::Copy,
        255,
        Unreached::Keep,
    );
    // The pass wrote inside the clipped destination rectangle only, so the
    // upload needs that rectangle and not the whole bitmap.
    dst.mark_dirty_rect(clipped_region(dc));
}

/// Grey `(19*R + 183*G + 54*B) >> 8` written to all three colour channels,
/// the alpha held.
pub fn do_gray_scale(bitmap: &mut BitmapState, rect: RectI) {
    if !pixels_usable(bitmap, "doGrayScale") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            let gray =
                ((19 * u32::from(pixel[0]) + 183 * u32::from(pixel[1]) + 54 * u32::from(pixel[2]))
                    >> 8) as u8;
            pixel[0] = gray;
            pixel[1] = gray;
            pixel[2] = gray;
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// Per-channel gamma adjustment (R/G/B gamma, floor, ceil).
#[derive(Clone, Copy, Debug)]
pub struct GammaAdjust {
    /// Red gamma exponent.
    pub r_gamma: f64,
    /// Red output floor (added after the gamma ramp).
    pub r_floor: i32,
    /// Red output ceiling (the top of the gamma ramp).
    pub r_ceil: i32,
    /// Green gamma exponent.
    pub g_gamma: f64,
    /// Green output floor.
    pub g_floor: i32,
    /// Green output ceiling.
    pub g_ceil: i32,
    /// Blue gamma exponent.
    pub b_gamma: f64,
    /// Blue output floor.
    pub b_floor: i32,
    /// Blue output ceiling.
    pub b_ceil: i32,
}

impl GammaAdjust {
    /// The identity adjustment.
    pub fn intact() -> Self {
        Self {
            r_gamma: 1.0,
            r_floor: 0,
            r_ceil: 255,
            g_gamma: 1.0,
            g_floor: 0,
            g_ceil: 255,
            b_gamma: 1.0,
            b_floor: 0,
            b_ceil: 255,
        }
    }
}

fn gamma_table(gamma: f64, floor: i32, ceil: i32) -> [u8; 256] {
    // The ramp is `exp(log(i/255) * (1/gamma))`, i.e. `pow(i/255, 1/gamma)`.
    let ramp = (ceil - floor) as f64;
    let g = if gamma == 0.0 { f64::MAX } else { 1.0 / gamma };
    let mut table = [0u8; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let rate = (i as f64 / 255.0).ln();
        let n = (rate * g).exp() * ramp + 0.5 + floor as f64;
        *slot = n.clamp(0.0, 255.0) as u8;
    }
    table
}

/// Per-channel gamma/level remap applied only to non-fully-transparent
/// pixels.
pub fn adjust_gamma(bitmap: &mut BitmapState, rect: RectI, data: GammaAdjust) {
    if !pixels_usable(bitmap, "adjustGamma") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    let r = gamma_table(data.r_gamma, data.r_floor, data.r_ceil);
    let g = gamma_table(data.g_gamma, data.g_floor, data.g_ceil);
    let b = gamma_table(data.b_gamma, data.b_floor, data.b_ceil);
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            if pixel[3] == 0 {
                continue;
            }
            pixel[0] = r[pixel[0] as usize];
            pixel[1] = g[pixel[1] as usize];
            pixel[2] = b[pixel[2] as usize];
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

// ---------------------------------------------------------------------------
// Tone / geometry / composite operations (the rest of the LayerExDraw surface)
// ---------------------------------------------------------------------------

/// `ApplyLightContrast`: brightness offset followed by a
/// `(259*(C+255))/(255*(259-C))` contrast factor, both clamped per channel;
/// alpha held.
pub fn light_contrast(bitmap: &mut BitmapState, rect: RectI, brightness: i32, contrast: i32) {
    if !pixels_usable(bitmap, "lightContrast") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    let c = contrast.clamp(-255, 255);
    let factor = if c == 0 {
        1.0
    } else if c == 255 {
        259.0 * (255.0 + 255.0) / (255.0 * (259.0 - 254.9))
    } else if c == -255 {
        0.0
    } else {
        (259.0 * (c as f64 + 255.0)) / (255.0 * (259.0 - c as f64))
    };
    let mut lut = [0u8; 256];
    for (v, slot) in lut.iter_mut().enumerate() {
        let bright = (v as i32 + brightness).clamp(0, 255);
        let out = factor * (bright as f64 - 128.0) + 128.0;
        *slot = out.clamp(0.0, 255.0) as u8;
    }
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            pixel[0] = lut[pixel[0] as usize];
            pixel[1] = lut[pixel[1] as usize];
            pixel[2] = lut[pixel[2] as usize];
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// `ConvertAlphaToAddAlpha`: premultiply RGB by alpha (`(c * a) >> 8`),
/// holding alpha.
pub fn convert_alpha_to_add_alpha(bitmap: &mut BitmapState, rect: RectI) {
    if !pixels_usable(bitmap, "convertAlphaToAddAlpha") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            let a = u32::from(pixel[3]);
            for channel in pixel.iter_mut().take(3) {
                *channel = ((u32::from(*channel) * a) >> 8) as u8;
            }
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// Exact 16-bit fixed-point reciprocals for `((c * 255) / a)` over `a in 1..=255`.
const UNPREMUL_RECIP: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut a = 1u32;
    while a < 256 {
        table[a as usize] = (255u32 << 16).div_ceil(a);
        a += 1;
    }
    table
};

/// `ConvertAddAlphaToAlpha`: unpremultiply RGB (`c * 255 / a` clamped to
/// `255`; alpha 0 leaves RGB zero), holding alpha.
pub fn convert_add_alpha_to_alpha(bitmap: &mut BitmapState, rect: RectI) {
    if !pixels_usable(bitmap, "convertAddAlphaToAlpha") {
        return;
    }
    let Some(clipped) = intersect(bitmap, rect) else {
        return;
    };
    walk_rows(bitmap, clipped, |row| {
        for pixel in row.as_chunks_mut::<4>().0 {
            let a = pixel[3];
            if a == 0 {
                pixel[0] = 0;
                pixel[1] = 0;
                pixel[2] = 0;
            } else if a < 255 {
                let recip = UNPREMUL_RECIP[a as usize];
                pixel[0] = ((u32::from(pixel[0]) * recip) >> 16).min(255) as u8;
                pixel[1] = ((u32::from(pixel[1]) * recip) >> 16).min(255) as u8;
                pixel[2] = ((u32::from(pixel[2]) * recip) >> 16).min(255) as u8;
            }
        }
    });
    // The operation wrote the clipped rectangle alone, so the upload needs
    // that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(clipped_region(clipped));
}

/// `Copy9Patch`: scale a source bitmap into the destination using a 9-slice
/// `margin` (left, top, right, bottom). The corners are copied 1:1, the edges
/// are stretched along one axis and the center on both. `right`/`bottom` are
/// *offsets from the far edge*.
pub fn copy_9patch(dst: &mut BitmapState, src: &BitmapState) -> Option<RectI> {
    if !pixels_usable(dst, "copy9Patch") || !pixels_usable(src, "copy9Patch") {
        return None;
    }
    if dst.width == 0 || dst.height == 0 || src.width < 11 || src.height < 11 {
        return None;
    }
    if dst.width < src.width - 2 || dst.height < src.height - 2 {
        return None;
    }
    let w = src.width as i32;
    let h = src.height as i32;
    // The margins come from the alpha runs on the source's bottom row
    // (left/right margins) and right column (top/bottom margins).
    let mut ml = -1;
    let mut mr = -1;
    for x in 1..w - 1 {
        let a = read_pixel(src, x, h - 1)[3];
        if ml == -1 && a == 255 {
            ml = x - 1;
        } else if ml != -1 && mr == -1 && a == 0 {
            mr = w - x - 1;
            break;
        }
    }
    let mut mt = -1;
    let mut mb = -1;
    for y in 1..h - 1 {
        let a = read_pixel(src, w - 1, y)[3];
        if mt == -1 && a == 255 {
            mt = y - 1;
        } else if mt != -1 && mb == -1 && a == 0 {
            mb = h - y - 1;
            break;
        }
    }
    if ml < 0 || mr < 0 || mt < 0 || mb < 0 {
        return None;
    }
    let src_center = (ml, mt, w - mr, h - mb);
    let dest_center = (ml, mt, dst.width as i32 - mr, dst.height as i32 - mb);
    if src_center.2 < ml || src_center.3 < mt || dest_center.2 < ml || dest_center.3 < mt {
        return None;
    }
    // 3-slice axes: (dest_start, dest_end, src_start, src_end) for the
    // start margin, the stretched middle and the end margin.
    let cols = [
        (0, ml, 0, ml),
        (ml, dest_center.2, ml, src_center.2),
        (dest_center.2, dst.width as i32, src_center.2, w),
    ];
    let rows = [
        (0, mt, 0, mt),
        (mt, dest_center.3, mt, src_center.3),
        (dest_center.3, dst.height as i32, src_center.3, h),
    ];
    for &(dy0, dy1, sy0, sy1) in &rows {
        for &(dx0, dx1, sx0, sx1) in &cols {
            let dest = (dx0, dy0, dx1, dy1);
            let sr = (sx0, sy0, sx1, sy1);
            if dest.2 > dest.0 && dest.3 > dest.1 && sr.2 > sr.0 && sr.3 > sr.1 {
                stretch_blit(dst, dest, src, sr, 0);
            }
        }
    }
    dst.mark_dirty();
    Some((ml, mt, mr, mb))
}

/// `LRFlip`: mirror the whole main image horizontally.
pub fn flip_lr(bitmap: &mut BitmapState) {
    if bitmap.width < 2 || bitmap.height == 0 {
        return;
    }
    if !pixels_usable(bitmap, "flipLR") {
        return;
    }
    let w = bitmap.width as usize;
    for y in 0..bitmap.height as usize {
        for x in 0..w / 2 {
            let a = (y * w + x) * 4;
            let b = (y * w + (w - 1 - x)) * 4;
            for k in 0..4 {
                bitmap.rgba.swap(a + k, b + k);
            }
        }
    }
    bitmap.mark_dirty();
}

/// `UDFlip`: mirror the whole main image vertically.
pub fn flip_ud(bitmap: &mut BitmapState) {
    if bitmap.height < 2 || bitmap.width == 0 {
        return;
    }
    if !pixels_usable(bitmap, "flipUD") {
        return;
    }
    let w = bitmap.width as usize;
    let h = bitmap.height as usize;
    for y in 0..h / 2 {
        for x in 0..w {
            let a = (y * w + x) * 4;
            let b = ((h - 1 - y) * w + x) * 4;
            for k in 0..4 {
                bitmap.rgba.swap(a + k, b + k);
            }
        }
    }
    bitmap.mark_dirty();
}

/// Copy `rect` out of `src` into a new standalone bitmap.
///
/// Pixels outside `src` stay transparent; an unusable source returns an empty
/// transparent bitmap of `rect`'s dimensions.
pub fn extract_region(src: &BitmapState, rect: RectI) -> BitmapState {
    let width = (rect.2 - rect.0).max(0) as u32;
    let height = (rect.3 - rect.1).max(0) as u32;
    let mut out = BitmapState::new(
        width,
        height,
        vec![0u8; width as usize * height as usize * 4],
    );
    if !pixels_usable(src, "extractRegion") || width == 0 || height == 0 {
        return out;
    }
    let src_w = src.width as i32;
    let src_h = src.height as i32;
    let dst_w = width as usize;
    let x0 = rect.0.max(0).min(src_w);
    let y0 = rect.1.max(0).min(src_h);
    let x1 = rect.2.max(x0).min(src_w);
    let y1 = rect.3.max(y0).min(src_h);
    let copy_cols = (x1 - x0) as usize;
    if copy_cols == 0 || y0 >= y1 {
        return out;
    }
    let row_bytes = copy_cols * 4;
    let src_stride = src.width as usize * 4;
    let dst_stride = dst_w * 4;
    let dst_x_off = (x0 - rect.0) as usize * 4;
    let src_x_off = x0 as usize * 4;
    for y in y0..y1 {
        let si = y as usize * src_stride + src_x_off;
        let di = (y - rect.1) as usize * dst_stride + dst_x_off;
        out.rgba[di..di + row_bytes].copy_from_slice(&src.rgba[si..si + row_bytes]);
    }
    out
}

/// Restore the alpha plane of `dst` (an extracted region at `rect`) from `src`.
pub fn restore_region_alpha(src: &BitmapState, dst: &mut BitmapState, rect: RectI) {
    if !pixels_usable(src, "restoreRegionAlpha") || !pixels_usable(dst, "restoreRegionAlpha") {
        return;
    }
    let src_w = src.width as i32;
    let src_h = src.height as i32;
    let dst_w = dst.width as i32;
    let dst_h = dst.height as i32;
    for y in rect.1.max(0)..rect.3.min(src_h) {
        let dy = y - rect.1;
        if dy < 0 || dy >= dst_h {
            continue;
        }
        let srow = y as usize * src.width as usize;
        let drow = dy as usize * dst_w as usize;
        for x in rect.0.max(0)..rect.2.min(src_w) {
            let dx = x - rect.0;
            if dx < 0 || dx >= dst_w {
                continue;
            }
            dst.rgba[(drow + dx as usize) * 4 + 3] = src.rgba[(srow + x as usize) * 4 + 3];
        }
    }
}

/// Restore the RGB planes of `dst` (an extracted region at `rect`) from `src`.
pub fn restore_region_rgb(src: &BitmapState, dst: &mut BitmapState, rect: RectI) {
    if !pixels_usable(src, "restoreRegionRgb") || !pixels_usable(dst, "restoreRegionRgb") {
        return;
    }
    let src_w = src.width as i32;
    let src_h = src.height as i32;
    let dst_w = dst.width as i32;
    let dst_h = dst.height as i32;
    for y in rect.1.max(0)..rect.3.min(src_h) {
        let dy = y - rect.1;
        if dy < 0 || dy >= dst_h {
            continue;
        }
        let srow = y as usize * src.width as usize;
        let drow = dy as usize * dst_w as usize;
        for x in rect.0.max(0)..rect.2.min(src_w) {
            let dx = x - rect.0;
            if dx < 0 || dx >= dst_w {
                continue;
            }
            let si = (srow + x as usize) * 4;
            let di = (drow + dx as usize) * 4;
            dst.rgba[di..di + 3].copy_from_slice(&src.rgba[si..si + 3]);
        }
    }
}

/// Crop `src_rgba` (`src_width` pixels wide) to `crop` and scale each channel by
/// the bilinearly interpolated corner `colors` divided by `divisor`.
///
/// When `swap_rb` is true, source bytes are read in `[B, G, R, A]` order and
/// written in `[R, G, B, A]` order.
pub fn tint_crop_rgba(
    src_rgba: &[u8],
    src_width: u32,
    swap_rb: bool,
    crop: RectI,
    colors: [[u8; 4]; 4],
    divisor: u32,
) -> Option<BitmapState> {
    let width = u32::try_from(crop.2.checked_sub(crop.0)?).ok()?;
    let height = u32::try_from(crop.3.checked_sub(crop.1)?).ok()?;
    if width == 0 || height == 0 || divisor == 0 {
        return None;
    }
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let row_bytes = width_usize.checked_mul(4)?;
    let source_width = usize::try_from(src_width).ok()?;
    let source_left = usize::try_from(crop.0).ok()?;
    let mut rgba = vec![0u8; row_bytes.checked_mul(height_usize)?];

    // Fast path: neutral white tint with standard 255 divisor.
    if divisor == 255 && colors == [[255; 4]; 4] {
        let mut at = 0usize;
        for y in crop.1..crop.3 {
            let row = usize::try_from(y).ok()?.checked_mul(source_width)?;
            let start = row.checked_add(source_left)?.checked_mul(4)?;
            let src_row = src_rgba.get(start..start.checked_add(row_bytes)?)?;
            if !swap_rb {
                rgba[at..at + row_bytes].copy_from_slice(src_row);
                at += row_bytes;
            } else {
                for pixel in src_row.as_chunks::<4>().0 {
                    rgba[at] = pixel[2];
                    rgba[at + 1] = pixel[1];
                    rgba[at + 2] = pixel[0];
                    rgba[at + 3] = pixel[3];
                    at += 4;
                }
            }
        }
        return Some(BitmapState::new(width, height, rgba));
    }

    let span_x = i32::try_from(width).ok()?.saturating_sub(1).max(1);
    let span_y = i32::try_from(height).ok()?.saturating_sub(1).max(1);
    let lerp = |from: u8, to: u8, step: i32, span: i32| -> u32 {
        let from = i32::from(from);
        let to = i32::from(to);
        (from + step * (to - from) / span) as u32
    };
    let (red_index, green_index, blue_index) = if swap_rb { (2, 1, 0) } else { (0, 1, 2) };
    let mut at = 0usize;
    for y in crop.1..crop.3 {
        let row = usize::try_from(y).ok()?.checked_mul(source_width)?;
        let start = row.checked_add(source_left)?.checked_mul(4)?;
        let src_row = src_rgba.get(start..start.checked_add(row_bytes)?)?;
        let row_step = y - crop.1;
        let left = [
            lerp(colors[0][0], colors[3][0], row_step, span_y),
            lerp(colors[0][1], colors[3][1], row_step, span_y),
            lerp(colors[0][2], colors[3][2], row_step, span_y),
            lerp(colors[0][3], colors[3][3], row_step, span_y),
        ];
        let right = [
            lerp(colors[1][0], colors[2][0], row_step, span_y),
            lerp(colors[1][1], colors[2][1], row_step, span_y),
            lerp(colors[1][2], colors[2][2], row_step, span_y),
            lerp(colors[1][3], colors[2][3], row_step, span_y),
        ];
        let mut ramps = [
            ColorRamp::new(left[0] as u8, right[0] as u8, span_x),
            ColorRamp::new(left[1] as u8, right[1] as u8, span_x),
            ColorRamp::new(left[2] as u8, right[2] as u8, span_x),
            ColorRamp::new(left[3] as u8, right[3] as u8, span_x),
        ];
        for pixel in src_row.as_chunks::<4>().0 {
            rgba[at] = ((u32::from(pixel[red_index]) * ramps[0].value()) / divisor).min(255) as u8;
            rgba[at + 1] =
                ((u32::from(pixel[green_index]) * ramps[1].value()) / divisor).min(255) as u8;
            rgba[at + 2] =
                ((u32::from(pixel[blue_index]) * ramps[2].value()) / divisor).min(255) as u8;
            rgba[at + 3] = ((u32::from(pixel[3]) * ramps[3].value()) / divisor).min(255) as u8;
            at += 4;
            ramps[0].step();
            ramps[1].step();
            ramps[2].step();
            ramps[3].step();
        }
    }
    Some(BitmapState::new(width, height, rgba))
}

/// Incremental horizontal colour ramp without per-pixel division.
struct ColorRamp {
    from: i32,
    sign: i32,
    whole: i32,
    remainder: i32,
    span: i32,
    column: i32,
    whole_sum: i32,
    remainder_sum: i32,
}

impl ColorRamp {
    fn new(from: u8, to: u8, span: i32) -> Self {
        let delta = i32::from(to) - i32::from(from);
        let distance = delta.abs();
        Self {
            from: i32::from(from),
            sign: delta.signum(),
            whole: distance / span,
            remainder: distance % span,
            span,
            column: 0,
            whole_sum: 0,
            remainder_sum: 0,
        }
    }

    fn value(&self) -> u32 {
        (self.from + self.sign * (self.whole_sum + self.remainder_sum / self.span)) as u32
    }

    fn step(&mut self) {
        self.column += 1;
        self.whole_sum += self.whole;
        self.remainder_sum += self.remainder;
    }
}

/// The normalized 1-D Gaussian kernel of `radius` taps for the given `sigma`.
fn gaussian_kernel(radius: i32, sigma: f32) -> Vec<f32> {
    let size = (2 * radius + 1) as usize;
    let mut kernel = vec![0.0f32; size];
    let r2 = 2.0 * sigma * sigma;
    let mut sum = 0.0f32;
    for (i, k) in kernel.iter_mut().enumerate() {
        let x = i as i32 - radius;
        *k = (-(x * x) as f32 / r2).exp();
        sum += *k;
    }
    if sum != 0.0 {
        for k in &mut kernel {
            *k /= sum;
        }
    }
    kernel
}

/// Separable Gaussian blur over the clip region (`Layer.gaussianBlur`).
/// Pixels outside the region clamp to the edge.
pub fn gaussian_blur(bitmap: &mut BitmapState, rect: RectI, radius: i32, sigma: f32) {
    if radius <= 0 || sigma <= 0.0 {
        return;
    }
    if !pixels_usable(bitmap, "gaussianBlur") {
        return;
    }
    let Some((x0, y0, x1, y1)) = intersect(bitmap, rect) else {
        return;
    };
    let kernel = gaussian_kernel(radius, sigma);
    let r = radius;
    let mut tmp = bitmap.rgba.clone();
    let w = bitmap.width as i32;
    let h = bitmap.height as i32;
    let at = |buf: &[u8], x: i32, y: i32| -> [u8; 4] {
        let cx = x.clamp(0, w - 1) as usize;
        let cy = y.clamp(0, h - 1) as usize;
        let i = (cy * w as usize + cx) * 4;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    // Horizontal pass: src -> tmp.
    for y in y0..y1 {
        for x in x0..x1 {
            let mut acc = [0.0f32; 4];
            for (ki, &k) in kernel.iter().enumerate() {
                let p = at(&bitmap.rgba, x - r + ki as i32, y);
                for (c, a) in acc.iter_mut().enumerate() {
                    *a += f32::from(p[c]) * k;
                }
            }
            let i = ((y as usize) * bitmap.width as usize + x as usize) * 4;
            for (c, &a) in acc.iter().enumerate() {
                tmp[i + c] = a.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    // Vertical pass: tmp -> bitmap.
    for y in y0..y1 {
        for x in x0..x1 {
            let mut acc = [0.0f32; 4];
            for (ki, &k) in kernel.iter().enumerate() {
                let p = at(&tmp, x, y - r + ki as i32);
                for (c, a) in acc.iter_mut().enumerate() {
                    *a += f32::from(p[c]) * k;
                }
            }
            let i = ((y as usize) * bitmap.width as usize + x as usize) * 4;
            for (c, &a) in acc.iter().enumerate() {
                bitmap.rgba[i + c] = a.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    // The pass wrote inside the clipped rectangle alone: the samples outside
    // it clamp to the edge and are read, not written.
    bitmap.mark_dirty_rect(clipped_region((x0, y0, x1, y1)));
}

/// The blend a pass applies.
///
/// The variants name the per-pixel kernels the engine runs. The kernels work
/// on the 32-bit ARGB word (`0xAARRGGBB`) with unsigned arithmetic, so a
/// channel mix borrows across the red and blue lanes and every shift is
/// logical; the scene's straight-alpha RGBA8 bytes are converted at the
/// boundary.
///
/// The Photoshop family is the exception: its kernels come from the render
/// pipeline's shared table of per-channel functions, which mixes one channel
/// at a time.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModeKernel {
    /// The source replaces the destination, alpha included.
    Copy,
    /// The plain source-over: the source's alpha mixes the colours and the
    /// destination's alpha is recomputed from the source's alpha.
    SourceOver,
    /// The plain source-over with the destination's alpha held.
    SourceOverHold,
    /// The source replaces the destination's colour; the destination's alpha
    /// is kept.
    CopyColor,
    /// The source is copied as an opaque image: its alpha byte becomes
    /// opaque.
    CopyOpaque,
    /// The constant-alpha blend: the opacity mixes the source's colour into
    /// the destination's and the destination's alpha is dropped.
    ConstAlpha,
    /// The constant-alpha blend on an alpha destination: the destination's
    /// alpha takes part in the mix and is written back.
    ConstAlphaOnAlpha,
    /// The constant-alpha blend on an additive-alpha destination.
    ConstAlphaOnAddAlpha,
    /// The alpha blend: the source's alpha mixes the colours and the
    /// destination's alpha is kept.
    Alpha,
    /// The alpha blend on an alpha destination: the destination's alpha takes
    /// part in the mix and is written back.
    AlphaOnAlpha,
    /// The alpha blend on an additive-alpha destination: the source's colour
    /// is premultiplied by its alpha first.
    AlphaOnAddAlpha,
    /// The additive-alpha blend: the source is added to the destination
    /// scaled by the source's remaining alpha.
    AddAlpha,
    /// The additive-alpha blend on an additive-alpha destination.
    AddAlphaOnAddAlpha,
    /// The additive blend: the saturating sum of the two words.
    Add,
    /// The subtractive blend: the saturating difference of the destination
    /// and the source's complement.
    Sub,
    /// The multiplicative blend; the destination's alpha is dropped.
    Mul,
    /// The multiplicative blend with the destination's alpha kept.
    MulHoldAlpha,
    /// The colour-dodge blend: the destination scaled by the reciprocal of
    /// the source's complement.
    Dodge,
    /// The darken blend: the smaller of the two colour lanes.
    Darken,
    /// The lighten blend: the larger of the two colour lanes.
    Lighten,
    /// The screen blend: the complement of the product of the two
    /// complements.
    Screen,
    /// The Photoshop normal blend.
    PsNormal,
    /// The Photoshop additive blend.
    PsAdditive,
    /// The Photoshop subtractive blend (linear burn).
    PsSubtractive,
    /// The Photoshop multiplicative blend.
    PsMultiplicative,
    /// The Photoshop screen blend.
    PsScreen,
    /// The Photoshop overlay blend.
    PsOverlay,
    /// The Photoshop hard-light blend.
    PsHardLight,
    /// The Photoshop soft-light blend.
    PsSoftLight,
    /// The Photoshop colour-dodge blend.
    PsColorDodge,
    /// The legacy Photoshop 5.x colour-dodge blend.
    PsColorDodge5,
    /// The Photoshop colour-burn blend.
    PsColorBurn,
    /// The Photoshop lighten blend.
    PsLighten,
    /// The Photoshop darken blend.
    PsDarken,
    /// The Photoshop difference blend.
    PsDifference,
    /// The legacy Photoshop 5.x difference blend.
    PsDifference5,
    /// The Photoshop exclusion blend.
    PsExclusion,
}

/// The blt method the operation mode and the destination's alpha select.
///
/// The three alpha storages stand for the three draw faces the blend
/// methods distinguish: the alpha face, the opaque face and the
/// additive-alpha face.
enum BltMethod {
    /// The copy of the source, alpha included.
    Copy,
    /// The copy of the source read as an opaque image.
    CopyOnAlpha,
    /// The copy of the source read as an opaque image, onto a destination
    /// that stores an additive alpha.
    CopyOnAddAlpha,
    /// The alpha blend that ignores the destination's alpha.
    Alpha,
    /// The alpha blend that reads the destination's alpha.
    AlphaOnAlpha,
    /// The alpha blend onto a destination that stores an additive alpha.
    AlphaOnAddAlpha,
    /// The additive-alpha blend that ignores the destination's alpha.
    AddAlpha,
    /// The additive-alpha blend onto a destination that stores an additive
    /// alpha.
    AddAlphaOnAddAlpha,
    /// The additive-alpha blend onto an alpha destination; the blend has no
    /// implementation.
    AddAlphaOnAlpha,
    /// The additive blend.
    Add,
    /// The subtractive blend.
    Sub,
    /// The multiplicative blend.
    Mul,
    /// The colour-dodge blend.
    Dodge,
    /// The darken blend.
    Darken,
    /// The lighten blend.
    Lighten,
    /// The screen blend.
    Screen,
    /// A Photoshop-family blend.
    Photoshop(ModeKernel),
}

/// The outcome of resolving a pass's blend.
pub(crate) enum Blend {
    /// The pass blends with this kernel.
    Kernel(ModeKernel),
    /// The blend has no method for this combination, so the pass draws
    /// nothing.
    NoMethod,
    /// The operation mode is not one the engine knows.
    UnknownMode,
}

/// The blt method the operation mode and the destination's alpha select.
///
/// `treat_as_opaque` marks the copy of a source that is read as an opaque
/// image: the plain copy keeps the source's alpha, the opaque copy does not.
fn blt_method_for(mode: i64, treat_as_opaque: bool, dst_alpha: DestAlpha) -> Option<BltMethod> {
    Some(match mode {
        1 => {
            if treat_as_opaque {
                match dst_alpha {
                    DestAlpha::Straight => BltMethod::CopyOnAlpha,
                    DestAlpha::Additive => BltMethod::CopyOnAddAlpha,
                    DestAlpha::Opaque => BltMethod::Copy,
                }
            } else {
                BltMethod::Copy
            }
        }
        2 => match dst_alpha {
            DestAlpha::Straight => BltMethod::AlphaOnAlpha,
            DestAlpha::Additive => BltMethod::AlphaOnAddAlpha,
            DestAlpha::Opaque => BltMethod::Alpha,
        },
        12 => match dst_alpha {
            DestAlpha::Straight => BltMethod::AddAlphaOnAlpha,
            DestAlpha::Additive => BltMethod::AddAlphaOnAddAlpha,
            DestAlpha::Opaque => BltMethod::AddAlpha,
        },
        3 => BltMethod::Add,
        4 => BltMethod::Sub,
        5 => BltMethod::Mul,
        8 => BltMethod::Dodge,
        9 => BltMethod::Darken,
        10 => BltMethod::Lighten,
        11 => BltMethod::Screen,
        13 => BltMethod::Photoshop(ModeKernel::PsNormal),
        14 => BltMethod::Photoshop(ModeKernel::PsAdditive),
        15 => BltMethod::Photoshop(ModeKernel::PsSubtractive),
        16 => BltMethod::Photoshop(ModeKernel::PsMultiplicative),
        17 => BltMethod::Photoshop(ModeKernel::PsScreen),
        18 => BltMethod::Photoshop(ModeKernel::PsOverlay),
        19 => BltMethod::Photoshop(ModeKernel::PsHardLight),
        20 => BltMethod::Photoshop(ModeKernel::PsSoftLight),
        21 => BltMethod::Photoshop(ModeKernel::PsColorDodge),
        22 => BltMethod::Photoshop(ModeKernel::PsColorDodge5),
        23 => BltMethod::Photoshop(ModeKernel::PsColorBurn),
        24 => BltMethod::Photoshop(ModeKernel::PsLighten),
        25 => BltMethod::Photoshop(ModeKernel::PsDarken),
        26 => BltMethod::Photoshop(ModeKernel::PsDifference),
        27 => BltMethod::Photoshop(ModeKernel::PsDifference5),
        28 => BltMethod::Photoshop(ModeKernel::PsExclusion),
        _ => return None,
    })
}

/// The kernel a blt method runs at the given opacity and hold-alpha flag.
///
/// The full opacity runs the plain kernel of the method; a lower opacity runs
/// the faded one. The hold-alpha flag selects the spelling that keeps the
/// destination's alpha where the method has two.
fn kernel_for(method: BltMethod, opa: u8, hold_alpha: bool) -> Blend {
    match method {
        BltMethod::Copy => {
            if opa == 255 {
                if hold_alpha {
                    Blend::Kernel(ModeKernel::CopyColor)
                } else {
                    Blend::Kernel(ModeKernel::Copy)
                }
            } else {
                Blend::Kernel(ModeKernel::ConstAlpha)
            }
        }
        BltMethod::CopyOnAlpha => {
            if opa == 255 {
                if hold_alpha {
                    Blend::Kernel(ModeKernel::CopyColor)
                } else {
                    Blend::Kernel(ModeKernel::CopyOpaque)
                }
            } else {
                Blend::Kernel(ModeKernel::ConstAlphaOnAlpha)
            }
        }
        BltMethod::CopyOnAddAlpha => {
            if opa == 255 {
                if hold_alpha {
                    // The method table has no entry for this pair, so the
                    // pass draws nothing.
                    Blend::NoMethod
                } else {
                    Blend::Kernel(ModeKernel::CopyOpaque)
                }
            } else {
                Blend::Kernel(ModeKernel::ConstAlphaOnAddAlpha)
            }
        }
        BltMethod::Alpha => Blend::Kernel(ModeKernel::Alpha),
        BltMethod::AlphaOnAlpha => Blend::Kernel(ModeKernel::AlphaOnAlpha),
        BltMethod::AlphaOnAddAlpha => Blend::Kernel(ModeKernel::AlphaOnAddAlpha),
        BltMethod::AddAlpha => Blend::Kernel(ModeKernel::AddAlpha),
        BltMethod::AddAlphaOnAddAlpha => Blend::Kernel(ModeKernel::AddAlphaOnAddAlpha),
        // The additive-alpha blend onto an alpha destination has no
        // implementation.
        BltMethod::AddAlphaOnAlpha => Blend::NoMethod,
        BltMethod::Add => Blend::Kernel(ModeKernel::Add),
        BltMethod::Sub => Blend::Kernel(ModeKernel::Sub),
        BltMethod::Mul => Blend::Kernel(if hold_alpha {
            ModeKernel::MulHoldAlpha
        } else {
            ModeKernel::Mul
        }),
        BltMethod::Dodge => Blend::Kernel(ModeKernel::Dodge),
        BltMethod::Darken => Blend::Kernel(ModeKernel::Darken),
        BltMethod::Lighten => Blend::Kernel(ModeKernel::Lighten),
        BltMethod::Screen => Blend::Kernel(ModeKernel::Screen),
        BltMethod::Photoshop(kernel) => Blend::Kernel(kernel),
    }
}

/// The kernel a pass applies, from the operation mode, the destination's
/// stored alpha, the opacity and the hold-alpha flag.
fn resolve_kernel_on(
    mode: i64,
    opa: u8,
    treat_as_opaque: bool,
    hold_alpha: bool,
    dst_alpha: DestAlpha,
) -> Blend {
    let Some(method) = blt_method_for(mode, treat_as_opaque, dst_alpha) else {
        return Blend::UnknownMode;
    };
    kernel_for(method, opa, hold_alpha)
}

/// The blend a pass applies.
///
/// A pass resolves its blend once and hands the row to it, so the row's
/// pixels never dispatch on the operation mode: the operation mode's
/// arithmetic is monomorphized, one loop per mode.
trait BandBlend {
    /// Blends the source row into the destination row, in place.
    ///
    /// The source answers the colour of each destination pixel; a `None`
    /// leaves the destination pixel as it is.
    fn blend_row(
        &self,
        kernel: ModeKernel,
        opa: u8,
        source: &mut impl Iterator<Item = Option<[u8; 4]>>,
        destination: &mut [[u8; 4]],
    );

    /// Applies the blend to a whole row of source and destination bytes,
    /// when the blend has a block-wise form.
    ///
    /// The plain source-over has one: a block whose source is wholly opaque
    /// copies and a block whose source is wholly transparent leaves the
    /// destination alone, which is exactly what the source-over's own
    /// arithmetic gives for those blocks. The alpha blend has one too: an
    /// opaque source gives the same weight at every destination alpha, and a
    /// transparent source leaves the destination alone where the
    /// destination's alpha is not zero.
    ///
    /// Returns whether the row was applied; a row that was not applied is
    /// left to the row loop.
    fn blend_blocks(
        &self,
        _kernel: ModeKernel,
        _opa: u8,
        _source: &[u8],
        _destination: &mut [u8],
    ) -> bool {
        false
    }
}

/// The source replaces the destination.
struct ReplaceBlend;

impl BandBlend for ReplaceBlend {
    fn blend_row(
        &self,
        _kernel: ModeKernel,
        _opa: u8,
        source: &mut impl Iterator<Item = Option<[u8; 4]>>,
        destination: &mut [[u8; 4]],
    ) {
        for (destination, source) in row_pairs(source, destination) {
            *destination = source;
        }
    }
}

/// A numeric operation mode with its own per-pixel kernel.
struct ModeBlend;

impl BandBlend for ModeBlend {
    fn blend_row(
        &self,
        kernel: ModeKernel,
        opa: u8,
        source: &mut impl Iterator<Item = Option<[u8; 4]>>,
        destination: &mut [[u8; 4]],
    ) {
        blend_row_by_mode(kernel, opa, source, destination);
    }

    fn blend_blocks(
        &self,
        kernel: ModeKernel,
        opa: u8,
        source: &[u8],
        destination: &mut [u8],
    ) -> bool {
        source_over_row(kernel, source, destination, opa)
            || alpha_blend_blocks(kernel, opa, source, destination)
    }
}

/// The blend a plane selection applies.
///
/// The colour planes and the alpha plane are copied from the source; the
/// planes the selection leaves out keep the destination's values.
struct PlaneBlend {
    /// The planes the copy takes from the source.
    plane: u8,
}

impl BandBlend for PlaneBlend {
    fn blend_row(
        &self,
        _kernel: ModeKernel,
        _opa: u8,
        source: &mut impl Iterator<Item = Option<[u8; 4]>>,
        destination: &mut [[u8; 4]],
    ) {
        for (destination, source) in row_pairs(source, destination) {
            if self.plane & COPY_MAIN != 0 {
                destination[0..3].copy_from_slice(&source[0..3]);
            }
            if self.plane & COPY_MASK != 0 {
                destination[3] = source[3];
            }
        }
    }
}

/// The blend a pass's operation mode applies.
#[derive(Clone, Copy)]
enum AffineBlend {
    /// The source replaces the destination.
    Replace,
    /// The plain source-over composite.
    ///
    /// The GDI+ drawing path composites the drawn image over the destination
    /// this way; that composite is not one of the operation-mode blends.
    SourceOver,
    /// A numeric operation mode with its own per-pixel kernel.
    Mode,
}

/// The blend an operation mode applies, resolved once per pass.
fn affine_blend(kernel: ModeKernel) -> AffineBlend {
    match kernel {
        ModeKernel::Copy => AffineBlend::Replace,
        _ => AffineBlend::Mode,
    }
}

/// The source is composited over the destination with the plain source-over.
struct SourceOverBlend;

impl BandBlend for SourceOverBlend {
    fn blend_row(
        &self,
        _kernel: ModeKernel,
        opa: u8,
        source: &mut impl Iterator<Item = Option<[u8; 4]>>,
        destination: &mut [[u8; 4]],
    ) {
        for (destination, source) in row_pairs(source, destination) {
            blend_pixel_at(destination, source, 255, opa);
        }
    }

    fn blend_blocks(
        &self,
        kernel: ModeKernel,
        opa: u8,
        source: &[u8],
        destination: &mut [u8],
    ) -> bool {
        source_over_row(kernel, source, destination, opa)
    }
}

/// The row-wide form of the plain source-over.
///
/// The source-over's own arithmetic copies a wholly opaque source and leaves
/// a wholly transparent one alone, so a block of either kind needs no
/// per-pixel work. The block pass reads the source's alpha to tell the
/// blocks apart; a block that is neither is left to the per-pixel loop.
///
/// Returns whether the row was applied. A row the block pass could not
/// finish is left as the block pass left it, and the per-pixel loop blends
/// it again: the source-over is idempotent over a block it has already
/// copied or skipped.
fn source_over_row(kernel: ModeKernel, source: &[u8], destination: &mut [u8], opa: u8) -> bool {
    if kernel != ModeKernel::SourceOver || opa != 255 {
        return false;
    }
    #[cfg(feature = "simd-experiment")]
    {
        crate::simd::source_over_row(source, destination)
    }
    #[cfg(not(feature = "simd-experiment"))]
    {
        let _ = (source, destination);
        false
    }
}

/// The block-wise form of the alpha blend.
///
/// The alpha blend's weight table holds 255 for an opaque source at every
/// destination alpha, so an opaque source gives the same mix for every
/// destination; and a transparent source leaves the destination alone where
/// the destination's alpha is not zero, because the weight is zero there. A
/// row of such blocks needs no per-pixel work.
///
/// The mix of an opaque block is not idempotent, so the block pass applies
/// nothing unless every block of the row qualifies.
fn alpha_blend_blocks(kernel: ModeKernel, opa: u8, source: &[u8], destination: &mut [u8]) -> bool {
    if opa != 255 {
        return false;
    }
    match kernel {
        // The alpha blend on an opaque destination holds the destination's
        // alpha; the one on an alpha destination writes the weight table's
        // alpha, which an opaque source leaves at 255.
        ModeKernel::Alpha => alpha_blend_row(source, destination, true),
        ModeKernel::AlphaOnAlpha => alpha_blend_row(source, destination, false),
        _ => false,
    }
}

/// The block-wise form of the alpha blend, when the build has the block
/// pass.
#[cfg(feature = "simd-experiment")]
fn alpha_blend_row(source: &[u8], destination: &mut [u8], hold_alpha: bool) -> bool {
    crate::simd::alpha_blend_row(source, destination, hold_alpha)
}

/// The block-wise form of the alpha blend, without the block pass.
#[cfg(not(feature = "simd-experiment"))]
fn alpha_blend_row(_source: &[u8], _destination: &mut [u8], _hold_alpha: bool) -> bool {
    false
}

// ---------------------------------------------------------------------------
// The one blend pass
//
// Every operation that mixes a source into a destination rectangle goes
// through this pass. The bounds are resolved once — the clipped
// destination rectangle, the source's placement on it and the source's row
// for every destination row — and every destination row is then walked with
// a pointer, so the per-pixel loop pays neither a bounds check nor a
// bitmap accessor.
// ---------------------------------------------------------------------------

/// What a pass does with a destination pixel the source does not reach.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unreached {
    /// The pixel keeps the value it had.
    Keep,
    /// The pixel is blended with the transparent miss value, the way a
    /// source pixel outside the source bitmap reads.
    Transparent,
}

/// The source of a blend pass.
///
/// The source answers the colour of the destination pixels of one row. A row
/// source reads a contiguous run of the source bitmap; a sampled source
/// answers a pixel at a time.
trait PassSource {
    /// Prepares the source for the destination row at `row` and the
    /// destination columns `[left, right)` the pass walks.
    fn begin_row(&mut self, row: i32, left: i32, right: i32);
    /// The destination columns the source reaches on this row. The columns
    /// outside the range hold no source colour.
    fn reached(&self) -> std::ops::Range<i32>;
    /// The source's run for the reached columns of the row, when the source
    /// is a contiguous run of the source bitmap.
    fn run(&self) -> Option<&[u8]>;
    /// The colours of the reached pixels, in order. A `None` leaves the
    /// destination pixel as it is.
    fn colours(&mut self) -> impl Iterator<Item = Option<[u8; 4]>>;
}

/// The source of a pass that reads a contiguous run of a source bitmap.
///
/// The source rectangle maps one-to-one onto the destination rectangle, so
/// the run of a destination row is the run of the matching source row. A
/// source row outside the source bitmap, and a source column outside it,
/// hold no colour.
struct RowPixels<'a> {
    /// The source bitmap.
    bitmap: &'a BitmapState,
    /// The source rectangle, in the source bitmap's coordinates.
    rectangle: RectI,
    /// The source's origin on the destination.
    origin: (i32, i32),
    /// The run of the row the pass is walking.
    run: &'a [u8],
    /// The destination columns the run covers.
    reached: std::ops::Range<i32>,
}

impl<'a> RowPixels<'a> {
    /// A source that reads `bitmap[rectangle]` at `origin` on the
    /// destination.
    fn new(bitmap: &'a BitmapState, rectangle: RectI, origin: (i32, i32)) -> Self {
        Self {
            bitmap,
            rectangle,
            origin,
            run: &[],
            reached: 0..0,
        }
    }

    /// The source's row for the destination row `row`, or `None` when the
    /// source row is outside the source bitmap.
    fn source_row(&self, row: i32) -> Option<i64> {
        let source_row = i64::from(self.rectangle.1) + i64::from(row) - i64::from(self.origin.1);
        (source_row >= 0 && source_row < i64::from(self.bitmap.height)).then_some(source_row)
    }
}

impl PassSource for RowPixels<'_> {
    fn begin_row(&mut self, row: i32, left: i32, right: i32) {
        let Some(source_row) = self.source_row(row) else {
            self.run = &[];
            self.reached = 0..0;
            return;
        };
        // The source columns the destination columns `[left, right)` read.
        let first = i64::from(self.rectangle.0) + i64::from(left) - i64::from(self.origin.0);
        let last = i64::from(self.rectangle.0) + i64::from(right) - i64::from(self.origin.0);
        let inside_first = first.max(0);
        let inside_last = last.min(i64::from(self.bitmap.width));
        if inside_first >= inside_last {
            self.run = &[];
            self.reached = 0..0;
            return;
        }
        let pitch = i64::from(self.bitmap.width) * 4;
        let Some(offset) = usize::try_from(source_row * pitch + inside_first * 4).ok() else {
            self.run = &[];
            self.reached = 0..0;
            return;
        };
        let Some(length) = usize::try_from((inside_last - inside_first) * 4).ok() else {
            self.run = &[];
            self.reached = 0..0;
            return;
        };
        let Some(run) = self.bitmap.rgba.get(offset..offset + length) else {
            self.run = &[];
            self.reached = 0..0;
            return;
        };
        self.run = run;
        let origin = i64::from(self.origin.0);
        let rectangle = i64::from(self.rectangle.0);
        let Some(first_column) = i32::try_from(origin + inside_first - rectangle).ok() else {
            self.run = &[];
            self.reached = 0..0;
            return;
        };
        let Some(last_column) = i32::try_from(origin + inside_last - rectangle).ok() else {
            self.run = &[];
            self.reached = 0..0;
            return;
        };
        self.reached = first_column..last_column;
    }

    fn reached(&self) -> std::ops::Range<i32> {
        self.reached.clone()
    }

    fn run(&self) -> Option<&[u8]> {
        (!self.run.is_empty()).then_some(self.run)
    }

    fn colours(&mut self) -> impl Iterator<Item = Option<[u8; 4]>> {
        let run = self.run;
        run.as_chunks::<4>().0.iter().copied().map(Some)
    }
}

/// The source of a pass that answers a pixel at a time.
///
/// The sampler resolves the colour of the destination pixel at a column of
/// the row the pass is walking. A `None` leaves the destination pixel as it
/// is.
struct Sampled<F> {
    /// The sampler: the colour of the destination pixel at a column and a
    /// row.
    sampler: F,
    /// The row the pass is walking.
    row: i32,
    /// The column the next colour answers.
    column: i32,
}

/// The colours of one row of a sampled source.
///
/// The iterator answers a colour for every column of the row; a `None` is a
/// colour that leaves the destination pixel as it is, not the end of the
/// row.
struct SampledColours<'a, F> {
    /// The sampler.
    sampler: &'a F,
    /// The row the pass is walking.
    row: i32,
    /// The column the next colour answers.
    column: i32,
}

impl<F: Fn(i32, i32) -> Option<[u8; 4]>> Iterator for SampledColours<'_, F> {
    type Item = Option<[u8; 4]>;

    fn next(&mut self) -> Option<Self::Item> {
        let column = self.column;
        self.column = self.column.saturating_add(1);
        Some((self.sampler)(column, self.row))
    }
}

impl<F> Sampled<F> {
    /// A source that answers its pixels with `sampler`.
    fn new(sampler: F) -> Self {
        Self {
            sampler,
            row: 0,
            column: 0,
        }
    }
}

impl<F: Fn(i32, i32) -> Option<[u8; 4]>> PassSource for Sampled<F> {
    fn begin_row(&mut self, row: i32, left: i32, _right: i32) {
        self.row = row;
        self.column = left;
    }

    fn reached(&self) -> std::ops::Range<i32> {
        i32::MIN..i32::MAX
    }

    fn run(&self) -> Option<&[u8]> {
        None
    }

    fn colours(&mut self) -> impl Iterator<Item = Option<[u8; 4]>> {
        SampledColours {
            sampler: &self.sampler,
            row: self.row,
            column: self.column,
        }
    }
}

/// One blend pass over a rectangle of a destination bitmap.
///
/// The pass resolves the bounds once — the clipped destination rectangle,
/// the source's placement on it and the source's row for every destination
/// row — and then walks every destination row with a pointer.
struct BlendPass<'a, S: PassSource, B: BandBlend> {
    /// The destination bitmap the pass writes.
    destination: &'a mut BitmapState,
    /// The clipped destination rectangle: `(left, top, right, bottom)`.
    rectangle: RectI,
    /// The source of the pass.
    source: S,
    /// The blend the pass applies.
    blend: B,
    /// The kernel the blend runs.
    kernel: ModeKernel,
    /// The opacity the blend runs at.
    opa: u8,
    /// What the pass does with a destination pixel the source does not
    /// reach.
    unreached: Unreached,
}

impl<S: PassSource, B: BandBlend> BlendPass<'_, S, B> {
    /// Runs the pass over every row of the rectangle.
    fn run(self) {
        let BlendPass {
            destination,
            rectangle,
            mut source,
            blend,
            kernel,
            opa,
            unreached,
        } = self;
        let (left, top, right, bottom) = rectangle;
        if left >= right || top >= bottom {
            return;
        }
        let Some(pitch) = usize::try_from(destination.width)
            .ok()
            .and_then(|width| width.checked_mul(4))
        else {
            return;
        };
        let (Ok(left_index), Ok(right_index)) = (usize::try_from(left), usize::try_from(right))
        else {
            return;
        };
        let Some(bytes) = right_index
            .checked_sub(left_index)
            .and_then(|width| width.checked_mul(4))
        else {
            return;
        };
        for row in top..bottom {
            let Ok(index) = usize::try_from(row) else {
                continue;
            };
            let Some(start) = index
                .checked_mul(pitch)
                .and_then(|row| row.checked_add(left_index.checked_mul(4)?))
            else {
                continue;
            };
            let Some(end) = start.checked_add(bytes) else {
                continue;
            };
            let Some(destination_row) = destination.rgba.get_mut(start..end) else {
                continue;
            };
            source.begin_row(row, left, right);
            let reached = source.reached();
            let first = reached.start.clamp(left, right);
            let last = reached.end.clamp(left, right);
            if first >= last {
                // The source reaches no pixel of this row.
                if unreached == Unreached::Transparent {
                    blend_unreached(&blend, kernel, opa, destination_row);
                }
                continue;
            }
            let Some(prefix) = usize::try_from(first - left)
                .ok()
                .and_then(|width| width.checked_mul(4))
            else {
                continue;
            };
            let Some(middle) = usize::try_from(last - first)
                .ok()
                .and_then(|width| width.checked_mul(4))
            else {
                continue;
            };
            let (head, rest) = destination_row.split_at_mut(prefix);
            let (reached_row, tail) = rest.split_at_mut(middle);
            if unreached == Unreached::Transparent {
                blend_unreached(&blend, kernel, opa, head);
            }
            // The block-wise form of the blend, when it has one and the
            // source is a contiguous run: the blocks it copied, mixed or
            // skipped need no per-pixel work.
            let mut blended = false;
            if let Some(source_run) = source.run()
                && blend.blend_blocks(kernel, opa, source_run, reached_row)
            {
                blended = true;
            }
            if !blended {
                let reached_pixels = reached_row.as_chunks_mut::<4>().0;
                let mut colours = source.colours();
                blend.blend_row(kernel, opa, &mut colours, reached_pixels);
            }
            if unreached == Unreached::Transparent {
                blend_unreached(&blend, kernel, opa, tail);
            }
        }
    }
}

/// Blends the transparent miss value into the pixels the source does not
/// reach.
fn blend_unreached<B: BandBlend>(blend: &B, kernel: ModeKernel, opa: u8, pixels: &mut [u8]) {
    let count = pixels.len() / 4;
    let mut source = std::iter::repeat_n(Some([0, 0, 0, 0]), count);
    let pixels = pixels.as_chunks_mut::<4>().0;
    blend.blend_row(kernel, opa, &mut source, pixels);
}

/// Runs one blend pass over a destination rectangle.
///
/// The rectangle is the destination's own clipped rectangle; the pass writes
/// inside it alone.
fn blend_pass<S: PassSource, B: BandBlend>(
    destination: &mut BitmapState,
    rectangle: RectI,
    source: S,
    blend: B,
    kernel: ModeKernel,
    opa: u8,
    unreached: Unreached,
) {
    BlendPass {
        destination,
        rectangle,
        source,
        blend,
        kernel,
        opa,
        unreached,
    }
    .run();
}

// ---------------------------------------------------------------------------
// The per-pixel arithmetic
//
// The kernels run on the 32-bit ARGB word (`0xAARRGGBB`) with unsigned
// arithmetic: a channel mix borrows across the red and blue lanes, and every
// shift is logical. The straight-alpha RGBA8 bytes of the scene are
// converted at the boundary.
//
// The Photoshop family's kernels are the render pipeline's per-channel
// functions; they mix one channel at a time and hold the destination's
// alpha.
// ---------------------------------------------------------------------------

/// The 32-bit ARGB word of a straight-alpha RGBA pixel.
fn argb_word(pixel: [u8; 4]) -> u32 {
    (u32::from(pixel[3]) << 24)
        | (u32::from(pixel[0]) << 16)
        | (u32::from(pixel[1]) << 8)
        | u32::from(pixel[2])
}

/// The straight-alpha RGBA pixel of a 32-bit ARGB word.
fn word_pixel(word: u32) -> [u8; 4] {
    [
        (word >> 16) as u8,
        (word >> 8) as u8,
        word as u8,
        (word >> 24) as u8,
    ]
}

/// The lookup tables the alpha blends read.
///
/// `opacity_on_opacity` is the effective source weight of a (source alpha,
/// destination alpha) pair: `(sa / da) / (1 - sa + sa / da)` in single
/// precision, truncated to a byte. `negative_mul` is the destination alpha a
/// blend leaves: `255 - (255 - da) * (255 - sa) / 255`. `reciprocal` is the
/// colour dodge's reciprocal per channel: `65536 / i`, and 65536 at the
/// zero index.
struct BlendTables {
    /// The effective source weight per (source alpha, destination alpha).
    opacity_on_opacity: [u8; 65536],
    /// The destination alpha a blend leaves per (source alpha, destination
    /// alpha).
    negative_mul: [u8; 65536],
    /// The colour dodge's reciprocal per channel.
    reciprocal: [u32; 256],
}

/// The lookup tables, built once on first use.
fn blend_tables() -> &'static BlendTables {
    static TABLES: std::sync::OnceLock<BlendTables> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        let mut tables = BlendTables {
            opacity_on_opacity: [0; 65536],
            negative_mul: [0; 65536],
            reciprocal: [0; 256],
        };
        // The zero index has no reciprocal; the value is 65536 there.
        tables.reciprocal[0] = 65536;
        for index in 1..256u16 {
            tables.reciprocal[usize::from(index)] = 65536 / u32::from(index);
        }
        for destination_alpha in 0..256u32 {
            for source_alpha in 0..256u32 {
                let weight = if destination_alpha == 0 {
                    255
                } else {
                    let at = destination_alpha as f32 / 255.0;
                    let bt = source_alpha as f32 / 255.0;
                    let mut c = bt / at;
                    c /= 1.0 - bt + c;
                    let value = (c * 255.0) as i32;
                    if value >= 256 { 255 } else { value as u8 }
                };
                let index = (source_alpha as usize) * 256 + destination_alpha as usize;
                tables.opacity_on_opacity[index] = weight;
                tables.negative_mul[index] =
                    (255 - (255 - destination_alpha) * (255 - source_alpha) / 255) as u8;
            }
        }
        tables
    })
}

/// The hold-alpha wrapper: the destination's alpha byte is kept.
fn hold_alpha(result: u32, destination: u32) -> u32 {
    (result & 0x00ff_ffff) | (destination & 0xff00_0000)
}

/// The byte-wise saturating difference of two words: the source's lane is
/// subtracted from the destination's lane and a lane that would go negative
/// stays at zero.
fn saturated_subtract(source: u32, destination: u32) -> u32 {
    let mut tmp = (source & destination).wrapping_add(((source ^ destination) >> 1) & 0x7f7f_7f7f)
        & 0x8080_8080;
    tmp = tmp.wrapping_shl(1).wrapping_sub(tmp >> 7);
    source.wrapping_add(destination).wrapping_sub(tmp) & tmp
}

/// The sign bit the blend functions read: the arithmetic shift of the
/// complement of `value - limit` by 31 bits, which is all ones when the value
/// is below the limit.
fn below_limit(value: u32, limit: u32) -> u32 {
    let complement = !value.wrapping_sub(limit);
    ((complement as i32) >> 31) as u32
}

/// The source's colour lanes scaled by the opacity.
///
/// The green lane and the red/blue lanes are scaled apart, so the carries of
/// one lane cannot reach the other.
fn fade_colour(source: u32, opa: u32) -> u32 {
    let green = ((source & 0x0000_ff00).wrapping_mul(opa) >> 8) & 0x0000_ff00;
    let red_blue = ((source & 0x00ff_00ff).wrapping_mul(opa) >> 8) & 0x00ff_00ff;
    green.wrapping_add(red_blue)
}

/// The whole word scaled by the opacity, the alpha lane included.
fn fade_word(source: u32, opa: u32) -> u32 {
    let red_blue = ((source & 0x00ff_00ff).wrapping_mul(opa) >> 8) & 0x00ff_00ff;
    let green_alpha = ((source >> 8) & 0x00ff_00ff).wrapping_mul(opa) & 0xff00_ff00;
    red_blue.wrapping_add(green_alpha)
}

/// The alpha blend: the source's alpha mixes the colours and the
/// destination's alpha is not read.
fn alpha_blend(destination: u32, source: u32, a: u32) -> u32 {
    let mut d1 = destination & 0x00ff_00ff;
    d1 =
        d1.wrapping_add((source & 0x00ff_00ff).wrapping_sub(d1).wrapping_mul(a) >> 8) & 0x00ff_00ff;
    let green = (destination & 0x0000_ff00).wrapping_add(
        (source & 0x0000_ff00)
            .wrapping_sub(destination & 0x0000_ff00)
            .wrapping_mul(a)
            >> 8,
    ) & 0x0000_ff00;
    d1.wrapping_add(green)
}

/// The colour mix the darken and lighten blends run below the full opacity:
/// the blended colour is mixed into the destination by the opacity.
fn mix_colour(destination: u32, blended: u32, opa: u32) -> u32 {
    let mut d1 = destination & 0x00ff_00ff;
    d1 = d1.wrapping_add((blended & 0x00ff_00ff).wrapping_sub(d1).wrapping_mul(opa) >> 8)
        & 0x00ff_00ff;
    let green = (destination & 0x0000_ff00).wrapping_add(
        (blended & 0x0000_ff00)
            .wrapping_sub(destination & 0x0000_ff00)
            .wrapping_mul(opa)
            >> 8,
    ) & 0x0000_ff00;
    d1.wrapping_add(green)
}

/// The additive-alpha blend: the source is added to the destination scaled by
/// the source's remaining alpha.
fn premultiplied_over(destination: u32, source: u32) -> u32 {
    let remaining = (!source) >> 24;
    let scaled = (((destination & 0x00ff_00ff).wrapping_mul(remaining) >> 8) & 0x00ff_00ff)
        .wrapping_add(((destination & 0x0000_ff00).wrapping_mul(remaining) >> 8) & 0x0000_ff00);
    saturated_add(scaled, source)
}

/// The premultiplied blend: the destination's alpha and the source's alpha
/// compose, and the source is added to the destination scaled by the source's
/// remaining alpha.
fn premultiplied_over_premultiplied(destination: u32, source: u32) -> u32 {
    let mut da = destination >> 24;
    let sa = source >> 24;
    da = da.wrapping_add(sa).wrapping_sub(da.wrapping_mul(sa) >> 8);
    da = da.wrapping_sub(da >> 8);
    let sa = sa ^ 0xff;
    let source = source & 0x00ff_ffff;
    let scaled = (((destination & 0x00ff_00ff).wrapping_mul(sa) >> 8) & 0x00ff_00ff)
        .wrapping_add(((destination & 0x0000_ff00).wrapping_mul(sa) >> 8) & 0x0000_ff00);
    da.wrapping_shl(24)
        .wrapping_add(saturated_add(scaled, source))
}

/// The colour of a straight-alpha pixel, premultiplied by its alpha.
fn premultiply(pixel: u32) -> u32 {
    let alpha = pixel >> 24;
    let colour = (((pixel & 0x0000_ff00).wrapping_mul(alpha) & 0x00ff_0000)
        .wrapping_add((pixel & 0x00ff_00ff).wrapping_mul(alpha) & 0xff00_ff00))
        >> 8;
    colour.wrapping_add(pixel & 0xff00_0000)
}

/// The constant-alpha blend: the opacity mixes the source's colour into the
/// destination's and the destination's alpha is dropped.
fn const_alpha_blend(destination: u32, source: u32, opa: u32) -> u32 {
    let mut d1 = destination & 0x00ff_00ff;
    d1 = d1.wrapping_add((source & 0x00ff_00ff).wrapping_sub(d1).wrapping_mul(opa) >> 8)
        & 0x00ff_00ff;
    let green = (destination & 0x0000_ff00).wrapping_add(
        (source & 0x0000_ff00)
            .wrapping_sub(destination & 0x0000_ff00)
            .wrapping_mul(opa)
            >> 8,
    ) & 0x0000_ff00;
    d1 | green
}

/// The constant-alpha blend on an alpha destination: the destination's alpha
/// takes part in the mix and is written back.
fn const_alpha_blend_on_alpha(
    destination: u32,
    source: u32,
    opa: u32,
    tables: &BlendTables,
) -> u32 {
    let index = (opa << 8) + (destination >> 24);
    let alpha = u32::from(tables.opacity_on_opacity[index as usize]);
    let mut d1 = destination & 0x00ff_00ff;
    d1 = d1.wrapping_add((source & 0x00ff_00ff).wrapping_sub(d1).wrapping_mul(alpha) >> 8)
        & 0x00ff_00ff;
    d1 = d1.wrapping_add(u32::from(tables.negative_mul[index as usize]) << 24);
    let green = (destination & 0x0000_ff00).wrapping_add(
        (source & 0x0000_ff00)
            .wrapping_sub(destination & 0x0000_ff00)
            .wrapping_mul(alpha)
            >> 8,
    ) & 0x0000_ff00;
    d1 | green
}

/// The constant-alpha blend on an additive-alpha destination: the source is
/// added to the destination, which is faded by the opacity.
fn const_alpha_blend_on_add_alpha(destination: u32, source: u32, opa: u32) -> u32 {
    premultiplied_over_premultiplied(destination, (source & 0x00ff_ffff) | (opa << 24))
}

/// The alpha blend: the source's alpha mixes the colours and the
/// destination's alpha is kept.
fn alpha_blend_keep_alpha(destination: u32, source: u32, opa: u32) -> u32 {
    let a = if opa == 255 {
        source >> 24
    } else {
        ((source >> 24) * opa) >> 8
    };
    hold_alpha(alpha_blend(destination, source, a), destination)
}

/// The alpha blend on an alpha destination: the destination's alpha takes
/// part in the mix and is written back.
fn alpha_blend_on_alpha(destination: u32, source: u32, opa: u32, tables: &BlendTables) -> u32 {
    let index = if opa == 255 {
        ((source >> 16) & 0xff00) + (destination >> 24)
    } else {
        (((source >> 24) * opa) & 0xff00) + (destination >> 24)
    };
    let weight = u32::from(tables.opacity_on_opacity[index as usize]);
    let alpha = u32::from(tables.negative_mul[index as usize]) << 24;
    alpha_blend(destination, source, weight).wrapping_add(alpha)
}

/// The alpha blend on an additive-alpha destination: the source's colour is
/// premultiplied by its alpha first.
fn alpha_blend_on_add_alpha(destination: u32, source: u32, opa: u32) -> u32 {
    if opa == 255 {
        premultiplied_over_premultiplied(destination, premultiply(source))
    } else {
        let source = (source & 0x00ff_ffff) | ((((source >> 24) * opa) >> 8) << 24);
        premultiplied_over_premultiplied(destination, premultiply(source))
    }
}

/// The additive-alpha blend: the source is added to the destination scaled by
/// the source's remaining alpha, and the destination's alpha is kept.
fn add_alpha(destination: u32, source: u32, opa: u32) -> u32 {
    if opa == 255 {
        hold_alpha(premultiplied_over(destination, source), destination)
    } else {
        let destination_alpha = destination & 0xff00_0000;
        let source = fade_word(source, opa);
        let remaining = (!source) >> 24;
        let scaled = (((destination & 0x00ff_00ff).wrapping_mul(remaining) >> 8) & 0x00ff_00ff)
            .wrapping_add(((destination & 0x0000_ff00).wrapping_mul(remaining) >> 8) & 0x0000_ff00);
        (saturated_add(scaled, source) & 0x00ff_ffff).wrapping_add(destination_alpha)
    }
}

/// The additive-alpha blend on an additive-alpha destination.
fn add_alpha_on_add_alpha(destination: u32, source: u32, opa: u32) -> u32 {
    if opa == 255 {
        premultiplied_over_premultiplied(destination, source)
    } else {
        premultiplied_over_premultiplied(destination, fade_word(source, opa))
    }
}

/// The additive blend: the saturating sum of the two words.
fn add(destination: u32, source: u32, opa: u32) -> u32 {
    if opa == 255 {
        hold_alpha(saturated_add(destination, source), destination)
    } else {
        hold_alpha(
            saturated_add(destination, fade_colour(source, opa)),
            destination,
        )
    }
}

/// The subtractive blend: the saturating difference of the destination and
/// the source's complement.
fn sub(destination: u32, source: u32, opa: u32) -> u32 {
    if opa == 255 {
        hold_alpha(saturated_subtract(source, destination), destination)
    } else {
        let complement = !source;
        hold_alpha(
            saturated_subtract(!fade_colour(complement, opa), destination),
            destination,
        )
    }
}

/// The multiplicative blend: the product of the two colour lanes, truncated
/// by eight bits.
fn mul(destination: u32, source: u32) -> u32 {
    let mut tmp = (destination & 0x0000_00ff).wrapping_mul(source & 0x0000_00ff) & 0x0000_ff00;
    tmp |= ((destination & 0x0000_ff00) >> 8).wrapping_mul(source & 0x0000_ff00) & 0x00ff_0000;
    tmp |= ((destination & 0x00ff_0000) >> 16).wrapping_mul(source & 0x00ff_0000) & 0xff00_0000;
    tmp >> 8
}

/// The multiplicative blend with the source faded towards white.
fn mul_faded(destination: u32, source: u32, opa: u32) -> u32 {
    let complement = !source;
    mul(destination, !fade_colour(complement, opa))
}

/// The reciprocal the colour dodge reads: `65536 / i`, and 65536 at the zero
/// index.
fn reciprocal(tables: &BlendTables, index: u8) -> u32 {
    tables.reciprocal[usize::from(index)]
}

/// The colour-dodge blend: the destination scaled by the reciprocal of the
/// source's complement.
fn dodge(destination: u32, source: u32, tables: &BlendTables) -> u32 {
    let complement = !source;
    let mut tmp = (destination & 0x0000_00ff)
        .wrapping_mul(reciprocal(tables, (complement & 0xff) as u8))
        >> 8;
    let mut result = (tmp | below_limit(tmp, 0x100)) & 0x0000_00ff;
    tmp = ((destination & 0x0000_ff00) >> 8)
        .wrapping_mul(reciprocal(tables, ((complement & 0xff00) >> 8) as u8));
    result |= (tmp | below_limit(tmp, 0x10000)) & 0x0000_ff00;
    tmp = ((destination & 0x00ff_0000) >> 16)
        .wrapping_mul(reciprocal(tables, ((complement & 0xff0000) >> 16) as u8));
    result |= ((tmp | below_limit(tmp, 0x10000)) & 0x0000_ff00) << 8;
    result
}

/// The colour-dodge blend with the source faded by the opacity.
fn dodge_faded(destination: u32, source: u32, opa: u32, tables: &BlendTables) -> u32 {
    dodge(destination, fade_colour(source, opa), tables)
}

/// The darken blend: the smaller of the two colour lanes.
fn darken(destination: u32, source: u32) -> u32 {
    let complement = !source;
    let mut tmp = (complement & destination)
        .wrapping_add(((complement ^ destination) >> 1) & 0x7f7f_7f7f)
        & 0x8080_8080;
    tmp = tmp.wrapping_shl(1).wrapping_sub(tmp >> 7);
    destination ^ ((destination ^ source) & tmp)
}

/// The darken blend with the result mixed into the destination by the
/// opacity.
fn darken_faded(destination: u32, source: u32, opa: u32) -> u32 {
    hold_alpha(
        mix_colour(destination, darken(destination, source), opa),
        destination,
    )
}

/// The lighten blend: the larger of the two colour lanes.
fn lighten(destination: u32, source: u32) -> u32 {
    let complement = !destination;
    let mut tmp = (source & complement).wrapping_add(((source ^ complement) >> 1) & 0x7f7f_7f7f)
        & 0x8080_8080;
    tmp = tmp.wrapping_shl(1).wrapping_sub(tmp >> 7);
    destination ^ ((destination ^ source) & tmp)
}

/// The lighten blend with the result mixed into the destination by the
/// opacity.
fn lighten_faded(destination: u32, source: u32, opa: u32) -> u32 {
    hold_alpha(
        mix_colour(destination, lighten(destination, source), opa),
        destination,
    )
}

/// The screen blend: the complement of the product of the two complements.
fn screen(destination: u32, source: u32) -> u32 {
    let source = !source;
    let destination = !destination;
    let mut tmp = (destination & 0x0000_00ff).wrapping_mul(source & 0x0000_00ff) & 0x0000_ff00;
    tmp |= ((destination & 0x0000_ff00) >> 8).wrapping_mul(source & 0x0000_ff00) & 0x00ff_0000;
    tmp |= ((destination & 0x00ff_0000) >> 16).wrapping_mul(source & 0x00ff_0000) & 0xff00_0000;
    !(tmp >> 8)
}

/// The screen blend with the source faded by the opacity.
fn screen_faded(destination: u32, source: u32, opa: u32) -> u32 {
    let inverted = !destination;
    let faded = !fade_colour(source, opa);
    let mut tmp = (inverted & 0x0000_00ff).wrapping_mul(faded & 0x0000_00ff) & 0x0000_ff00;
    tmp |= ((inverted & 0x0000_ff00) >> 8).wrapping_mul(faded & 0x0000_ff00) & 0x00ff_0000;
    tmp |= ((inverted & 0x00ff_0000) >> 16).wrapping_mul(faded & 0x00ff_0000) & 0xff00_0000;
    (!(tmp >> 8)) ^ (inverted & 0xff00_0000)
}

// ---------------------------------------------------------------------------
// The per-pixel arithmetic of the operation modes
//
// Each mode's arithmetic is a type of its own, so the row loop that runs it
// is monomorphized: the row resolves the mode once, and the row's pixels
// never dispatch on it again. The mode list, the arithmetic and the dispatch
// live in one place, so a mode the list does not name does not compile.
// ---------------------------------------------------------------------------

/// The per-pixel arithmetic of one operation mode.
///
/// The arithmetic is the mode's own; a row loop that runs it is
/// monomorphized over the mode.
///
/// The blend tables the arithmetic reads are a pass constant: the row
/// resolves them once and hands them to every pixel, so a pixel does not
/// fetch them again.
trait ModeArithmetic {
    /// Blends `source` into `pixel` in place.
    fn blend(pixel: &mut [u8; 4], source: [u8; 4], opa: u8, tables: &BlendTables);
}

/// One straight-alpha RGBA pixel.
type Pixel = [u8; 4];

/// The operation modes' arithmetic, one type per mode.
///
/// The macro takes the mode's name and the mode's arithmetic, and it builds
/// the mode's type and the row's dispatch from them.
macro_rules! mode_arithmetic {
    ($($variant:ident => $body:expr),* $(,)?) => {
        /// The arithmetic of the operation modes, one type per mode.
        mod kernels {
            use super::*;

            $(
                #[doc = concat!("The arithmetic of the ", stringify!($variant), " operation mode.")]
                pub struct $variant;

                impl super::ModeArithmetic for $variant {
                    fn blend(pixel: &mut [u8; 4], source: [u8; 4], opa: u8, tables: &BlendTables) {
                        ($body)(pixel, source, opa, tables)
                    }
                }
            )*
        }

        /// Blends one row of source colours into one row of destination
        /// pixels with the mode's arithmetic.
        ///
        /// The dispatch happens once for the row, so the row's pixels never
        /// pay for it. A source colour of `None` leaves the destination
        /// pixel as it is.
        fn blend_row_by_mode(
            kernel: ModeKernel,
            opa: u8,
            source: &mut impl Iterator<Item = Option<[u8; 4]>>,
            destination: &mut [[u8; 4]],
        ) {
            match kernel {
                $(
                    ModeKernel::$variant => {
                        blend_row_pixels::<kernels::$variant>(opa, source, destination)
                    }
                )*
            }
        }

        /// Blends one row of source colours into one row of destination
        /// pixels with the mode's arithmetic, where every pixel has a
        /// colour.
        ///
        /// The dispatch happens once for the row, so the row's pixels never
        /// pay for it. A resampling row has a colour for every pixel, so it
        /// pays no per-pixel test for a missing one.
        fn blend_row_values_by_mode(
            kernel: ModeKernel,
            opa: u8,
            source: &mut impl Iterator<Item = [u8; 4]>,
            destination: &mut [[u8; 4]],
        ) {
            match kernel {
                $(
                    ModeKernel::$variant => {
                        blend_row_values_pixels::<kernels::$variant>(opa, source, destination)
                    }
                )*
            }
        }
    };
}

mode_arithmetic! {
    // The plain source-over works on the straight-alpha bytes, not on the
    // word, so it writes the pixel itself.
    SourceOver => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        blend_pixel_at(pixel, source, 255, opa);
    },
    // The plain source-over with the destination's alpha held.
    SourceOverHold => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        let alpha = pixel[3];
        blend_pixel_at(pixel, source, 255, opa);
        pixel[3] = alpha;
    },
    Copy => |pixel: &mut Pixel, source: Pixel, _opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(argb_word(source));
    },
    CopyColor => |pixel: &mut Pixel, source: Pixel, _opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(
            (argb_word(*pixel) & 0xff00_0000).wrapping_add(argb_word(source) & 0x00ff_ffff),
        );
    },
    CopyOpaque => |pixel: &mut Pixel, source: Pixel, _opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(0xff00_0000 | argb_word(source));
    },
    ConstAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(const_alpha_blend(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    ConstAlphaOnAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, tables: &BlendTables| {
        *pixel = word_pixel(const_alpha_blend_on_alpha(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
            tables,
        ));
    },
    ConstAlphaOnAddAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(const_alpha_blend_on_add_alpha(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    Alpha => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(alpha_blend_keep_alpha(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    AlphaOnAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, tables: &BlendTables| {
        *pixel = word_pixel(alpha_blend_on_alpha(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
            tables,
        ));
    },
    AlphaOnAddAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(alpha_blend_on_add_alpha(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    AddAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(add_alpha(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    AddAlphaOnAddAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(add_alpha_on_add_alpha(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    Add => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(add(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    Sub => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(sub(
            argb_word(*pixel),
            argb_word(source),
            u32::from(opa),
        ));
    },
    Mul => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        let result = if opa == 255 {
            mul(argb_word(*pixel), argb_word(source))
        } else {
            mul_faded(argb_word(*pixel), argb_word(source), u32::from(opa))
        };
        *pixel = word_pixel(result);
    },
    MulHoldAlpha => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        let result = if opa == 255 {
            mul(argb_word(*pixel), argb_word(source))
        } else {
            mul_faded(argb_word(*pixel), argb_word(source), u32::from(opa))
        };
        *pixel = word_pixel(hold_alpha(result, argb_word(*pixel)));
    },
    Dodge => |pixel: &mut Pixel, source: Pixel, opa: u8, tables: &BlendTables| {
        let result = if opa == 255 {
            dodge(argb_word(*pixel), argb_word(source), tables)
        } else {
            dodge_faded(argb_word(*pixel), argb_word(source), u32::from(opa), tables)
        };
        *pixel = word_pixel(hold_alpha(result, argb_word(*pixel)));
    },
    Darken => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        let result = if opa == 255 {
            darken(argb_word(*pixel), argb_word(source))
        } else {
            darken_faded(argb_word(*pixel), argb_word(source), u32::from(opa))
        };
        *pixel = word_pixel(hold_alpha(result, argb_word(*pixel)));
    },
    Lighten => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        let result = if opa == 255 {
            lighten(argb_word(*pixel), argb_word(source))
        } else {
            lighten_faded(argb_word(*pixel), argb_word(source), u32::from(opa))
        };
        *pixel = word_pixel(hold_alpha(result, argb_word(*pixel)));
    },
    Screen => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        let result = if opa == 255 {
            screen(argb_word(*pixel), argb_word(source))
        } else {
            screen_faded(argb_word(*pixel), argb_word(source), u32::from(opa))
        };
        *pixel = word_pixel(hold_alpha(result, argb_word(*pixel)));
    },
    // The Photoshop family keeps the destination's alpha and comes from
    // the render pipeline's shared table of per-channel functions.
    PsNormal => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::NORMAL.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsAdditive => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::ADDITIVE.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsSubtractive => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::SUBTRACTIVE.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsMultiplicative => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::MULTIPLICATIVE.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsScreen => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::SCREEN.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsOverlay => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::OVERLAY.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsHardLight => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::HARD_LIGHT.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsSoftLight => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::SOFT_LIGHT.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsColorDodge => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::COLOR_DODGE.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsColorDodge5 => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::COLOR_DODGE5.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsColorBurn => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::COLOR_BURN.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsLighten => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::LIGHTEN.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsDarken => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::DARKEN.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsDifference => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::DIFFERENCE.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsDifference5 => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::DIFFERENCE5.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
    PsExclusion => |pixel: &mut Pixel, source: Pixel, opa: u8, _tables: &BlendTables| {
        *pixel = word_pixel(PhotoshopBlend::EXCLUSION.blend_word(
            argb_word(*pixel),
            argb_word(source),
            opa,
        ));
    },
}

/// Blends one row of source colours into one row of destination pixels.
///
/// The mode's arithmetic is monomorphized, so the row pays no dispatch on
/// the operation mode. A source colour of `None` leaves the destination
/// pixel as it is.
fn blend_row_pixels<K: ModeArithmetic>(
    opa: u8,
    source: &mut impl Iterator<Item = Option<[u8; 4]>>,
    destination: &mut [[u8; 4]],
) {
    // The blend tables are the row's constant: the row resolves them once
    // and every pixel reads them from there.
    let tables = blend_tables();
    for (destination, source) in row_pairs(source, destination) {
        K::blend(destination, source, opa, tables);
    }
}

/// Blends one row of source colours into one row of destination pixels,
/// where every pixel has a colour.
///
/// The mode's arithmetic is monomorphized, so the row pays no dispatch on
/// the operation mode.
fn blend_row_values_pixels<K: ModeArithmetic>(
    opa: u8,
    source: &mut impl Iterator<Item = [u8; 4]>,
    destination: &mut [[u8; 4]],
) {
    // The blend tables are the row's constant: the row resolves them once
    // and every pixel reads them from there.
    let tables = blend_tables();
    for (destination, source) in destination.iter_mut().zip(source) {
        blend_value::<K>(destination, source, opa, tables);
    }
}

/// The mode's arithmetic for one pixel of a resampling row.
///
/// A resampling row mixes a float resample with the blend, and inlining the
/// blend into that loop costs more in spilled registers than the call
/// does, so the blend stays a call there. A row that only blends keeps the
/// arithmetic inline.
#[inline(never)]
fn blend_value<K: ModeArithmetic>(
    pixel: &mut [u8; 4],
    source: [u8; 4],
    opa: u8,
    tables: &BlendTables,
) {
    K::blend(pixel, source, opa, tables);
}

/// The pairs of a row: each destination pixel and the source colour that
/// reaches it.
///
/// A source colour of `None` leaves the destination pixel as it is.
fn row_pairs<'a>(
    source: &'a mut impl Iterator<Item = Option<[u8; 4]>>,
    destination: &'a mut [[u8; 4]],
) -> impl Iterator<Item = (&'a mut [u8; 4], [u8; 4])> {
    destination
        .iter_mut()
        .zip(source)
        .filter_map(|(destination, source)| {
            let source = source?;
            Some((destination, source))
        })
}

#[cfg(feature = "simd-experiment")]
fn source_over_runs(src: &[u8], dst: &mut [u8], opa: u8) {
    if src.len() != dst.len() || !src.len().is_multiple_of(4) {
        return;
    }
    let src_px = src.as_chunks::<4>().0;
    let dst_px = dst.as_chunks_mut::<4>().0;
    let mut index = 0;
    let len = src_px.len();
    while index < len {
        let alpha = src_px[index][3];
        let start = index;
        if alpha == 0 {
            while index < len && src_px[index][3] == 0 {
                index += 1;
            }
        } else if alpha == 255 && opa == 255 {
            while index < len && src_px[index][3] == 255 {
                index += 1;
            }
            dst_px[start..index].copy_from_slice(&src_px[start..index]);
        } else {
            blend_pixel_at(&mut dst_px[index], src_px[index], 255, opa);
            index += 1;
        }
    }
}

/// `OperateRect`: blend a source region onto `dst` at `(dx, dy)` with `mode`
/// and `opa`.
pub fn operate_rect(
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    source: BlitSource<'_>,
    options: BlitOptions,
) {
    operate_rect_on(DestAlpha::Straight, dst, dx, dy, source, options);
}

/// [`operate_rect`] confined to a rectangle of the destination.
///
/// The rectangle holds the pixels the pass writes: the pixels outside it
/// keep what they hold.
fn operate_rect_clipped(
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    source: BlitSource<'_>,
    options: BlitOptions,
    clip: Option<RectI>,
) {
    operate_rect_on_clipped(DestAlpha::Straight, dst, dx, dy, source, options, clip);
}

/// [`operate_rect`] onto a destination whose stored alpha follows
/// `dst_alpha`.
///
/// An additive-alpha destination selects the operation's "on an additive
/// alpha" spelling of the face-selected methods; a straight or an opaque
/// destination selects the same kernel as [`operate_rect`] for every mode.
pub fn operate_rect_on(
    dst_alpha: DestAlpha,
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    source: BlitSource<'_>,
    options: BlitOptions,
) {
    operate_rect_on_clipped(dst_alpha, dst, dx, dy, source, options, None);
}

/// [`operate_rect_on`] confined to a rectangle of the destination.
///
/// The rectangle holds the pixels the pass writes: the pixels outside it
/// keep what they hold.
fn operate_rect_on_clipped(
    dst_alpha: DestAlpha,
    dst: &mut BitmapState,
    dx: i32,
    dy: i32,
    source: BlitSource<'_>,
    options: BlitOptions,
    clip: Option<RectI>,
) {
    let BlitSource {
        bitmap: src,
        rect: src_rect,
    } = source;
    let BlitOptions {
        mode,
        opa,
        hold_alpha,
        treat_as_opaque,
        source_over,
        ..
    } = options;
    let sw = src_rect.2.saturating_sub(src_rect.0);
    let sh = src_rect.3.saturating_sub(src_rect.1);
    if sw <= 0 || sh <= 0 {
        return;
    }
    if !pixels_usable(dst, "operateRect") || !pixels_usable(src, "operateRect") {
        return;
    }
    // The kernel is resolved once for the whole pass, so the per-pixel loop
    // never dispatches on the operation mode. The plain source-over names no
    // mode, so it resolves no kernel.
    let kernel = if source_over {
        if hold_alpha {
            ModeKernel::SourceOverHold
        } else {
            ModeKernel::SourceOver
        }
    } else {
        match resolve_kernel_on(mode, opa, treat_as_opaque, hold_alpha, dst_alpha) {
            Blend::Kernel(kernel) => kernel,
            Blend::NoMethod => return,
            Blend::UnknownMode => {
                log::error!("engine.scene: operateRect met an unknown mode={mode}");
                return;
            }
        }
    };
    let Some(dc) = intersect(dst, (dx, dy, dx.saturating_add(sw), dy.saturating_add(sh))) else {
        return;
    };
    // The pass writes inside the clip alone.
    let Some(dc) = intersect_rect(dc, clip_bounds(clip)) else {
        return;
    };
    // A source pixel outside the source bitmap reads as the transparent
    // miss value, so the pass blends that value where the source does not
    // reach.
    blend_pass(
        dst,
        dc,
        RowPixels::new(src, src_rect, (dx, dy)),
        ModeBlend,
        kernel,
        opa,
        Unreached::Transparent,
    );
    // The pass wrote inside the clipped destination rectangle only, so the
    // upload needs that rectangle and not the whole bitmap.
    dst.mark_dirty_rect(clipped_region(dc));
}

/// `StretchPile`/`StretchBlend`/`OperateStretch`: resample `src[src_rect]`
/// into `dst[dest]` and blend with `mode` (or copy when `mode == 1`).
pub fn stretch_blit_mode(
    dst: &mut BitmapState,
    dest: RectI,
    source: BlitSource<'_>,
    stretch_type: i64,
    options: BlitOptions,
) {
    stretch_blit_on(
        DestAlpha::Straight,
        dst,
        dest,
        source,
        stretch_type,
        options,
    );
}

/// [`stretch_blit_mode`] onto a destination whose stored alpha follows
/// `dst_alpha`.
pub fn stretch_blit_on(
    dst_alpha: DestAlpha,
    dst: &mut BitmapState,
    dest: RectI,
    source: BlitSource<'_>,
    stretch_type: i64,
    options: BlitOptions,
) {
    let BlitSource {
        bitmap: src,
        rect: src_rect,
    } = source;
    let BlitOptions {
        mode,
        opa,
        hold_alpha,
        treat_as_opaque,
        source_over,
        ..
    } = options;
    let dw = dest.2 - dest.0;
    let dh = dest.3 - dest.1;
    if dw <= 0 || dh <= 0 || src_rect.2 <= src_rect.0 || src_rect.3 <= src_rect.1 {
        return;
    }
    if !pixels_usable(dst, "operateStretch") || !pixels_usable(src, "operateStretch") {
        return;
    }
    let Some(dc) = intersect(dst, dest) else {
        return;
    };
    // The kernel is resolved once for the whole pass, so the per-pixel loop
    // never dispatches on the operation mode. The plain source-over names no
    // mode, so it resolves no kernel.
    let kernel = if source_over {
        if hold_alpha {
            ModeKernel::SourceOverHold
        } else {
            ModeKernel::SourceOver
        }
    } else {
        match resolve_kernel_on(mode, opa, treat_as_opaque, hold_alpha, dst_alpha) {
            Blend::Kernel(kernel) => kernel,
            Blend::NoMethod => return,
            Blend::UnknownMode => {
                log::error!("engine.scene: operateStretch met an unknown mode={mode}");
                return;
            }
        }
    };
    // The measured stage/UI stretches are one-to-one rectangles: the source
    // and destination have the same extent and only their origins differ.
    // At integer source centres every supported resampler returns the source
    // texel, so the pass that copies the source's pixels verbatim can skip
    // the per-pixel float resampler without changing any pixel.
    if let Some((dx, dy)) = stretch_exact_translation(dest, src_rect, stretch_type) {
        // A one-to-one transfer is the plain blit, and the plain blit draws
        // nothing at a zero opacity.
        if opa == 0 {
            return;
        }
        // The copy kernel writes the source's pixels verbatim; the copy of an
        // opaque source is a different kernel and does not qualify.
        if matches!(kernel, ModeKernel::Copy) {
            blit_copy_clipped(
                dst,
                dx,
                dy,
                src,
                src_rect,
                (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            );
            return;
        }
    }
    let rows = (dc.3 - dc.1) as usize;
    let columns = (dc.2 - dc.0) as usize;
    let threads = affine_thread_count(rows, columns);
    let row_bytes = match usize::try_from(dst.width)
        .ok()
        .and_then(|w| w.checked_mul(4))
    {
        Some(width) => width,
        None => return,
    };
    let band_start = (dc.1 as usize).saturating_mul(row_bytes);
    let band_len = rows.saturating_mul(row_bytes);
    let Some(band) = dst
        .rgba
        .get_mut(band_start..band_start.saturating_add(band_len))
    else {
        return;
    };
    let area = StretchArea { dest, clip: dc };
    let blend = StretchBlend { opa, kernel };
    if threads <= 1 {
        stretch_blit_mode_band(
            band,
            dc.1,
            dst.width as i32,
            area,
            BlitSource {
                bitmap: src,
                rect: src_rect,
            },
            stretch_type,
            blend,
        );
    } else {
        let rows_per_band = rows.div_ceil(threads);
        let chunk_bytes = rows_per_band.saturating_mul(row_bytes);
        let chunks: Vec<&mut [u8]> = band.chunks_mut(chunk_bytes).collect();
        let dst_width = dst.width as i32;
        std::thread::scope(|scope| {
            for (index, chunk) in chunks.into_iter().enumerate() {
                let first_row = dc.1 + (index * rows_per_band) as i32;
                scope.spawn(move || {
                    stretch_blit_mode_band(
                        chunk,
                        first_row,
                        dst_width,
                        area,
                        BlitSource {
                            bitmap: src,
                            rect: src_rect,
                        },
                        stretch_type,
                        blend,
                    );
                });
            }
        });
    }
    // The pass wrote inside the clipped destination rectangle only, so the
    // upload needs that rectangle and not the whole bitmap.
    dst.mark_dirty_rect(clipped_region(dc));
}

/// A one-to-one stretch with integer origins: the mapping is an integer
/// translation, so every supported resampler is exact.
fn stretch_exact_translation(
    dest: RectI,
    src_rect: RectI,
    stretch_type: i64,
) -> Option<(i32, i32)> {
    let kind = stretch_type & 0xffff;
    if !matches!(kind, 0..=13) {
        return None;
    }
    if dest.2.saturating_sub(dest.0) != src_rect.2.saturating_sub(src_rect.0)
        || dest.3.saturating_sub(dest.1) != src_rect.3.saturating_sub(src_rect.1)
    {
        return None;
    }
    Some((dest.0, dest.1))
}

/// The destination window of one stretch pass.
#[derive(Clone, Copy)]
struct StretchArea {
    /// Destination rectangle the source is mapped onto.
    dest: RectI,
    /// Clipped destination rectangle the pass writes inside.
    clip: RectI,
}

/// The blend a stretch band applies.
#[derive(Clone, Copy)]
struct StretchBlend {
    /// The source opacity.
    opa: u8,
    /// The resolved kernel.
    kernel: ModeKernel,
}

/// One contiguous band of destination rows for [`stretch_blit_mode`].
fn stretch_blit_mode_band(
    band: &mut [u8],
    first_row: i32,
    dst_width: i32,
    area: StretchArea,
    source: BlitSource<'_>,
    stretch_type: i64,
    blend: StretchBlend,
) {
    let BlitSource {
        bitmap: src,
        rect: src_rect,
    } = source;
    let StretchBlend { opa, kernel } = blend;
    let Ok(dst_width) = usize::try_from(dst_width) else {
        return;
    };
    let Some(dst_pitch) = dst_width.checked_mul(4) else {
        return;
    };
    let (x0, x1) = (area.clip.0, area.clip.2);
    let (Some(pixel_start), Some(pixel_end)) = (
        usize::try_from(x0).ok().and_then(|x| x.checked_mul(4)),
        usize::try_from(x1).ok().and_then(|x| x.checked_mul(4)),
    ) else {
        return;
    };
    let kind = stretch_type & 0xffff;
    if kind == 0 {
        let ref_no_clip = stretch_type & 0x1_0000 != 0;
        let whole = (0, 0, dim_i32(src.width), dim_i32(src.height));
        let clamp_rect = if ref_no_clip || src_rect.2 <= src_rect.0 || src_rect.3 <= src_rect.1 {
            whole
        } else {
            src_rect
        };
        let rx0 = clamp_rect.0.max(0);
        let ry0 = clamp_rect.1.max(0);
        let rx1 = clamp_rect.2.min(dim_i32(src.width));
        let ry1 = clamp_rect.3.min(dim_i32(src.height));
        if rx1 > rx0 && ry1 > ry0 {
            let src_pitch = src.width as usize * 4;
            let col_x: Vec<usize> = (x0..x1)
                .map(|x| {
                    let fx = stretch_column(src_rect, area.dest, x);
                    ((fx + 0.5).floor() as i32).clamp(rx0, rx1 - 1) as usize
                })
                .collect();
            for (row_index, row) in band.chunks_mut(dst_pitch).enumerate() {
                let Ok(row_index) = i32::try_from(row_index) else {
                    break;
                };
                let y = first_row.saturating_add(row_index);
                let Some(pixels) = row.get_mut(pixel_start..pixel_end) else {
                    continue;
                };
                let pixels = pixels.as_chunks_mut::<4>().0;
                let fy = stretch_row(src_rect, area.dest, y);
                let sy = ((fy + 0.5).floor() as i32).clamp(ry0, ry1 - 1) as usize;
                let src_row = src.rgba[sy * src_pitch..][..src_pitch].as_chunks::<4>().0;
                let mut colours = col_x.iter().map(|&sx| src_row[sx]);
                blend_row_values_by_mode(kernel, opa, &mut colours, pixels);
            }
            return;
        }
    }
    if matches!(kind, 1 | 2 | 4) {
        let ref_no_clip = stretch_type & 0x1_0000 != 0;
        let whole = (0, 0, dim_i32(src.width), dim_i32(src.height));
        let clamp_rect = if ref_no_clip {
            whole
        } else if src_rect.2 > src_rect.0 && src_rect.3 > src_rect.1 {
            src_rect
        } else {
            whole
        };
        let rx0 = clamp_rect.0.max(0);
        let ry0 = clamp_rect.1.max(0);
        let rx1 = clamp_rect.2.min(dim_i32(src.width));
        let ry1 = clamp_rect.3.min(dim_i32(src.height));
        if rx1 > rx0 && ry1 > ry0 {
            let src_pitch = src.width as usize * 4;
            let col_samples: Vec<(usize, usize, f32, f32)> = (x0..x1)
                .map(|x| {
                    let fx = stretch_column(src_rect, area.dest, x);
                    let cx = fx.floor() as i32;
                    let wx1 = fx - cx as f32;
                    let wx0 = 1.0 - wx1;
                    let c0 = cx.clamp(rx0, rx1 - 1) as usize;
                    let c1 = (cx + 1).clamp(rx0, rx1 - 1) as usize;
                    (c0, c1, wx0, wx1)
                })
                .collect();
            for (row_index, row) in band.chunks_mut(dst_pitch).enumerate() {
                let Ok(row_index) = i32::try_from(row_index) else {
                    break;
                };
                let y = first_row.saturating_add(row_index);
                let Some(pixels) = row.get_mut(pixel_start..pixel_end) else {
                    continue;
                };
                let pixels = pixels.as_chunks_mut::<4>().0;
                let fy = stretch_row(src_rect, area.dest, y);
                let cy = fy.floor() as i32;
                let wy1 = fy - cy as f32;
                let wy0 = 1.0 - wy1;
                let y0 = cy.clamp(ry0, ry1 - 1) as usize;
                let y1 = (cy + 1).clamp(ry0, ry1 - 1) as usize;
                let row0 = src.rgba[y0 * src_pitch..][..src_pitch].as_chunks::<4>().0;
                let row1 = src.rgba[y1 * src_pitch..][..src_pitch].as_chunks::<4>().0;
                let mut colours = col_samples.iter().map(|&(c0, c1, wx0, wx1)| {
                    let p00 = row0[c0];
                    let p10 = row0[c1];
                    let p01 = row1[c0];
                    let p11 = row1[c1];
                    [
                        ((f32::from(p00[0]) * wx0 + f32::from(p10[0]) * wx1) * wy0
                            + (f32::from(p01[0]) * wx0 + f32::from(p11[0]) * wx1) * wy1
                            + 0.5)
                            .min(255.0) as u8,
                        ((f32::from(p00[1]) * wx0 + f32::from(p10[1]) * wx1) * wy0
                            + (f32::from(p01[1]) * wx0 + f32::from(p11[1]) * wx1) * wy1
                            + 0.5)
                            .min(255.0) as u8,
                        ((f32::from(p00[2]) * wx0 + f32::from(p10[2]) * wx1) * wy0
                            + (f32::from(p01[2]) * wx0 + f32::from(p11[2]) * wx1) * wy1
                            + 0.5)
                            .min(255.0) as u8,
                        ((f32::from(p00[3]) * wx0 + f32::from(p10[3]) * wx1) * wy0
                            + (f32::from(p01[3]) * wx0 + f32::from(p11[3]) * wx1) * wy1
                            + 0.5)
                            .min(255.0) as u8,
                    ]
                });
                blend_row_values_by_mode(kernel, opa, &mut colours, pixels);
            }
            return;
        }
    }
    // The source position of a destination column is the same for every
    // pixel of the band, so the mapping is computed once per column.
    let columns: Vec<f32> = (x0..x1)
        .map(|x| stretch_column(src_rect, area.dest, x))
        .collect();
    let columns = &columns;
    for (row_index, row) in band.chunks_mut(dst_pitch).enumerate() {
        let Ok(row_index) = i32::try_from(row_index) else {
            break;
        };
        let y = first_row.saturating_add(row_index);
        let Some(pixels) = row.get_mut(pixel_start..pixel_end) else {
            continue;
        };
        let pixels = pixels.as_chunks_mut::<4>().0;
        // The source position of a destination row is the same for every
        // pixel of the row, so the mapping is computed once per row.
        let fy = stretch_row(src_rect, area.dest, y);
        // The resampler gives every pixel of the row a colour, so the row
        // pays no per-pixel test for a missing one.
        let mut colours = (x0..x1).enumerate().map(move |(index, x)| {
            stretch_sample_at(
                src,
                src_rect,
                area.dest,
                StretchPosition {
                    fx: columns[index],
                    fy,
                },
                x,
                y,
                stretch_type,
            )
        });
        blend_row_values_by_mode(kernel, opa, &mut colours, pixels);
    }
}

/// The forward affine map of the three destination corners `p0` (src LT),
/// `p1` (src RT), `p2` (src LB). Returns `(a, b, c, d, e, f)` such that
/// `u,v ∈ [0,1]` maps to `x = a + b*u + c*v`, `y = d + e*u + f*v`.
fn affine_forward(p0: (f64, f64), p1: (f64, f64), p2: (f64, f64)) -> [f64; 6] {
    [
        p0.0,
        p1.0 - p0.0,
        p2.0 - p0.0,
        p0.1,
        p1.1 - p0.1,
        p2.1 - p0.1,
    ]
}

/// `affineCopy`/`affinePile`/`affineBlend`/`operateAffine`: map the source
/// rect's LT/RT/LB corners to `p0/p1/p2` and resample into `dst` with `mode`
/// (`1` = copy) and `opa`. Inverse-maps each destination pixel and bilinearly
/// samples the source.
pub fn affine_blit(
    dst: &mut BitmapState,
    affine: AffineBlit,
    source: BlitSource<'_>,
    options: BlitOptions,
) {
    affine_blit_clipped(dst, affine, source, options, clip_rect(None))
}

/// [`affine_blit`] with the clip rectangle the pass writes inside.
///
/// The pass touches the pixels of `clip` alone; the ones outside keep their
/// pixels. A caller that draws into a clipped region needs no copy of the
/// destination to restore afterwards.
pub fn affine_blit_clipped(
    dst: &mut BitmapState,
    affine: AffineBlit,
    source: BlitSource<'_>,
    options: BlitOptions,
    clip: RectI,
) {
    affine_blit_clipped_impl(
        DestAlpha::Straight,
        dst,
        affine,
        source,
        options,
        clip,
        false,
    );
}

/// [`affine_blit_clipped`] onto a destination whose stored alpha follows
/// `dst_alpha`.
pub fn affine_blit_clipped_on(
    dst_alpha: DestAlpha,
    dst: &mut BitmapState,
    affine: AffineBlit,
    source: BlitSource<'_>,
    options: BlitOptions,
    clip: RectI,
) {
    affine_blit_clipped_impl(dst_alpha, dst, affine, source, options, clip, false);
}

/// [`affine_blit_clipped`] for corners expressed in the pixel-centre
/// convention: an origin at a half pixel denotes the pixel boundary, so a
/// one-to-one transfer still copies exact source texels.
pub fn affine_blit_clipped_pixel_center(
    dst: &mut BitmapState,
    affine: AffineBlit,
    source: BlitSource<'_>,
    options: BlitOptions,
    clip: RectI,
) {
    affine_blit_clipped_impl(
        DestAlpha::Straight,
        dst,
        affine,
        source,
        options,
        clip,
        true,
    );
}

/// [`affine_blit_clipped_pixel_center`] onto a destination whose stored alpha
/// follows `dst_alpha`.
pub fn affine_blit_clipped_pixel_center_on(
    dst_alpha: DestAlpha,
    dst: &mut BitmapState,
    affine: AffineBlit,
    source: BlitSource<'_>,
    options: BlitOptions,
    clip: RectI,
) {
    affine_blit_clipped_impl(dst_alpha, dst, affine, source, options, clip, true);
}

fn affine_blit_clipped_impl(
    dst_alpha: DestAlpha,
    dst: &mut BitmapState,
    affine: AffineBlit,
    source: BlitSource<'_>,
    options: BlitOptions,
    clip: RectI,
    pixel_center: bool,
) {
    let AffineBlit {
        corners,
        stretch_type,
        clear,
        clear_color,
    } = affine;
    let [p0, p1, p2] = corners;
    let BlitSource {
        bitmap: src,
        rect: src_rect,
    } = source;
    let BlitOptions {
        mode,
        opa,
        treat_as_opaque,
        hold_alpha,
        source_over,
        ..
    } = options;
    // The kernel is resolved once for the whole pass, so the per-pixel loop
    // never dispatches on the operation mode. The plain source-over spelling
    // has no operation mode, so it resolves no kernel.
    let kernel = if source_over {
        ModeKernel::SourceOver
    } else {
        match resolve_kernel_on(mode, opa, treat_as_opaque, hold_alpha, dst_alpha) {
            Blend::Kernel(kernel) => kernel,
            Blend::NoMethod => return,
            Blend::UnknownMode => {
                log::error!("engine.scene: the affine pass met an unknown mode={mode}");
                return;
            }
        }
    };
    let m = affine_forward(p0, p1, p2);
    let det = m[1] * m[5] - m[2] * m[4];
    if det.abs() < 1e-12 {
        return;
    }
    if !pixels_usable(dst, "affineCopy") || !pixels_usable(src, "affineCopy") {
        return;
    }
    // Inverse of the 2x2 [b c; e f].
    let inv = [m[5] / det, -m[2] / det, -m[4] / det, m[1] / det];
    // Bounding box of the mapped unit square.
    let bbox = affine_dest_bbox(m);
    let Some(dc) = intersect(dst, bbox) else {
        return;
    };
    // The pass writes inside the clip alone.
    let Some(dc) = intersect_rect(dc, clip) else {
        return;
    };
    if clear {
        blend_pass(
            dst,
            dc,
            Sampled::new(move |_, _| Some(clear_color)),
            ReplaceBlend,
            ModeKernel::Copy,
            255,
            Unreached::Keep,
        );
    }
    // A one-to-one integer transfer is a copy, whatever the affine resampler:
    // every supported kernel is exact at an integer source centre. This is
    // the full-screen UI/stage copy that otherwise pays the per-pixel inverse
    // map and float kernel. A pixel-centre origin at half a pixel denotes the
    // boundary, so the caller's convention decides whether the half offset is
    // applied; a fractional boundary still stays on the resampler.
    //
    // The shortcut copies the source's pixels verbatim, so it cannot serve a
    // pass that reads the source as an opaque image: that pass writes an
    // opaque alpha where the copy would write the source's own.
    if !treat_as_opaque
        && matches!(affine_blend(kernel), AffineBlend::Replace)
        && let Some((dx, dy)) = affine_unit_copy(m, src_rect, src, stretch_type, pixel_center)
    {
        blit_copy_clipped(dst, dx, dy, src, src_rect, clip);
        // The affine pass marks the mapped bounding box, even the one-pixel
        // margin the resampler skips; keep that upload region.
        dst.mark_dirty_rect(clipped_region(dc));
        return;
    }
    // The nearest resampler on an axis-aligned quad reads one source row per
    // destination row, which the scanline pass does without the per-pixel
    // inverse map.
    let pass = AffinePass {
        map: m,
        inverse: inv,
        source: src,
        source_rect: src_rect,
        dest_rect: dc,
        stretch_type: stretch_type & 0xffff,
        kernel,
        opa,
        source_over,
    };
    // A bilinear copy of an axis-aligned quad resolves its taps once per
    // column and row instead of once per pixel. The pass writes the generic
    // pass's pixels, so a blend other than copy keeps the generic path.
    let separable =
        if !treat_as_opaque && !source_over && matches!(affine_blend(kernel), AffineBlend::Replace)
        {
            AffineAxisAlignedBilinear::new(&pass)
        } else {
            None
        };
    if let Some(separable) = separable {
        separable.run(dst, &pass);
    } else if pass.stretch_type == 0 && affine_nearest_axis_aligned(m) {
        affine_blit_nearest_rows(dst, pass);
    } else {
        affine_blit_generic(dst, pass);
    }
    // The pass wrote inside the clipped destination rectangle only, so the
    // upload needs that rectangle and not the whole bitmap.
    dst.mark_dirty_rect(clipped_region(dc));
}

/// The pixel region a clipped rectangle covers.
///
/// The rectangle comes from [`intersect`], so it lies inside the bitmap's
/// own bounds.
fn clipped_region(rect: RectI) -> PixelRegion {
    PixelRegion::from_min_max(
        rect.0.max(0) as u32,
        rect.1.max(0) as u32,
        rect.2.max(0) as u32,
        rect.3.max(0) as u32,
    )
}

/// The bounding box of the mapped unit square.
fn affine_dest_bbox(m: [f64; 6]) -> RectI {
    let corners = [
        (m[0], m[3]),
        (m[0] + m[1], m[3] + m[4]),
        (m[0] + m[2], m[3] + m[5]),
        (m[0] + m[1] + m[2], m[3] + m[4] + m[5]),
    ];
    let min_x = corners
        .iter()
        .map(|c| c.0)
        .fold(f64::INFINITY, f64::min)
        .floor() as i32;
    let max_x = corners
        .iter()
        .map(|c| c.0)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil() as i32;
    let min_y = corners
        .iter()
        .map(|c| c.1)
        .fold(f64::INFINITY, f64::min)
        .floor() as i32;
    let max_y = corners
        .iter()
        .map(|c| c.1)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil() as i32;
    (
        min_x,
        min_y,
        max_x.saturating_add(1),
        max_y.saturating_add(1),
    )
}

/// The generic affine pass: every destination pixel is inverse-mapped through
/// the 2x2 matrix and the source is sampled with the requested resampler.
fn affine_blit_generic(dst: &mut BitmapState, pass: AffinePass<'_>) {
    match affine_blend_of(&pass) {
        AffineBlend::Replace => affine_blit_generic_with(dst, pass, ReplaceBlend),
        AffineBlend::SourceOver => affine_blit_generic_with(dst, pass, SourceOverBlend),
        AffineBlend::Mode => affine_blit_generic_with(dst, pass, ModeBlend),
    }
}

/// The blend an affine pass runs.
fn affine_blend_of(pass: &AffinePass<'_>) -> AffineBlend {
    if pass.source_over {
        AffineBlend::SourceOver
    } else {
        affine_blend(pass.kernel)
    }
}

/// The generic affine pass with its blend resolved.
fn affine_blit_generic_with<B: BandBlend>(dst: &mut BitmapState, pass: AffinePass<'_>, blend: B) {
    let AffinePass {
        map: m,
        inverse: inv,
        source: src,
        source_rect: src_rect,
        dest_rect: dc,
        stretch_type,
        kernel,
        opa,
        source_over: _,
    } = pass;
    let sw = (src_rect.2 - src_rect.0) as f64;
    let sh = (src_rect.3 - src_rect.1) as f64;
    // Affine sampling clamps to the whole source image (it may interpolate
    // across the source-rect border), and supports the same resampler set as
    // `stretch*`.
    let rect = (0, 0, dim_i32(src.width), dim_i32(src.height));
    let sampler = move |x: i32, y: i32| {
        let px = x as f64 + 0.5 - m[0];
        let py = y as f64 + 0.5 - m[3];
        let u = inv[0] * px + inv[1] * py;
        let v = inv[2] * px + inv[3] * py;
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return None;
        }
        let fx = src_rect.0 as f32 + (u * sw) as f32 - 0.5;
        let fy = src_rect.1 as f32 + (v * sh) as f32 - 0.5;
        Some(sample_kind(src, rect, fx, fy, stretch_type))
    };
    blend_pass(
        dst,
        dc,
        Sampled::new(sampler),
        blend,
        kernel,
        opa,
        Unreached::Keep,
    );
}

/// Whether the affine map is axis-aligned enough for the nearest pass.
///
/// The source's `u` axis must run along the destination's `x` axis, so the
/// `y` extent along `u` (`m[4]`) vanishes: the source row is then the same
/// for every pixel of a destination row, which is what lets the scanline
/// pass resolve it once per row. `m[4]` must vanish *exactly* — a remainder
/// would let the source row change inside a destination row, which only the
/// per-pixel pass resolves.
///
/// `m[2]` (the `x` extent along `v`) is the map's shear. The scanline pass
/// computes the source `x` with the generic pass's arithmetic, so a shear
/// would stay correct, but a sheared quad is not the axis-aligned case.
fn affine_nearest_axis_aligned(m: [f64; 6]) -> bool {
    m[4] == 0.0 && m[2].abs() <= 1e-12
}

/// The destination origin of a one-to-one, integer-aligned affine copy, or
/// None when the map resamples or the source rect leaves the image.
///
/// The generic pass samples at src_rect.0 + dest_x - m[0]; this is an integer
/// source centre exactly when the mapped origin (with the half-pixel offset of
/// the affine-matrix convention when present) is an integer. At an integer
/// centre the nearest, linear, cubic, spline and Lanczos kernels all return the
/// source texel unchanged, so the transfer is a row copy. The blur-style and
/// area-average kernels do not have that property.
fn affine_unit_copy(
    m: [f64; 6],
    src_rect: RectI,
    src: &BitmapState,
    stretch_type: i64,
    pixel_center: bool,
) -> Option<(i32, i32)> {
    let kind = stretch_type & 0xffff;
    if !matches!(kind, 0..=13) {
        return None;
    }
    let width = i64::from(src_rect.2) - i64::from(src_rect.0);
    let height = i64::from(src_rect.3) - i64::from(src_rect.1);
    if width <= 0 || height <= 0 {
        return None;
    }
    let width = width as f64;
    let height = height as f64;
    const EPSILON: f64 = 1e-6;
    if (m[1] - width).abs() > EPSILON
        || (m[5] - height).abs() > EPSILON
        || m[2].abs() > EPSILON
        || m[4].abs() > EPSILON
    {
        return None;
    }
    // The points convention maps the source corner itself; the affine matrix
    // convention maps the corner pixel centre at -0.5. Both describe a
    // pixel-edge origin exactly when adding the convention offset lands on an
    // integer.
    let near_integer = |value: f64| (value - value.round()).abs() <= EPSILON;
    let (origin_x, origin_y) = if near_integer(m[0]) && near_integer(m[3]) {
        (m[0].round(), m[3].round())
    } else if pixel_center && near_integer(m[0] + 0.5) && near_integer(m[3] + 0.5) {
        ((m[0] + 0.5).round(), (m[3] + 0.5).round())
    } else {
        return None;
    };
    if !origin_x.is_finite()
        || !origin_y.is_finite()
        || origin_x < f64::from(i32::MIN)
        || origin_x > f64::from(i32::MAX)
        || origin_y < f64::from(i32::MIN)
        || origin_y > f64::from(i32::MAX)
    {
        return None;
    }
    if src_rect.0 < 0
        || src_rect.1 < 0
        || i64::from(src_rect.2) > i64::from(src.width)
        || i64::from(src_rect.3) > i64::from(src.height)
    {
        return None;
    }
    Some((origin_x as i32, origin_y as i32))
}

/// The nearest resampler's scanline pass over an axis-aligned quad.
///
/// The generic pass inverse-maps every destination pixel through the 2x2
/// matrix and clamps one sample per pixel. On an axis-aligned quad a
/// destination row reads a single source row, so the pass resolves that row
/// once and walks the destination row with the generic pass's arithmetic:
/// the sampled texel is the same, pixel for pixel.
///
/// The destination rows are independent, so the pass splits them into bands
/// and runs the bands in parallel.
fn affine_blit_nearest_rows(dst: &mut BitmapState, pass: AffinePass<'_>) {
    let dst_width = dst.width as i32;
    let src_width = pass.source.width as i32;
    let src_height = pass.source.height as i32;
    if dst_width <= 0 || src_width <= 0 || src_height <= 0 {
        return;
    }
    let row_bytes = dst_width as usize * 4;
    let rows = (pass.dest_rect.3 - pass.dest_rect.1) as usize;
    let columns = (pass.dest_rect.2 - pass.dest_rect.0) as usize;
    let band_start = pass.dest_rect.1 as usize * row_bytes;
    let Some(band) = dst.rgba.get_mut(band_start..band_start + rows * row_bytes) else {
        return;
    };
    let threads = affine_thread_count(rows, columns);
    if threads <= 1 {
        affine_nearest_band(band, pass.dest_rect.1, dst_width, pass);
        return;
    }
    let rows_per_band = rows.div_ceil(threads);
    let chunk_bytes = rows_per_band * row_bytes;
    let chunks: Vec<&mut [u8]> = band.chunks_mut(chunk_bytes).collect();
    std::thread::scope(|scope| {
        for (index, chunk) in chunks.into_iter().enumerate() {
            let first_row = pass.dest_rect.1 + (index * rows_per_band) as i32;
            scope.spawn(move || {
                affine_nearest_band(chunk, first_row, dst_width, pass);
            });
        }
    });
}

/// The number of bands the nearest pass splits its destination rows across.
///
/// A pass that is short or narrow stays on the calling thread: the threads
/// it would spawn cost more to start than such a pass saves. A wide pass
/// splits into bands that each cover enough pixels to pay for their thread.
fn affine_thread_count(rows: usize, columns: usize) -> usize {
    const MIN_ROWS_PER_BAND: usize = 64;
    const MIN_PIXELS_PER_BAND: usize = 1 << 18;
    if rows < MIN_ROWS_PER_BAND * 2 {
        return 1;
    }
    let pixels = rows.saturating_mul(columns);
    if pixels < MIN_PIXELS_PER_BAND * 2 {
        return 1;
    }
    let available = std::thread::available_parallelism().map_or(1, |count| count.get());
    available
        .clamp(1, 8)
        .min(rows / MIN_ROWS_PER_BAND)
        .min(pixels / MIN_PIXELS_PER_BAND)
        .max(1)
}

/// The map and the blend an affine pass walks with.
#[derive(Clone, Copy)]
struct AffinePass<'a> {
    /// The forward map of the mapped quad.
    map: [f64; 6],
    /// The inverse of the map's 2x2 part.
    inverse: [f64; 4],
    /// The source bitmap.
    source: &'a BitmapState,
    /// The source rectangle the pass reads.
    source_rect: RectI,
    /// The clipped destination rectangle of the pass.
    dest_rect: RectI,
    /// The resampler.
    stretch_type: i64,
    /// The resolved blend kernel.
    kernel: ModeKernel,
    /// The source opacity.
    opa: u8,
    /// Whether the pass composites with the plain source-over instead of the
    /// operation mode's kernel.
    source_over: bool,
}

/// One destination column or row of a separable bilinear affine pass.
#[derive(Clone, Copy)]
struct AffineAxisTap {
    /// The source coordinate the generic pass computes for this column/row.
    coordinate: f32,
    /// The first source index the kernel reads; the second is `index + 1`.
    index: i32,
    /// The kernel weights of `index` and `index + 1`.
    first_weight: f32,
    second_weight: f32,
    /// Whether the generic pass's source-range check accepts this column/row.
    inside: bool,
}

/// A separable bilinear affine pass for an axis-aligned map.
///
/// The generic pass inverse-maps every destination pixel and evaluates the
/// kernel there. For an axis-aligned quad the source x depends on the
/// destination column alone and the source y on the destination row alone, so
/// the taps and weights repeat across the image. Building them once and
/// walking the destination with the same float arithmetic samples exactly the
/// pixels the generic pass samples.
struct AffineAxisAlignedBilinear {
    /// First destination column the column table covers.
    x0: i32,
    /// The tap of each destination column, in order.
    columns: Vec<AffineAxisTap>,
    /// First destination row the row table covers.
    y0: i32,
    /// The tap of each destination row, in order.
    rows: Vec<AffineAxisTap>,
    /// Source width in pixels (the kernel clamps to it).
    source_width: usize,
    /// Source height in pixels.
    source_height: usize,
}

/// The largest source coordinate the separable pass accepts.
///
/// `index as f32` and `(index + 1) as f32` must be exact for the generic
/// pass's tap arithmetic, which holds below 2^23. A larger coordinate takes
/// the generic pass, which has no such bound.
const MAX_AXIS_COORDINATE: f32 = 8_388_608.0;

impl AffineAxisAlignedBilinear {
    /// Builds the separable pass for `pass`, or `None` when the resampler is
    /// not bilinear, the map shears or rotates, or a source coordinate cannot
    /// use the generic pass's tap arithmetic.
    fn new(pass: &AffinePass<'_>) -> Option<Self> {
        if !matches!(pass.stretch_type, 1 | 2 | 4) {
            return None;
        }
        // The generic pass's source x is `inv[0]*px + inv[1]*py`; an
        // axis-aligned map makes `inv[1]` and `inv[2]` signed zeros, so each
        // axis depends on its own destination coordinate alone.
        if pass.map[1] == 0.0 || pass.map[5] == 0.0 || pass.map[2] != 0.0 || pass.map[4] != 0.0 {
            return None;
        }
        if !pass.map[0].is_finite()
            || !pass.map[3].is_finite()
            || !pass.inverse[0].is_finite()
            || !pass.inverse[3].is_finite()
        {
            return None;
        }
        if pass.source.width == 0
            || pass.source.height == 0
            || pass.source.width > i32::MAX as u32
            || pass.source.height > i32::MAX as u32
        {
            return None;
        }
        let source_width = pass.source.width as usize;
        let source_height = pass.source.height as usize;
        let source_extent_x = (pass.source_rect.2 - pass.source_rect.0) as f64;
        let source_extent_y = (pass.source_rect.3 - pass.source_rect.1) as f64;
        if source_extent_x <= 0.0 || source_extent_y <= 0.0 {
            return None;
        }
        let (x0, x1) = (pass.dest_rect.0, pass.dest_rect.2);
        let (y0, y1) = (pass.dest_rect.1, pass.dest_rect.3);
        if x0 < 0 || x1 <= x0 || y0 < 0 || y1 <= y0 {
            return None;
        }
        let column_count = usize::try_from(x1 - x0).ok()?;
        let row_count = usize::try_from(y1 - y0).ok()?;
        let mut columns = Vec::with_capacity(column_count);
        for x in x0..x1 {
            columns.push(axis_tap(
                x,
                pass.map[0],
                pass.inverse[0],
                pass.source_rect.0 as f32,
                source_extent_x,
            )?);
        }
        let mut rows = Vec::with_capacity(row_count);
        for y in y0..y1 {
            rows.push(axis_tap(
                y,
                pass.map[3],
                pass.inverse[3],
                pass.source_rect.1 as f32,
                source_extent_y,
            )?);
        }
        Some(Self {
            x0,
            columns,
            y0,
            rows,
            source_width,
            source_height,
        })
    }

    /// Runs the pass over the destination rectangle of `pass`.
    fn run(&self, dst: &mut BitmapState, pass: &AffinePass<'_>) {
        let dest = pass.dest_rect;
        let row_bytes = match usize::try_from(dst.width)
            .ok()
            .and_then(|w| w.checked_mul(4))
        {
            Some(row_bytes) if row_bytes > 0 => row_bytes,
            _ => return,
        };
        let Ok(rows) = usize::try_from(dest.3 - dest.1) else {
            return;
        };
        let Ok(columns) = usize::try_from(dest.2 - dest.0) else {
            return;
        };
        let Some(band_len) = rows.checked_mul(row_bytes) else {
            return;
        };
        let Some(band_start) = usize::try_from(dest.1)
            .ok()
            .and_then(|row| row.checked_mul(row_bytes))
        else {
            return;
        };
        let Some(band) = dst
            .rgba
            .get_mut(band_start..band_start.saturating_add(band_len))
        else {
            return;
        };
        let threads = affine_thread_count(rows, columns);
        if threads <= 1 {
            self.run_band(band, dest.1, row_bytes, pass.source);
            return;
        }
        let rows_per_band = rows.div_ceil(threads);
        let chunk_bytes = rows_per_band.saturating_mul(row_bytes);
        let chunks: Vec<&mut [u8]> = band.chunks_mut(chunk_bytes).collect();
        std::thread::scope(|scope| {
            for (index, chunk) in chunks.into_iter().enumerate() {
                let first_row = dest.1 + (index * rows_per_band) as i32;
                scope.spawn(move || self.run_band(chunk, first_row, row_bytes, pass.source));
            }
        });
    }

    /// Runs one band of destination rows.
    fn run_band(&self, band: &mut [u8], first_row: i32, row_bytes: usize, src: &BitmapState) {
        let Some(first) = usize::try_from(first_row - self.y0).ok() else {
            return;
        };
        let rows = band.len() / row_bytes;
        let Some(table) = self.rows.get(first..first.saturating_add(rows)) else {
            return;
        };
        let source_height = self.source_height as i32;
        let source_width = self.source_width as i32;
        let column_start = self.x0 as usize * 4;
        for (row, pixels) in table.iter().zip(band.chunks_exact_mut(row_bytes)) {
            if !row.inside {
                continue;
            }
            let Some(pixels) = pixels.get_mut(column_start..) else {
                continue;
            };
            let source_row0 =
                self.clamped_index(row.index, source_height) as usize * self.source_width;
            let source_row1 = self.clamped_index(row.index.saturating_add(1), source_height)
                as usize
                * self.source_width;
            for (column, target) in self
                .columns
                .iter()
                .zip(pixels.as_chunks_mut::<4>().0.iter_mut())
            {
                if !column.inside {
                    continue;
                }
                let source_col0 = self.clamped_index(column.index, source_width) as usize;
                let source_col1 =
                    self.clamped_index(column.index.saturating_add(1), source_width) as usize;
                let color = self.sample(
                    src,
                    row,
                    column,
                    (source_row0, source_row1),
                    (source_col0, source_col1),
                );
                target.copy_from_slice(&color);
            }
        }
    }

    /// The clamped source index the kernel reads for `index`.
    fn clamped_index(&self, index: i32, limit: i32) -> i32 {
        index.clamp(0, limit - 1)
    }

    /// Samples one destination pixel with the generic pass's tap order and
    /// float arithmetic.
    ///
    /// The generic kernel skips a zero weight; adding the same `pixel * 0.0`
    /// term instead leaves the accumulator and the weight sum unchanged, so
    /// the four taps run unconditionally.
    fn sample(
        &self,
        src: &BitmapState,
        row: &AffineAxisTap,
        column: &AffineAxisTap,
        source_row_offsets: (usize, usize),
        source_columns: (usize, usize),
    ) -> [u8; 4] {
        let weight00 = row.first_weight * column.first_weight;
        let weight01 = row.first_weight * column.second_weight;
        let weight10 = row.second_weight * column.first_weight;
        let weight11 = row.second_weight * column.second_weight;
        let offset00 = (source_row_offsets.0 + source_columns.0) * 4;
        let offset01 = (source_row_offsets.0 + source_columns.1) * 4;
        let offset10 = (source_row_offsets.1 + source_columns.0) * 4;
        let offset11 = (source_row_offsets.1 + source_columns.1) * 4;
        let p00 = &src.rgba[offset00..offset00 + 4];
        let p01 = &src.rgba[offset01..offset01 + 4];
        let p10 = &src.rgba[offset10..offset10 + 4];
        let p11 = &src.rgba[offset11..offset11 + 4];
        let mut acc = [0.0f32; 4];
        for (channel, value) in acc.iter_mut().enumerate() {
            *value += f32::from(p00[channel]) * weight00;
            *value += f32::from(p01[channel]) * weight01;
            *value += f32::from(p10[channel]) * weight10;
            *value += f32::from(p11[channel]) * weight11;
        }
        let wsum = weight00 + weight01 + weight10 + weight11;
        if wsum.abs() < 1e-6 {
            return read_pixel_rect(
                src,
                (0, 0, self.source_width as i32, self.source_height as i32),
                column.coordinate.round() as i32,
                row.coordinate.round() as i32,
            );
        }
        let mut out = [0u8; 4];
        if wsum == 1.0 {
            for (channel, value) in acc.iter().enumerate() {
                out[channel] = value.round().clamp(0.0, 255.0) as u8;
            }
        } else {
            for (channel, value) in acc.iter().enumerate() {
                out[channel] = (*value / wsum).round().clamp(0.0, 255.0) as u8;
            }
        }
        out
    }
}

/// The tap of one destination column or row.
fn axis_tap(
    destination: i32,
    origin: f64,
    inverse: f64,
    source_origin: f32,
    source_extent: f64,
) -> Option<AffineAxisTap> {
    let position = f64::from(destination) + 0.5 - origin;
    let unit = inverse * position;
    if !(0.0..=1.0).contains(&unit) {
        return Some(AffineAxisTap {
            coordinate: 0.0,
            index: 0,
            first_weight: 0.0,
            second_weight: 0.0,
            inside: false,
        });
    }
    let coordinate = source_origin + (unit * source_extent) as f32 - 0.5;
    if !coordinate.is_finite() || coordinate.abs() > MAX_AXIS_COORDINATE {
        return None;
    }
    let index = coordinate.floor() as i32;
    let first_weight = (1.0 - (coordinate - index as f32).abs()).max(0.0);
    let second_weight = (1.0 - (coordinate - (index + 1) as f32).abs()).max(0.0);
    Some(AffineAxisTap {
        coordinate,
        index,
        first_weight,
        second_weight,
        inside: true,
    })
}

/// The nearest pass over one band of destination rows.
///
/// `band` holds the destination rows from `first_row`, in order.
fn affine_nearest_band(band: &mut [u8], first_row: i32, dst_width: i32, pass: AffinePass<'_>) {
    match affine_blend_of(&pass) {
        AffineBlend::Replace => {
            affine_nearest_band_with(band, first_row, dst_width, pass, ReplaceBlend);
        }
        AffineBlend::SourceOver => {
            affine_nearest_band_with(band, first_row, dst_width, pass, SourceOverBlend);
        }
        AffineBlend::Mode => {
            affine_nearest_band_with(band, first_row, dst_width, pass, ModeBlend);
        }
    }
}

/// The nearest pass over one band of destination rows, with its blend
/// resolved.
fn affine_nearest_band_with<B: BandBlend>(
    band: &mut [u8],
    first_row: i32,
    dst_width: i32,
    pass: AffinePass<'_>,
    blend: B,
) {
    let AffinePass {
        map: m,
        inverse: inv,
        source: src,
        source_rect: src_rect,
        dest_rect: dc,
        kernel,
        opa,
        ..
    } = pass;
    let sw = (src_rect.2 - src_rect.0) as f64;
    let sh = (src_rect.3 - src_rect.1) as f64;
    let src_width = src.width as i32;
    let src_height = src.height as i32;
    let row_bytes = dst_width as usize * 4;
    let src_row_bytes = src_width as usize * 4;
    let column_start = usize::try_from(dc.0).ok().and_then(|x| x.checked_mul(4));
    let column_end = usize::try_from(dc.2).ok().and_then(|x| x.checked_mul(4));
    let (Some(column_start), Some(column_end)) = (column_start, column_end) else {
        return;
    };
    for (index, row) in band.chunks_exact_mut(row_bytes).enumerate() {
        let y = first_row + index as i32;
        let py = y as f64 + 0.5 - m[3];
        // The map is axis-aligned, so the source row is the same for every
        // pixel of this destination row.
        let v = inv[3] * py;
        if !(0.0..=1.0).contains(&v) {
            continue;
        }
        let fy = src_rect.1 as f32 + (v * sh) as f32 - 0.5;
        // The source row is the floor of the sample position, clamped to the
        // source. A negative position clamps to the first row either way, so
        // the truncation is the floor.
        let sy = ((fy + 0.5) as i32).clamp(0, src_height - 1);
        let row_start = sy as usize * src_row_bytes;
        let Some(source_row) = src.rgba.get(row_start..row_start + src_row_bytes) else {
            continue;
        };
        // The `u` term of the inverse map that does not depend on the
        // destination column is the same for the whole row.
        let inv1_py = inv[1] * py;
        let Some(pixels) = row.get_mut(column_start..column_end) else {
            continue;
        };
        let pixels = pixels.as_chunks_mut::<4>().0;
        // The destination column's half-pixel position grows by exactly one
        // per column, so it is stepped instead of recomputed.
        let sampler = move |column: i32, _row: i32| -> Option<[u8; 4]> {
            let px = column as f64 + 0.5 - m[0];
            let u = inv[0] * px + inv1_py;
            if !(0.0..=1.0).contains(&u) {
                return None;
            }
            let fx = src_rect.0 as f32 + (u * sw) as f32 - 0.5;
            // The source column is the floor of the sample position, clamped
            // to the source; a negative position clamps to the first column
            // either way, so the truncation is the floor.
            let sx = ((fx + 0.5) as i32).clamp(0, src_width - 1);
            let source_offset = sx as usize * 4;
            Some([
                source_row[source_offset],
                source_row[source_offset + 1],
                source_row[source_offset + 2],
                source_row[source_offset + 3],
            ])
        };
        let mut source = Sampled::new(sampler);
        source.begin_row(y, dc.0, dc.2);
        let mut colours = source.colours();
        blend.blend_row(kernel, opa, &mut colours, pixels);
    }
}

/// The draw face `dfAuto` — the face is resolved from the layer's type.
const FACE_AUTO: i32 = 128;
/// The draw face `dfOpaque` — the surface ignores its alpha.
const FACE_OPAQUE: i32 = 1;
/// The draw face `dfMask` — the layer draws its mask plane.
const FACE_MASK: i32 = 2;
/// The draw face `dfProvince` — the layer draws its province plane.
const FACE_PROVINCE: i32 = 3;
/// The draw face `dfAddAlpha` — the surface stores an additive
/// (premultiplied) alpha.
const FACE_ADD_ALPHA: i32 = 4;

/// The backdrop an opaque layer's composited content starts from: opaque
/// black, so the layer's own image and its children are composited over an
/// opaque surface and the content's alpha is 255 wherever they do not reach.
const OPAQUE_BACKDROP: [u8; 4] = [0, 0, 0, 255];

/// The stored alpha handling a layer's draw face names.
///
/// The face is resolved from the layer's type when it is `dfAuto`, and the
/// face names the stored alpha of the surface the layer is drawn onto: the
/// alpha face stores a straight alpha, the additive-alpha face a
/// premultiplied one, and the opaque face none.
fn dest_alpha_for_face(layer: &crate::scene::LayerState) -> DestAlpha {
    match layer.face {
        FACE_OPAQUE => DestAlpha::Opaque,
        FACE_ADD_ALPHA => DestAlpha::Additive,
        FACE_AUTO => dest_alpha_for_blend(layer.blend),
        _ => DestAlpha::Straight,
    }
}

/// The stored alpha handling a blend mode's face names.
///
/// The types that use their alpha channel get the alpha face, the
/// additive-alpha type gets the additive-alpha face, and every other type
/// gets the opaque face.
fn dest_alpha_for_blend(blend: BlendMode) -> DestAlpha {
    match blend {
        BlendMode::SourceOver
        | BlendMode::PsNormal
        | BlendMode::PsAdditive
        | BlendMode::PsSubtractive
        | BlendMode::PsMultiplicative
        | BlendMode::PsScreen
        | BlendMode::DestinationDependent(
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
        ) => DestAlpha::Straight,
        BlendMode::AddAlpha => DestAlpha::Additive,
        _ => DestAlpha::Opaque,
    }
}

/// The operation-mode number the blend pass uses for the generic
/// [`BlendMode`] stored on a layer.
///
/// The operation modes share the native layer-type numbering
/// (`omOpaque == ltOpaque == 1`, …), so each generic mode maps to the type
/// whose behaviour it names. The subtree composite starts from the typed L2
/// blend; the `operate*` family receives an explicit native operation mode
/// from L3.
const fn blend_operation_mode(blend: BlendMode) -> i64 {
    match blend {
        BlendMode::Replace => 1,           // omOpaque / ltOpaque
        BlendMode::SourceOver => 2,        // omAlpha / ltAlpha
        BlendMode::Additive => 3,          // omAdditive / ltAdditive
        BlendMode::Subtractive => 4,       // omSubtractive / ltSubtractive
        BlendMode::Multiply => 5,          // omMultiplicative / ltMultiplicative
        BlendMode::AddAlpha => 12,         // omAddAlpha / ltAddAlpha
        BlendMode::Screen => 11,           // omScreen / ltScreen
        BlendMode::PsNormal => 13,         // omPsNormal / ltPsNormal
        BlendMode::PsAdditive => 14,       // omPsAdditive / ltPsAdditive
        BlendMode::PsSubtractive => 15,    // omPsSubtractive / ltPsSubtractive
        BlendMode::PsMultiplicative => 16, // omPsMultiplicative / ltPsMultiplicative
        BlendMode::PsScreen => 17,         // omPsScreen / ltPsScreen
        BlendMode::DestinationDependent(kind) => match kind {
            DstBlend::ColorDodge => 8,    // omDodge / ltDodge
            DstBlend::PsColorDodge => 21, // omPsColorDodge / ltPsColorDodge
            DstBlend::ColorDodge5 => 22,  // omPsColorDodge5 / ltPsColorDodge5
            DstBlend::ColorBurn => 23,    // omPsColorBurn / ltPsColorBurn
            DstBlend::Darken => 9,        // omDarken / ltDarken
            DstBlend::PsDarken => 25,     // omPsDarken / ltPsDarken
            DstBlend::Lighten => 10,      // omLighten / ltLighten
            DstBlend::PsLighten => 24,    // omPsLighten / ltPsLighten
            DstBlend::Difference => 26,   // omPsDifference / ltPsDifference
            DstBlend::Difference5 => 27,  // omPsDifference5 / ltPsDifference5
            DstBlend::Exclusion => 28,    // omPsExclusion / ltPsExclusion
            DstBlend::Overlay => 18,      // omPsOverlay / ltPsOverlay
            DstBlend::HardLight => 19,    // omPsHardLight / ltPsHardLight
            DstBlend::SoftLight => 20,    // omPsSoftLight / ltPsSoftLight
        },
    }
}

/// Whether `id` is a (direct or indirect) child of `ancestor` in the layer
/// tree, so a subtree walk can be restricted to the root's descendants; a
/// sibling window root is a separate tree.
fn is_descendant(scene: &Scene, id: u32, ancestor: u32) -> bool {
    let mut current = id;
    for _ in 0..4096 {
        let Some(layer) = scene.layer(current) else {
            return false;
        };
        match layer.parent {
            Some(parent) if parent == ancestor => return true,
            Some(parent) => current = parent,
            None => return false,
        }
    }
    false
}

/// Whether `layer` has at least one direct child that is itself visible with
/// nonzero opacity.
fn has_visible_child(scene: &Scene, layer: &crate::scene::LayerState) -> bool {
    layer.children.iter().any(|&child| {
        scene
            .layer(child)
            .is_some_and(|c| c.visible && c.opacity != 0.0)
    })
}

/// Product of the opacities from `id` up to (but excluding) `root`.
///
/// The subtree root's own opacity is applied by the projection when it draws
/// the rendered content, so it must not be baked into the cache; a deeper
/// layer's own opacity and every intermediate ancestor's do belong to the
/// composited pixels.
fn subtree_opacity(scene: &Scene, id: u32, root: u32) -> f32 {
    let mut opacity = 1.0f32;
    let mut current = Some(id);
    for _ in 0..1024 {
        let Some(c) = current else { break };
        if c == root {
            break;
        }
        let Some(layer) = scene.layer(c) else { break };
        opacity *= layer.opacity.clamp(0.0, 1.0);
        current = layer.parent;
    }
    opacity
}

/// Allocate a zeroed `w` x `h` RGBA bitmap in the scene. `None` when the
/// size overflows or the allocation fails.
fn alloc_bitmap(scene: &mut Scene, w: u32, h: u32) -> Option<u32> {
    let bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let mut rgba = Vec::new();
    if rgba.try_reserve_exact(bytes).is_err() {
        return None;
    }
    rgba.resize(bytes, 0);
    Some(scene.add_bitmap(w, h, rgba))
}

/// Allocate `root`'s composited subtree content at `w` x `h`, reusing the
/// existing one when its size already matches. A newly allocated content is
/// empty, so the whole area has to be drawn into it: the layer's region
/// covers its own rectangle.
fn ensure_layer_content(scene: &mut Scene, root: u32, w: u32, h: u32) -> Option<(u32, bool)> {
    if let Some(id) = scene.layer(root)?.cache_content {
        if scene.bitmap(id).map(|b| (b.width, b.height)) == Some((w, h)) {
            return Some((id, false));
        }
        scene.remove_bitmap(id);
        if scene.layer(root)?.cache_bitmap == Some(id) {
            scene.set_cache_bitmap(root, None);
        }
    }
    let id = alloc_bitmap(scene, w, h)?;
    let layer = scene.layer_mut_untracked(root)?;
    layer.cache_content = Some(id);
    // The new content is empty, so the whole area is what has to be drawn.
    scene.mark_layer_changed(root);
    Some((id, true))
}

/// Drop `root`'s composited content, and the cache-slot bitmap with it when
/// the slot holds that content.
///
/// The cache slot holds either the composited content or the running
/// transition's frame, and the content slot holds the composited content. The
/// content goes with the refresh; the slot survives it, unless the slot *is*
/// the content — then it goes with the content and is released once.
///
/// The content is gone, so the layer draws its own image again until it is
/// composited anew; the layer's own region says so.
fn release_subtree_caches(scene: &mut Scene, root: u32) {
    let (content, display) = match scene.layer_mut_untracked(root) {
        Some(layer) => (layer.cache_content.take(), layer.cache_bitmap.take()),
        None => return,
    };
    let slot_is_content = display.is_some() && display == content;
    if let Some(content) = content {
        scene.release_bitmap(content);
    }
    if !slot_is_content
        && let Some(display) = display
        && let Some(layer) = scene.layer_mut_untracked(root)
    {
        layer.cache_bitmap = Some(display);
    }
}

/// Allocate or reuse `root`'s transition frame at `w` x `h`: the bitmap a
/// whole-subtree transition blends into, which the projection draws in place
/// of the layer's subtree. Distinct from the composited content so the blend
/// never overwrites the content it reads.
pub fn ensure_transition_display(scene: &mut Scene, root: u32, w: u32, h: u32) -> Option<u32> {
    let layer = scene.layer(root)?;
    if let Some(id) = layer.cache_bitmap
        // A cache slot that holds the layer's own image or its composited
        // content is not a transition display: blending into it would
        // overwrite script-owned pixels and invalidate the content the frame
        // samples. Only a display left by this transition is reusable.
        && layer.cache_content != Some(id)
        && layer.bitmap != Some(id)
        && scene.bitmap(id).map(|b| (b.width, b.height)) == Some((w, h))
    {
        return Some(id);
    }
    let stale = scene.layer_mut_untracked(root)?.cache_bitmap.take();
    if let Some(old) = stale {
        scene.release_bitmap(old);
    }
    let id = alloc_bitmap(scene, w, h)?;
    scene.set_cache_bitmap(root, Some(id));
    Some(id)
}

/// Allocate or reuse `root`'s self image at `w` x `h`: the image a transition
/// blends this layer's own image and another layer's into while the layer's
/// children keep drawing live. It is drawn in place of the layer's main image
/// and is distinct from it, so the blend never overwrites pixels a script can
/// read. `None` for an unknown layer or an image that cannot be allocated;
/// the slot is not part of the subtree cache and [`release_subtree_caches`]
/// leaves it alone.
pub fn ensure_transition_self_image(scene: &mut Scene, root: u32, w: u32, h: u32) -> Option<u32> {
    if let Some(id) = scene.layer(root)?.transition_self
        && scene.bitmap(id).map(|b| (b.width, b.height)) == Some((w, h))
    {
        return Some(id);
    }
    scene.set_transition_self_image(root, None);
    let id = alloc_bitmap(scene, w, h)?;
    scene.set_transition_self_image(root, Some(id));
    Some(id)
}

/// The region of the root's composite that has to be reconstructed, in the
/// root's own coordinate space.
///
/// The root's own region holds what changed in the root's own contribution
/// and what the descendants' changes were propagated into it: a change to a
/// descendant marks the descendant's rectangle and the ancestors' regions
/// with it, converted into each ancestor's space on the way up.
///
/// The descendants' own regions are added again here, converted with the
/// positions they hold now: a descendant that moved after its change was
/// propagated still has to be redrawn where it is.
///
/// `None` — the content is current: nothing a composite sees changed since
/// the content was written.
fn subtree_content_region(scene: &Scene, root: u32, w: u32, h: u32) -> Option<Rect> {
    let plane = Rect::new(0, 0, w, h);
    // The area a layer reconstructs is its own region alone. The
    // descendants' regions are settled by the descendants' own composites.
    scene
        .layer(root)
        .and_then(|layer| layer.content_region)
        .and_then(|region| region.intersection(&plane))
}

/// The image a subtree draw samples.
enum SubtreeSource {
    /// The layer's own live cache: the composited subtree at the layer rect,
    /// with no image placement of its own.
    Cache(u32),
    /// A bitmap placed through the layer's `imageLeft`/`imageTop`/
    /// `imageWidth`/`imageHeight` transform.
    Bitmap(u32),
    /// A plane derived from the layer's main image or province buffer, which
    /// has no bitmap in the scene to borrow.
    Derived(BitmapState),
}

impl SubtreeSource {
    /// The dimensions the source presents to the placement model.
    fn dims(&self, scene: &Scene) -> Option<(u32, u32)> {
        match self {
            Self::Cache(id) | Self::Bitmap(id) => scene
                .bitmap(*id)
                .map(|bitmap| (bitmap.width, bitmap.height)),
            Self::Derived(bitmap) => Some((bitmap.width, bitmap.height)),
        }
    }
}

/// The cache bitmap a descendant layer draws in place of its live subtree.
///
/// The cache is live while a consumer requires it
/// ([`Scene::inc_cache_enabled_count`]), it is the composited content rather
/// than a transition frame, and the layer has no region left to
/// reconstruct: the region is what says whether the cached bitmap still
/// holds the content the tree describes.
///
/// The layer that owns the composite is never its own source: it is writing
/// that cache.
fn live_subtree_cache(layer: &crate::scene::LayerState, root: u32) -> Option<u32> {
    if layer.id == root || layer.cache_enabled_count == 0 || layer.transition_self.is_some() {
        return None;
    }
    let cache = layer.cache_bitmap?;
    if layer.cache_content != Some(cache) {
        return None;
    }
    layer.content_region.is_none().then_some(cache)
}

/// What a subtree draw draws.
///
/// The content of a layer is its own image with the descendants composited
/// on top of it. The own image is the base of the content and a coverage
/// plane — the mask or the province face — is not the layer's image at all:
/// both are drawn over the destination as they are. Every other image is
/// composited with the method its type names and the destination's face
/// selects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubtreeKind {
    /// The content's base or a coverage plane: drawn over the destination as
    /// it is.
    Plain,
    /// The layer's image: composited with the method its type names and the
    /// destination's face selects.
    Image,
}

/// One resolved draw for the subtree cache: the source, its placement in the
/// cache, and the draw face.
struct SubtreeDraw {
    source: SubtreeSource,
    dx: i32,
    dy: i32,
    /// Destination size in cache pixels; differs from the source region only
    /// when the layer scales its image.
    dw: i32,
    dh: i32,
    /// Source region in bitmap pixels.
    src: RectI,
    mode: i64,
    opa: u8,
    hold_alpha: bool,
    /// What the draw draws.
    kind: SubtreeKind,
    /// The stored alpha handling the draw's blend runs against.
    ///
    /// Every draw lands in the root's cache, so the root's face names it:
    /// the alpha face stores a straight alpha, the additive-alpha face a
    /// premultiplied one, and the opaque face none.
    dst_alpha: DestAlpha,
    /// The layer's own blend, as the generic mode a renderer draws with.
    ///
    /// The `mode` above is the numeric operation mode the byte tables use;
    /// this is the mode the layer carries, and it is the mode the live
    /// projection draws the layer with. The device path draws with it, so
    /// the device composite paints the picture the layer would draw live.
    blend: BlendMode,
    /// Whether the source is read as an opaque image.
    ///
    /// The copy method reads the source as an opaque image on every face but
    /// the opaque one, so the source's alpha becomes the destination's.
    treat_as_opaque: bool,
}

/// A `width` x `height` grayscale image (the `dfMask`/`dfProvince` face).
fn grayscale_bitmap(
    width: u32,
    height: u32,
    value: impl Fn(u32, u32) -> u8,
) -> Option<BitmapState> {
    let bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let mut rgba = Vec::new();
    if rgba.try_reserve_exact(bytes).is_err() {
        return None;
    }
    rgba.resize(bytes, 0);
    for y in 0..height {
        for x in 0..width {
            let gray = value(x, y);
            let i = (y as usize * width as usize + x as usize) * 4;
            rgba[i] = gray;
            rgba[i + 1] = gray;
            rgba[i + 2] = gray;
            rgba[i + 3] = 255;
        }
    }
    Some(BitmapState::new(width, height, rgba))
}

/// The bitmap id a layer contributes to its own composite: the main image,
/// or the self image a transition stands in for it while the subtree stays
/// live. The `dfMask`/`dfProvince` faces derive their plane from the main
/// image or the province buffer, so they keep the main image.
fn subtree_drawn_image(layer: &crate::scene::LayerState) -> Option<u32> {
    match layer.face {
        FACE_MASK | FACE_PROVINCE => layer.bitmap,
        _ => layer.drawn_image(),
    }
}

/// The image a layer contributes to the composite: its live cache when one is
/// current, otherwise its `face` — the `dfMask`/`dfProvince` plane, or the
/// main image (or transition self image) it draws.
fn subtree_source(
    scene: &Scene,
    layer: &crate::scene::LayerState,
    root: u32,
) -> Option<SubtreeSource> {
    if let Some(cache) = live_subtree_cache(layer, root) {
        return Some(SubtreeSource::Cache(cache));
    }
    match layer.face {
        FACE_MASK => {
            let main = layer.bitmap.and_then(|id| scene.bitmap(id))?;
            if !pixels_usable(main, "renderLayerSubtree") {
                return None;
            }
            grayscale_bitmap(main.width, main.height, |x, y| {
                main.pixel_offset(x, y)
                    .and_then(|i| main.rgba.get(i + 3).copied())
                    .unwrap_or(0)
            })
            .map(SubtreeSource::Derived)
        }
        FACE_PROVINCE => {
            let province = layer.province.as_deref()?;
            let width = layer.province_width;
            let height = layer.province_height;
            grayscale_bitmap(width, height, |x, y| {
                province
                    .get(y as usize * width as usize + x as usize)
                    .copied()
                    .unwrap_or(0)
            })
            .map(SubtreeSource::Derived)
        }
        _ => subtree_drawn_image(layer).map(SubtreeSource::Bitmap),
    }
}

/// Where a subtree draw lands in the cache.
struct SubtreePlacement {
    /// Layer offset relative to the subtree root.
    offset: (i32, i32),
    /// Image rectangle in layer coordinates.
    image: (i32, i32, u32, u32),
    /// Source bitmap size.
    bmp: (u32, u32),
    /// Layer `ClipRect` to intersect, or `None` for a cache, which covers the
    /// layer rect and carries no `ClipRect` of its own.
    clip: Option<Rect>,
    /// Intersection of this layer's absolute rect and every ancestor rect, in
    /// cache-root-relative coordinates. The subtree cache applies the same
    /// ancestor clip as the live projection.
    ancestor: Option<RectI>,
}

/// Resolve a layer's drawn region in the cache: the source region in bitmap
/// pixels and the destination rectangle, clipped to the layer rect and to
/// `placement.clip`. `dw`/`dh` differ from the source extent only when the
/// image is scaled.
fn subtree_placement(
    layer: &crate::scene::LayerState,
    placement: SubtreePlacement,
    cache: (u32, u32),
) -> Option<(RectI, RectI)> {
    let SubtreePlacement {
        offset: (rel_x, rel_y),
        image: (image_left, image_top, img_w, img_h),
        bmp: (bmp_w, bmp_h),
        clip,
        ancestor,
    } = placement;
    let (w, h) = cache;
    if img_w == 0 || img_h == 0 {
        return None;
    }
    let img_x = rel_x.saturating_add(image_left);
    let img_y = rel_y.saturating_add(image_top);
    let img_x1 = img_x.saturating_add(img_w as i32);
    let img_y1 = img_y.saturating_add(img_h as i32);
    let rect_x1 = rel_x.saturating_add(layer.rect.w as i32);
    let rect_y1 = rel_y.saturating_add(layer.rect.h as i32);
    let (clx0, cly0, clx1, cly1) = clip_rect(clip);
    let (ax0, ay0, ax1, ay1) = ancestor.unwrap_or((i32::MIN, i32::MIN, i32::MAX, i32::MAX));
    let dx0 = img_x
        .saturating_add(clx0)
        .max(img_x)
        .max(rel_x)
        .max(0)
        .max(ax0);
    let dy0 = img_y
        .saturating_add(cly0)
        .max(img_y)
        .max(rel_y)
        .max(0)
        .max(ay0);
    let dx1 = img_x
        .saturating_add(clx1)
        .min(img_x1)
        .min(rect_x1)
        .min(w as i32)
        .min(ax1);
    let dy1 = img_y
        .saturating_add(cly1)
        .min(img_y1)
        .min(rect_y1)
        .min(h as i32)
        .min(ay1);
    if dx1 <= dx0 || dy1 <= dy0 {
        return None;
    }
    let scale_x = f64::from(bmp_w) / f64::from(img_w);
    let scale_y = f64::from(bmp_h) / f64::from(img_h);
    let sx0 = ((f64::from(dx0 - img_x) * scale_x).floor().max(0.0)) as i32;
    let sy0 = ((f64::from(dy0 - img_y) * scale_y).floor().max(0.0)) as i32;
    let sx1 = ((f64::from(dx1 - img_x) * scale_x)
        .ceil()
        .min(f64::from(bmp_w))) as i32;
    let sy1 = ((f64::from(dy1 - img_y) * scale_y)
        .ceil()
        .min(f64::from(bmp_h))) as i32;
    if sx1 <= sx0 || sy1 <= sy0 {
        return None;
    }
    Some(((sx0, sy0, sx1, sy1), (dx0, dy0, dx1, dy1)))
}

/// An `i32` bound for a pixel dimension.
fn rect_i32(value: u32) -> i32 {
    value.min(i32::MAX as u32) as i32
}

/// Intersect two absolute layer rectangles. A non-overlapping pair yields a
/// zero-sized rectangle at the shared origin.
fn intersect_layer_rects(a: Rect, b: Rect) -> Rect {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right =
        a.x.saturating_add(rect_i32(a.w))
            .min(b.x.saturating_add(rect_i32(b.w)));
    let bottom =
        a.y.saturating_add(rect_i32(a.h))
            .min(b.y.saturating_add(rect_i32(b.h)));
    Rect::new(
        left,
        top,
        (right.saturating_sub(left).max(0)) as u32,
        (bottom.saturating_sub(top).max(0)) as u32,
    )
}

/// Resolve the back-to-front draws for `root` and its subtree, relative to
/// `root`'s origin, using the same `imageLeft`/`imageTop`/`imageWidth`/
/// `imageHeight` placement the render projection applies. A layer whose own
/// cache is live draws that cache and covers its descendants.
///
/// `order` is the paint order of the window the root belongs to; the caller
/// reads it once and hands it down.
fn collect_subtree_draws(
    scene: &Scene,
    order: &[u32],
    root: u32,
    w: u32,
    h: u32,
) -> Vec<SubtreeDraw> {
    let Some(root_layer) = scene.layer(root) else {
        return Vec::new();
    };
    let Some((root_ax, root_ay)) = scene.absolute_offset(root) else {
        return Vec::new();
    };
    let mut draws = Vec::new();
    // The composite writes every draw into the root's cache, so the root's
    // face names the stored alpha of that surface: the alpha face stores a
    // straight alpha, the additive-alpha face a premultiplied one, and the
    // opaque face none.
    let dst_alpha = dest_alpha_for_face(root_layer);
    // Layer id -> the live cache bitmap whose pixels already cover it.
    let mut covered: Map<u32, u32> = crate::hasher::map();
    // Layer id -> the absolute intersection of its rect and every ancestor
    // rect. A texture-less container still has to clip its descendants.
    let mut subtree_clips: Map<u32, Option<Rect>> = crate::hasher::map();
    for &id in order {
        if id != root && !is_descendant(scene, id, root) {
            continue;
        }
        let Some(layer) = scene.layer(id) else {
            continue;
        };
        // A live cache in a cached ancestor already contains this layer's
        // pixels, so it contributes no draw of its own.
        if let Some(owner) = layer
            .parent
            .and_then(|parent| covered.get(&parent).copied())
        {
            covered.insert(id, owner);
            continue;
        }
        let Some((ax, ay)) = scene.absolute_offset(id) else {
            continue;
        };
        let clip = scene.clipping_rect(id).unwrap_or(layer.rect);
        let own_rect = Rect::new(ax, ay, clip.w, clip.h);
        let ancestor_clip = layer
            .parent
            .and_then(|parent| subtree_clips.get(&parent).copied().flatten());
        let subtree_clip = match ancestor_clip {
            Some(parent_clip) => intersect_layer_rects(parent_clip, own_rect),
            None => own_rect,
        };
        subtree_clips.insert(id, Some(subtree_clip));
        let ancestor_rel = Some((
            subtree_clip.x.saturating_sub(root_ax),
            subtree_clip.y.saturating_sub(root_ay),
            subtree_clip
                .x
                .saturating_sub(root_ax)
                .saturating_add(rect_i32(subtree_clip.w)),
            subtree_clip
                .y
                .saturating_sub(root_ay)
                .saturating_add(rect_i32(subtree_clip.h)),
        ));
        // The subtree root is rendered even when it is itself invisible: it is
        // drawn without a visibility check. Every other layer is skipped when
        // it is invisible or fully transparent.
        if id != root && !(layer.visible && layer.opacity != 0.0) {
            continue;
        }
        let opacity = subtree_opacity(scene, id, root);
        let opa = (opacity * 255.0).round().clamp(0.0, 255.0) as u8;
        if opa == 0 && id != root {
            continue;
        }
        let Some(source) = subtree_source(scene, layer, root) else {
            continue;
        };
        if let SubtreeSource::Cache(cache) = &source {
            covered.insert(id, *cache);
        }
        let Some((bmp_w, bmp_h)) = source.dims(scene) else {
            continue;
        };
        if bmp_w == 0 || bmp_h == 0 {
            continue;
        }
        let rel_x = ax.saturating_sub(root_ax);
        let rel_y = ay.saturating_sub(root_ay);
        // The cache covers the layer rect; a drawn image is placed by the
        // layer's image transform, defaulting to the bitmap's own size. The
        // cache is handed to the parent as the whole layer rect, so the layer
        // `ClipRect` does not clip it.
        let (image, clip) = match &source {
            SubtreeSource::Cache(_) => ((0, 0, bmp_w, bmp_h), None),
            SubtreeSource::Bitmap(_) | SubtreeSource::Derived(_) => (
                (
                    layer.image_left,
                    layer.image_top,
                    if layer.image_width > 0 {
                        layer.image_width
                    } else {
                        bmp_w
                    },
                    if layer.image_height > 0 {
                        layer.image_height
                    } else {
                        bmp_h
                    },
                ),
                layer.clip,
            ),
        };
        let Some((src, dest)) = subtree_placement(
            layer,
            SubtreePlacement {
                offset: (rel_x, rel_y),
                image,
                bmp: (bmp_w, bmp_h),
                clip,
                ancestor: ancestor_rel,
            },
            (w, h),
        ) else {
            continue;
        };
        let mode = blend_operation_mode(layer.blend);
        // The copy method reads the source as an opaque image on every face
        // but the opaque one, so the source's alpha becomes the
        // destination's.
        let treat_as_opaque = mode == 1 && dst_alpha != DestAlpha::Opaque;
        // The content's base and the coverage planes are drawn as they are;
        // every other image is composited with the layer's blend.
        let kind = if id == root || matches!(&source, SubtreeSource::Derived(_)) {
            SubtreeKind::Plain
        } else {
            SubtreeKind::Image
        };
        draws.push(SubtreeDraw {
            source,
            dx: dest.0,
            dy: dest.1,
            dw: dest.2 - dest.0,
            dh: dest.3 - dest.1,
            src,
            mode,
            opa,
            hold_alpha: layer.hold_alpha,
            kind,
            dst_alpha,
            treat_as_opaque,
            blend: layer.blend,
        });
    }
    draws
}

/// Composite one resolved draw into the cache. The source is borrowed for the
/// draw only; the cache stays zero wherever no draw reaches.
///
/// Only the part of the draw that lands inside `region` is written: the rest
/// of the content is current, and a draw that would change it is a change the
/// region does not name.
///
/// A layer's image is composited with the method its type names and the
/// destination's face selects: the alpha blend on the alpha face takes the
/// destination's alpha into the mix through the opacity-on-opacity table and
/// rewrites it, so a colour lands one level below the source's. The content's
/// base and the coverage planes are drawn over the destination as they are.
fn composite_subtree_draw(
    target: &mut BitmapState,
    draw: &SubtreeDraw,
    src: &BitmapState,
    region: Rect,
) {
    // The content's base and the coverage planes are drawn over the
    // destination as they are; every other image is composited with the
    // method its type names and the destination's face selects.
    let plain = draw.kind == SubtreeKind::Plain;
    if draw.dw == src.width as i32 && draw.dh == src.height as i32 {
        // The draw lands one source pixel per destination pixel, so the part
        // inside the region is the same part of the source: the destination
        // and the source are clipped together.
        let destination = (
            draw.dx,
            draw.dy,
            draw.dx.saturating_add(draw.dw),
            draw.dy.saturating_add(draw.dh),
        );
        let clip = (region.x, region.y, region.right(), region.bottom());
        let Some(inside) = intersect_rect(destination, clip) else {
            return;
        };
        let offset_x = inside.0 - destination.0;
        let offset_y = inside.1 - destination.1;
        // The source reads the part of the image the clipped destination
        // covers: the far edge moves with the clip, not only the origin. A
        // source that kept its width would write the whole image over the
        // content outside the region, and the blend would take the
        // destination's alpha there instead of the backdrop's.
        let source = BlitSource {
            bitmap: src,
            rect: (
                draw.src.0 + offset_x,
                draw.src.1 + offset_y,
                draw.src.0 + (inside.2 - destination.0),
                draw.src.1 + (inside.3 - destination.1),
            ),
        };
        match draw.mode {
            0 => {}
            1 if draw.opa == 255 && !draw.treat_as_opaque && !draw.hold_alpha => {
                blit_copy_clipped(
                    target,
                    draw.dx + offset_x,
                    draw.dy + offset_y,
                    src,
                    source.rect,
                    inside,
                );
            }
            1 | 2 if plain => {
                blit_over(
                    target,
                    draw.dx + offset_x,
                    draw.dy + offset_y,
                    source,
                    inside,
                    BlitOptions {
                        mode: 0,
                        opa: draw.opa,
                        treat_as_opaque: false,
                        hold_alpha: draw.hold_alpha,
                        source_over: false,
                    },
                );
            }
            mode => {
                operate_rect_on(
                    draw.dst_alpha,
                    target,
                    draw.dx + offset_x,
                    draw.dy + offset_y,
                    source,
                    BlitOptions {
                        mode,
                        opa: draw.opa,
                        treat_as_opaque: draw.treat_as_opaque,
                        hold_alpha: draw.hold_alpha,
                        source_over: false,
                    },
                );
            }
        }
    } else {
        // The draw is scaled: the resampler reads the source through the
        // mapping of the whole destination, so a clipped destination would
        // sample the source at a different place. The whole draw is written
        // instead, with the source's current pixels.
        stretch_blit_on(
            draw.dst_alpha,
            target,
            (
                draw.dx,
                draw.dy,
                draw.dx.saturating_add(draw.dw),
                draw.dy.saturating_add(draw.dh),
            ),
            BlitSource {
                bitmap: src,
                rect: draw.src,
            },
            1, // stFastLinear
            BlitOptions {
                mode: draw.mode,
                opa: draw.opa,
                treat_as_opaque: draw.treat_as_opaque,
                hold_alpha: draw.hold_alpha,
                // The base and the coverage planes are drawn over the
                // destination as they are.
                source_over: plain && draw.mode == 2,
            },
        );
    }
}

/// The shape of a subtree's composite: the layer's own image, the size of the
/// content, whether the subtree needs no composite at all, whether the
/// layer's face is opaque and the window the tree belongs to.
///
/// The trivial subtree is the one that needs no composite: no visible child,
/// the image at the origin, and the image as large as the layer's rectangle.
/// Its content is the layer's own image, which is read as a source and never
/// written.
struct SubtreeShape {
    /// The layer's own image.
    bitmap: Option<u32>,
    /// The content's width in pixels.
    width: u32,
    /// The content's height in pixels.
    height: u32,
    /// Whether the subtree needs no composite.
    trivial: bool,
    /// Whether the layer's face is opaque.
    opaque: bool,
    /// The window the tree belongs to.
    window: u32,
}

/// The shape of `root`'s subtree's composite.
fn subtree_shape(scene: &Scene, root: u32) -> Option<SubtreeShape> {
    let layer = scene.layer(root)?;
    let clip = scene.clipping_rect(root).unwrap_or(layer.rect);
    let width = clip.w.max(1);
    let height = clip.h.max(1);
    let main_image_matches_rect = layer
        .bitmap
        .and_then(|id| scene.bitmap(id))
        .is_some_and(|bitmap| bitmap.width == layer.rect.w && bitmap.height == layer.rect.h);
    let trivial = !has_visible_child(scene, layer)
        && layer.image_left == 0
        && layer.image_top == 0
        && main_image_matches_rect;
    Some(SubtreeShape {
        bitmap: layer.bitmap,
        width,
        height,
        trivial,
        opaque: layer.blend == BlendMode::Replace,
        window: layer.window,
    })
}

/// The bitmap a layer's subtree composites into.
///
/// The trivial subtree's content is the layer's own image: nothing is
/// composited, and the image is the content. Every other subtree composites
/// into the layer's content bitmap, which is allocated when it is not there
/// yet.
///
/// The content's identity is settled without touching a pixel: the device
/// path needs the bitmap the composite writes into, and it draws the tree on
/// the device rather than on the CPU.
pub fn subtree_content_id(scene: &mut Scene, root: u32) -> Option<u32> {
    let shape = subtree_shape(scene, root)?;
    if shape.trivial {
        // The trivial path hands the main image over, so any content
        // composited for an earlier, non-trivial frame is stale.
        release_subtree_caches(scene, root);
        return shape.bitmap;
    }
    let (content, _) = ensure_layer_content(scene, root, shape.width, shape.height)?;
    Some(content)
}

/// Render `root`'s own image and the visible layers of its subtree into the
/// layer's composited content. Returns the bitmap to use as the layer's
/// rendered content:
///
/// * the layer's main image when the subtree is trivial: no visible direct
///   child, the image at the origin, and the image size equal to the layer
///   rect;
/// * otherwise the composited content bitmap.
///
/// The content is rebuilt where it is no longer current and left alone
/// everywhere else: the layer's region names the part of the content that
/// has to be reconstructed, and a region that is empty leaves the content
/// untouched.
///
/// A layer with no main image is not a special case: the fill is transparent
/// wherever no child drew, which the transparent clear reproduces — unless the
/// layer is an opaque one, whose content starts from the opaque backdrop. A
/// descendant whose own subtree cache is current is composited through that
/// cache bitmap, and its descendants are covered by it; otherwise the
/// descendant contributes its live image. Returns `None` for an unknown layer
/// or a content bitmap that cannot be allocated.
///
/// The content is a plain `BitmapState` in the scene: there is no hidden
/// registry, and the caller owns its lifetime through
/// [`Scene::inc_cache_enabled_count`] / [`Scene::dec_cache_enabled_count`].
pub fn render_layer_subtree(scene: &mut Scene, root: u32) -> Option<u32> {
    render_layer_subtree_at(scene, root, 0)
}

/// The composite of `root`'s subtree, with the depth of the walk.
///
/// The depth bounds the completion of the descendants' caches: a malformed
/// parent cycle must not make the walk recurse for ever.
fn render_layer_subtree_at(scene: &mut Scene, root: u32, depth: usize) -> Option<u32> {
    let shape = subtree_shape(scene, root)?;
    let (bitmap, w, h, trivial, opaque, window) = (
        shape.bitmap,
        shape.width,
        shape.height,
        shape.trivial,
        shape.opaque,
        shape.window,
    );
    if trivial {
        // The trivial path returns the main image, so any content composited
        // for an earlier, non-trivial frame is stale.
        release_subtree_caches(scene, root);
        return bitmap;
    }
    let (content, fresh) = ensure_layer_content(scene, root, w, h)?;
    let content_bitmap = scene.bitmap(content)?;
    if !pixels_usable(content_bitmap, "renderLayerSubtree") {
        return None;
    }
    // A new content is empty, so the whole area is what has to be drawn.
    let region = if fresh {
        Some(Rect::new(0, 0, w, h))
    } else {
        subtree_content_region(scene, root, w, h)
    };
    let Some(region) = region else {
        // The content is current: the region is empty and the cached bitmap
        // is left untouched. Nothing is drawn, so the window's paint order is
        // not read: the transition's tick asks for the same endpoints every
        // frame, and a frame that changes nothing must cost nothing.
        let _ = scene.take_layer_content_region(root);
        return Some(content);
    };
    // The window's paint order, read once: the composite and the region walk
    // share it instead of rebuilding it for every layer.
    let order = scene.window_layer_order(window);
    // The descendants whose caches are stale are completed first: a parent
    // asks the child for its cache, and the child rebuilds the stale part of
    // it and hands it over. A stale cache is never drawn live.
    complete_stale_caches(scene, &order, root, depth);
    let draws = collect_subtree_draws(scene, &order, root, w, h);
    // The area the composite writes: the layer's region, widened over the
    // draws that are written whole. A scaled draw is written whole — the
    // resampler reads the source through the mapping of the whole
    // destination — so the area it reaches has to be cleared and redrawn with
    // it; a draw clipped to the region would leave the old content under it.
    let area = composite_area(scene, &draws, region);
    // The content starts from the layer's backdrop: an opaque layer's
    // content is opaque, every other type's is transparent. The backdrop
    // is what an opaque layer's children are composited over, so the
    // colour mix holds an alpha of 255 there. Only the area is filled:
    // the rest of the content is current.
    let backdrop = if opaque { OPAQUE_BACKDROP } else { [0; 4] };
    {
        let target = scene.bitmap_mut_untracked(content)?;
        fill_region(target, area, backdrop);
    }
    for draw in &draws {
        match &draw.source {
            SubtreeSource::Cache(id) | SubtreeSource::Bitmap(id) => {
                let (target, source) = scene.bitmap_mut_with_source(content, *id)?;
                composite_subtree_draw(target, draw, source, area);
            }
            SubtreeSource::Derived(source) => {
                let target = scene.bitmap_mut_untracked(content)?;
                composite_subtree_draw(target, draw, source, area);
            }
        }
    }
    // The region is the record of what the content was missing, and the
    // content holds it now. It is the layer's own record: the descendants'
    // regions are settled by the descendants' own composites.
    let _ = scene.take_layer_content_region(root);
    Some(content)
}

/// The size of a layer's subtree's content, and whether the subtree needs no
/// composite at all.
///
/// The trivial subtree's content is the layer's own image: nothing is
/// composited, and the image is the content. The device composite asks this
/// before it draws anything, so a trivial subtree costs no surface and no
/// content bitmap.
pub fn subtree_composite_size(scene: &Scene, root: u32) -> Option<(u32, u32, bool)> {
    let shape = subtree_shape(scene, root)?;
    Some((shape.width, shape.height, shape.trivial))
}

/// The device composite of a layer's subtree: the subtree's picture drawn on
/// the device.
///
/// The CPU composite ([`render_layer_subtree`]) blends every draw of the
/// tree pixel by pixel on the CPU, and that per-pixel work is what the frame
/// tail pays when a transition asks for its two endpoints. This path draws
/// the same tree on the device and reads the result back into the layer's
/// content bitmap, so the per-pixel work happens in the backend's shaders.
///
/// The content bitmap keeps holding the picture — the read-back is brought
/// into the straight-alpha form the bitmap holds — so every reader of the
/// CPU content sees what the device drew, and the frame uploads the content
/// as it uploads any other bitmap.
///
/// The CPU composite stays the exact path: it is the fallback for every tree
/// this path refuses to draw, and the two pictures differ by the backend's
/// blend arithmetic, the same tolerance the pose's device path has.
///
/// `target` is the surface the tree is drawn into, and it must be the size
/// of the content. `texture` resolves a bitmap id to the texture the device
/// samples it from; a bitmap without a texture is a tree this path cannot
/// draw.
///
/// # Errors
///
/// Returns [`RenderError::Unsupported`] when the tree holds a draw this path
/// cannot reproduce on the device — a coverage plane, an opaque or
/// additive-alpha face, a scaled image — and the backend's own errors
/// otherwise. A refused tree is not a failure: the caller falls back to the
/// CPU composite.
pub fn composite_subtree_on_device<F>(
    scene: &mut Scene,
    root: u32,
    pipeline: &RenderPipeline,
    state: &mut RenderState,
    target: &RenderTarget,
    texture: &mut F,
) -> Result<Option<u32>, RenderError>
where
    F: FnMut(u32) -> Option<Texture>,
{
    let shape = match subtree_shape(scene, root) {
        Some(shape) => shape,
        None => return Ok(None),
    };
    let (bitmap, w, h, trivial, opaque, window) = (
        shape.bitmap,
        shape.width,
        shape.height,
        shape.trivial,
        shape.opaque,
        shape.window,
    );
    if trivial {
        // The trivial path hands the main image over, so any content
        // composited for an earlier frame is stale.
        release_subtree_caches(scene, root);
        return Ok(bitmap);
    }
    let Some((content, fresh)) = ensure_layer_content(scene, root, w, h) else {
        return Ok(None);
    };
    let Some(content_bitmap) = scene.bitmap(content) else {
        return Ok(None);
    };
    if !pixels_usable(content_bitmap, "compositeSubtreeOnDevice") {
        return Ok(None);
    }
    let region = if fresh {
        Some(Rect::new(0, 0, w, h))
    } else {
        subtree_content_region(scene, root, w, h)
    };
    let Some(region) = region else {
        // The content is current: the region is empty and the content is
        // left untouched, exactly as the CPU composite leaves it.
        let _ = scene.take_layer_content_region(root);
        return Ok(Some(content));
    };
    if target.width() != w || target.height() != h {
        return Err(RenderError::InvalidArgument {
            message: format!(
                "the device composite's surface is {}x{} and the content is {w}x{h}",
                target.width(),
                target.height()
            ),
        });
    }
    // The window's paint order, read once: the composite and the region walk
    // share it instead of rebuilding it for every layer.
    let order = scene.window_layer_order(window);
    // The descendants whose caches are stale are completed first, exactly as
    // the CPU composite does it: a stale cache is never drawn live.
    complete_stale_caches(scene, &order, root, 0);
    let draws = collect_subtree_draws(scene, &order, root, w, h);
    let mut tree = subtree_render_tree(scene, &draws, opaque, texture)?;
    // The device draws the region alone: the surface keeps the content it
    // holds outside it, and the tree is confined to the region. The region
    // is the unit of reconstruction, so a change that names a rectangle
    // costs that rectangle and not the plane.
    let region_pixels = PixelRegion::new(
        region.x.max(0) as u32,
        region.y.max(0) as u32,
        region.w,
        region.h,
    );
    tree.coverage = Some(region_pixels);
    render_to_target(pipeline, state, target, &tree)?;
    // The read-back: the surface holds the pixels the device drew in the
    // premultiplied space the pipeline composites in, and the content holds
    // straight-alpha pixels. The read-back covers the region alone: the
    // surface's other pixels are the content the previous composite wrote.
    let Some(bytes) = (region_pixels.width as usize)
        .checked_mul(region_pixels.height as usize)
        .and_then(|area| area.checked_mul(4))
    else {
        return Err(RenderError::InvalidArgument {
            message: "the region's size overflows the address space".to_owned(),
        });
    };
    let mut pixels = vec![0u8; bytes];
    read_render_target(pipeline, state, target, region_pixels, &mut pixels)?;
    unpremultiply_rgba8(&mut pixels);
    {
        let Some(content_bitmap) = scene.bitmap_mut_untracked(content) else {
            return Ok(None);
        };
        if !write_region(content_bitmap, region_pixels, &pixels) {
            return Err(RenderError::InvalidArgument {
                message: "the region does not fit the content".to_owned(),
            });
        }
        // The region is what changed, so the upload sends the region alone.
        content_bitmap.mark_dirty_rect(region_pixels);
    }
    // The region is the record of what the content was missing, and the
    // content holds it now.
    let _ = scene.take_layer_content_region(root);
    Ok(Some(content))
}

/// Writes a region's tightly packed pixels into a bitmap at the region's
/// origin.
///
/// The bitmap keeps the pixels outside the region: the region is what the
/// composite reconstructed, and the rest of the content is current.
///
/// `false` when the region does not fit the bitmap or the pixels are not
/// the region's own.
fn write_region(bitmap: &mut BitmapState, region: PixelRegion, pixels: &[u8]) -> bool {
    let width = bitmap.width as usize;
    let height = bitmap.height as usize;
    let x = region.x as usize;
    let y = region.y as usize;
    let row_bytes = (region.width as usize).saturating_mul(4);
    let rows = region.height as usize;
    if x.saturating_add(region.width as usize) > width
        || y.saturating_add(rows) > height
        || pixels.len() != row_bytes.saturating_mul(rows)
    {
        return false;
    }
    for row in 0..rows {
        let source = row * row_bytes;
        let target = (y + row) * width * 4 + x * 4;
        bitmap.rgba[target..target + row_bytes]
            .copy_from_slice(&pixels[source..source + row_bytes]);
    }
    true
}

/// The render tree of a subtree's draws.
///
/// Every draw of the CPU composite becomes one node: the source is the
/// texture of the bitmap the draw reads, the destination and the source
/// region are the ones the composite resolved, and the node carries the
/// layer's own blend and opacity. The tree is therefore the picture the
/// layer would draw live.
///
/// The draws the device cannot reproduce are refused rather than
/// approximated: a coverage plane has no bitmap to sample, a scaled image
/// would be sampled with the backend's own sampler where the CPU composite
/// resamples it, and the opaque and additive-alpha faces store their alpha
/// differently than the device's straight-alpha surface. A copy that takes
/// the source's alpha is not one of them: it is the copy of a source read as
/// an opaque image, which is an existing blend with that fact on the node.
fn subtree_render_tree<F>(
    scene: &Scene,
    draws: &[SubtreeDraw],
    opaque: bool,
    texture: &mut F,
) -> Result<RenderScene, RenderError>
where
    F: FnMut(u32) -> Option<Texture>,
{
    let mut out = RenderScene::with_root_node();
    // The content starts from the layer's backdrop: an opaque layer's
    // content is opaque, every other type's is transparent.
    out.background = Some(if opaque {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        [0.0, 0.0, 0.0, 0.0]
    });
    let mut z: i32 = 0;
    for draw in draws.iter() {
        if draw.dst_alpha != DestAlpha::Straight {
            return Err(device_unsupported(
                "a layer whose face stores its alpha differently",
            ));
        }
        let id = match &draw.source {
            SubtreeSource::Cache(id) | SubtreeSource::Bitmap(id) => *id,
            SubtreeSource::Derived(_) => {
                return Err(device_unsupported("a coverage plane"));
            }
        };
        let Some((source_width, source_height)) = draw.source.dims(scene) else {
            return Err(device_unsupported("a source without pixels"));
        };
        if source_width == 0 || source_height == 0 {
            continue;
        }
        let source = (
            draw.src.0,
            draw.src.1,
            draw.src.2.saturating_sub(draw.src.0),
            draw.src.3.saturating_sub(draw.src.1),
        );
        // The device samples the source with the backend's own sampler, so a
        // draw whose source region is not the size of its destination is a
        // draw the device would place differently than the CPU composite
        // rescales it.
        if source.2 != draw.dw || source.3 != draw.dh {
            return Err(device_unsupported("a scaled image"));
        }
        let Some(sampled) = texture(id) else {
            return Err(device_unsupported("a source without a texture"));
        };
        let opacity = f32::from(draw.opa) / 255.0;
        // The content's base and the coverage planes are drawn over the
        // destination as they are; every other image is composited with the
        // layer's blend. The device draws the base the same way.
        let blend = match draw.kind {
            SubtreeKind::Plain => BlendMode::SourceOver,
            SubtreeKind::Image => draw.blend,
        };
        // The copy of an opaque source reads the source as an opaque image:
        // the source's alpha is not read and the layer's opacity is the
        // coverage. At full opacity the copy replaces the destination — the
        // source's colour and an opaque alpha — and below it the copy blends
        // by the opacity, which the plain replace degrades to. The held
        // spelling of the copy is its full-opacity one: below full opacity the
        // blend writes the alpha it leaves, so the destination's alpha is not
        // held.
        let opaque_source = draw.kind == SubtreeKind::Image && draw.treat_as_opaque;
        let hold_alpha = draw.hold_alpha && !(opaque_source && draw.opa != 255);
        // The held draws write the source's colour as it stands and leave the
        // destination's alpha in place. The surface the device composites into
        // holds premultiplied pixels, so a colour written as it stands is
        // divided by the alpha that was kept when the region is read back, and
        // the result comes out brightened. The CPU composite holds the alpha
        // in the space the content is stored in, so it draws these; the device
        // takes them once the keep-alpha slot scales the source by the
        // destination's alpha.
        if hold_alpha {
            return Err(device_unsupported(
                "a draw that holds the destination's alpha",
            ));
        }
        // The placement clamps the source rectangle to the bitmap, so its
        // origin and its extent are inside it.
        let Ok(source_x) = u32::try_from(source.0) else {
            return Err(device_unsupported("a source rectangle outside the bitmap"));
        };
        let Ok(source_y) = u32::try_from(source.1) else {
            return Err(device_unsupported("a source rectangle outside the bitmap"));
        };
        let Ok(source_width) = u32::try_from(source.2) else {
            return Err(device_unsupported("a source rectangle outside the bitmap"));
        };
        let Ok(source_height) = u32::try_from(source.3) else {
            return Err(device_unsupported("a source rectangle outside the bitmap"));
        };
        let node = RenderNode {
            parent: Some(out.root),
            content: RenderContent::Texture(sampled),
            dst: RectF::new(
                draw.dx as f32,
                draw.dy as f32,
                draw.dw as f32,
                draw.dh as f32,
            ),
            src: PixelRegion::new(source_x, source_y, source_width, source_height),
            opacity,
            visible: true,
            z,
            blend: crate::projection::resolve_blend(blend, opacity),
            hold_alpha,
            opaque_source,
            ..RenderNode::default()
        };
        let node = out.push(node);
        if let Some(root) = out.node_mut(out.root) {
            root.children.push(node);
        }
        z = z.saturating_add(1);
    }
    Ok(out)
}

/// The error a tree the device path cannot draw reports.
///
/// The tree is not broken: the CPU composite draws it, and the caller falls
/// back to it. The error names the draw the device cannot reproduce, so the
/// fallback is a decision the caller makes and not a silent degradation.
fn device_unsupported(what: &str) -> RenderError {
    RenderError::Unsupported {
        message: format!("the device composite cannot draw {what}"),
    }
}

/// The area a composite writes: the layer's region, widened over the draws
/// that are written whole.
///
/// A one-to-one draw is clipped to the area, so it writes nothing outside
/// it. A scaled draw is written whole — the resampler reads the source
/// through the mapping of the whole destination, and a clipped destination
/// would sample the source at a different place — so the area it reaches has
/// to be in the area, cleared and redrawn with it.
fn composite_area(scene: &Scene, draws: &[SubtreeDraw], region: Rect) -> Rect {
    let mut area = region;
    for draw in draws {
        let (width, height) = match &draw.source {
            SubtreeSource::Cache(id) | SubtreeSource::Bitmap(id) => scene
                .bitmap(*id)
                .map_or((0, 0), |bitmap| (bitmap.width, bitmap.height)),
            SubtreeSource::Derived(source) => (source.width, source.height),
        };
        if draw.dw == width as i32 && draw.dh == height as i32 {
            continue;
        }
        let destination = Rect::new(
            draw.dx,
            draw.dy,
            draw.dw.max(0) as u32,
            draw.dh.max(0) as u32,
        );
        area = area.union(&destination);
    }
    area
}

/// Complete the descendants whose caches are stale.
///
/// A parent never draws a child live: it asks the child for its cache, and
/// the child rebuilds the stale part of it before handing it over. The
/// completion is the descendant's own composite, so the descendant's region
/// is settled by it and the parent samples the rebuilt cache.
fn complete_stale_caches(scene: &mut Scene, order: &[u32], root: u32, depth: usize) {
    if depth >= scene.layers.len() {
        return;
    }
    for &id in order {
        if id == root || !is_descendant(scene, id, root) {
            continue;
        }
        let Some(layer) = scene.layer(id) else {
            continue;
        };
        // Only a layer that keeps a cache of its own can be completed.
        if layer.cache_enabled_count == 0 || layer.cache_content != layer.cache_bitmap {
            continue;
        }
        if layer.content_region.is_none() {
            continue;
        }
        let _ = render_layer_subtree_at(scene, id, depth + 1);
    }
}

/// Fill a rectangle of the bitmap with a colour.
///
/// The rectangle is clipped to the bitmap, so a region that reaches outside
/// it writes only the part that is inside.
fn fill_region(bitmap: &mut BitmapState, region: Rect, color: [u8; 4]) {
    let width = bitmap.width as i32;
    let height = bitmap.height as i32;
    let left = region.x.max(0);
    let top = region.y.max(0);
    let right = region.right().min(width);
    let bottom = region.bottom().min(height);
    if right <= left || bottom <= top {
        return;
    }
    let (Ok(left), Ok(top), Ok(right), Ok(bottom)) = (
        u32::try_from(left),
        u32::try_from(top),
        u32::try_from(right),
        u32::try_from(bottom),
    ) else {
        return;
    };
    let pitch = (bitmap.width as usize).saturating_mul(4);
    let row_bytes = ((right - left) as usize).saturating_mul(4);
    for y in top..bottom {
        let start = (y as usize)
            .saturating_mul(pitch)
            .saturating_add((left as usize) * 4);
        let Some(row) = bitmap.rgba.get_mut(start..start.saturating_add(row_bytes)) else {
            continue;
        };
        for pixel in row.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&color);
        }
    }
    // The upload needs the rectangle the fill wrote and not the whole
    // bitmap.
    bitmap.mark_dirty_rect(PixelRegion::new(left, top, right - left, bottom - top));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source bitmap whose texels carry their own coordinates, with one
    /// half-transparent texel.
    fn source_texture(width: u32, height: u32) -> BitmapState {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let alpha = if x == 1 && y == 1 { 128 } else { 255 };
                rgba.extend_from_slice(&[
                    (x * 37 % 251) as u8,
                    (y * 53 % 241) as u8,
                    ((x + y) * 29 % 239) as u8,
                    alpha,
                ]);
            }
        }
        BitmapState::new(width, height, rgba)
    }

    #[cfg(feature = "simd-experiment")]
    #[test]
    fn source_over_runs_copy_opaque_skip_transparent_and_blend_partial() {
        let src = [
            10, 20, 30, 255, // opaque
            40, 50, 60, 0, // transparent
            70, 80, 90, 128, // partial
        ];
        let original = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut actual = original;
        source_over_runs(&src, &mut actual, 255);
        assert_eq!(&actual[0..4], &[10, 20, 30, 255]);
        assert_eq!(&actual[4..8], &original[4..8]);
        let mut expected = original;
        blend_pixel_at(
            (&mut expected[8..12]).try_into().expect("one pixel"),
            [70, 80, 90, 128],
            255,
            255,
        );
        assert_eq!(&actual[8..12], &expected[8..12]);
    }

    /// A full-plane copy maps every destination pixel to one source pixel,
    /// including the clipped rectangle and the offset placement
    /// (`reference/cpp/core/visual/LayerIntf.cpp:8796-8831`).
    #[test]
    fn copy_rect_copies_the_clipped_rectangle_from_the_mapped_source() {
        let src = source_texture(40, 40);
        let mut dst = BitmapState::new(64, 64, vec![9u8; 64 * 64 * 4]);
        let clip = (5, 6, 43, 31);
        blit_plane(
            &mut dst,
            5,
            6,
            &src,
            (2, 3, 40, 33),
            clip,
            COPY_MAIN | COPY_MASK,
        );
        for y in clip.1..clip.3 {
            for x in clip.0..clip.2 {
                let sx = 2 + (x - 5);
                let sy = 3 + (y - 6);
                let got = read_pixel(&dst, x, y);
                let expected = read_pixel(&src, sx, sy);
                assert_eq!(got, expected, "pixel ({x}, {y})");
            }
        }
        // Outside the clip the destination keeps its own pixels.
        assert_eq!(read_pixel(&dst, 4, 6), [9, 9, 9, 9]);
        assert_eq!(read_pixel(&dst, 5, 5), [9, 9, 9, 9]);
        assert_eq!(read_pixel(&dst, 43, 6), [9, 9, 9, 9]);
    }

    /// A source rectangle whose left edge is outside the source falls back to
    /// the per-pixel pass, which skips the pixels the source does not hold.
    ///
    /// The reference's copy clips the source and leaves the destination
    /// outside the clipped region untouched
    /// (`reference/cpp/core/visual/LayerIntf.cpp:8796-8831`).
    #[test]
    fn copy_rect_leaves_pixels_the_source_does_not_cover() {
        let src = source_texture(10, 10);
        let mut dst = BitmapState::new(20, 20, vec![7u8; 20 * 20 * 4]);
        blit_plane(
            &mut dst,
            0,
            0,
            &src,
            (-2, -2, 8, 8),
            (0, 0, 20, 20),
            COPY_MAIN | COPY_MASK,
        );
        // The destination pixels the source rectangle does not cover keep
        // their own value; the first covered destination pixel takes the
        // source's first pixel.
        assert_eq!(read_pixel(&dst, 0, 0), [7, 7, 7, 7]);
        assert_eq!(read_pixel(&dst, 2, 2), read_pixel(&src, 0, 0));
        assert_eq!(read_pixel(&dst, 7, 7), read_pixel(&src, 5, 5));
        assert_eq!(read_pixel(&dst, 10, 10), [7, 7, 7, 7]);
    }

    /// The generic (per-pixel) pass over the same mapping the scanline pass
    /// walks, so the two can be compared pixel for pixel.
    fn generic_pass(
        dst: &mut BitmapState,
        corners: [(f64, f64); 3],
        src: &BitmapState,
        mode: i64,
        opa: u8,
    ) {
        generic_pass_typed(dst, corners, src, mode, opa, 0);
    }

    /// [`generic_pass`] with an explicit resampler.
    fn generic_pass_typed(
        dst: &mut BitmapState,
        corners: [(f64, f64); 3],
        src: &BitmapState,
        mode: i64,
        opa: u8,
        stretch_type: i64,
    ) {
        let m = affine_forward(corners[0], corners[1], corners[2]);
        let det = m[1] * m[5] - m[2] * m[4];
        let inverse = [m[5] / det, -m[2] / det, -m[4] / det, m[1] / det];
        let src_rect = (0, 0, src.width as i32, src.height as i32);
        let Some(dest_rect) = intersect(dst, affine_dest_bbox(m)) else {
            return;
        };
        let kernel = match resolve_kernel_on(mode, opa, false, false, DestAlpha::Straight) {
            Blend::Kernel(kernel) => kernel,
            _ => return,
        };
        affine_blit_generic(
            dst,
            AffinePass {
                map: m,
                inverse,
                source: src,
                source_rect: src_rect,
                dest_rect,
                stretch_type,
                kernel,
                opa,
                source_over: false,
            },
        );
    }

    /// The nearest resampler's scanline pass and the generic per-pixel pass
    /// must sample the same texel, so the layer a script reads back is the
    /// same whichever pass ran.
    ///
    /// The motion player asks the reference resampler for `stNearest`
    /// (`reference/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:455-456`),
    /// and the reference's affine blitter walks the quad with 16.16
    /// fixed-point scanline steps
    /// (`reference/cpp/core/visual/LayerBitmapIntf.cpp:2884-2930`).
    #[test]
    fn the_nearest_scanline_pass_matches_the_generic_pass() {
        let src = source_texture(4, 4);
        // Integer, fractional, scaled and clipped axis-aligned placements.
        let placements: [[(f64, f64); 3]; 6] = [
            [(0.0, 0.0), (4.0, 0.0), (0.0, 4.0)],
            [(1.5, 2.25), (5.5, 2.25), (1.5, 6.25)],
            [(2.0, 2.0), (6.0, 2.0), (2.0, 6.0)],
            [(-2.0, -1.0), (2.0, -1.0), (-2.0, 3.0)],
            [(0.5, 0.5), (4.5, 0.5), (0.5, 4.5)],
            [(3.0, 3.0), (9.0, 3.0), (3.0, 9.0)],
        ];
        for (mode, opa) in [(2, 255), (2, 128), (1, 255)] {
            for corners in placements {
                let map = affine_forward(corners[0], corners[1], corners[2]);
                assert!(
                    affine_nearest_axis_aligned(map),
                    "the placement must take the scanline pass: {corners:?}"
                );
                let mut scanline = BitmapState::new(16, 16, vec![0u8; 16 * 16 * 4]);
                let mut generic = BitmapState::new(16, 16, vec![0u8; 16 * 16 * 4]);
                affine_blit(
                    &mut scanline,
                    AffineBlit {
                        corners,
                        stretch_type: 0,
                        clear: false,
                        clear_color: [0, 0, 0, 0],
                    },
                    BlitSource {
                        bitmap: &src,
                        rect: (0, 0, src.width as i32, src.height as i32),
                    },
                    BlitOptions {
                        mode,
                        opa,
                        treat_as_opaque: false,
                        hold_alpha: false,
                        source_over: false,
                    },
                );
                generic_pass(&mut generic, corners, &src, mode, opa);
                assert_eq!(
                    scanline.rgba, generic.rgba,
                    "the scanline pass must match the generic pass: {corners:?}"
                );
            }
        }
    }

    /// A pass over many rows is split into bands and run in parallel; the
    /// result must not depend on the split.
    ///
    /// The pass covers enough pixels to be split: a smaller one stays on the
    /// calling thread, because the threads it would spawn cost more than the
    /// pass saves.
    #[test]
    fn the_nearest_scanline_pass_splits_long_passes() {
        let src = source_texture(64, 64);
        let corners = [(0.0, 0.0), (1024.0, 0.0), (0.0, 1024.0)];
        let mut scanline = BitmapState::new(1024, 1024, vec![0u8; 1024 * 1024 * 4]);
        let mut generic = BitmapState::new(1024, 1024, vec![0u8; 1024 * 1024 * 4]);
        affine_blit(
            &mut scanline,
            AffineBlit {
                corners,
                stretch_type: 0,
                clear: false,
                clear_color: [0, 0, 0, 0],
            },
            BlitSource {
                bitmap: &src,
                rect: (0, 0, src.width as i32, src.height as i32),
            },
            BlitOptions {
                mode: 2,
                opa: 255,
                treat_as_opaque: false,
                hold_alpha: false,
                source_over: false,
            },
        );
        generic_pass(&mut generic, corners, &src, 2, 255);
        assert_eq!(scanline.rgba, generic.rgba);
        assert!(
            scanline
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] != 0)
        );
    }

    /// The separable bilinear pass and the generic per-pixel pass must sample
    /// the same texels for an axis-aligned quad.
    ///
    /// A character stand's per-frame redraw is an `affineCopy` of an
    /// axis-aligned quad with `stFastLinear | stRefNoClip`
    /// (`reference/cpp/core/visual/LayerIntf.cpp:9227-9251`,
    /// `reference/cpp/core/visual/LayerBitmapIntf.cpp:2773-2860`), so the
    /// separable pass must not change a single pixel that the generic pass
    /// would write.
    #[test]
    fn the_separable_bilinear_pass_matches_the_generic_pass() {
        let src = source_texture(9, 7);
        let placements: [[(f64, f64); 3]; 8] = [
            [(0.4, 0.0), (9.4, 0.0), (0.4, 7.0)],
            [(1.5, 2.25), (10.5, 2.25), (1.5, 9.25)],
            [(0.0, 0.0), (13.0, 0.0), (0.0, 10.0)],
            [(-2.0, -1.0), (7.0, -1.0), (-2.0, 6.0)],
            [(0.5, 0.5), (4.5, 0.5), (0.5, 4.5)],
            [(3.0, 3.0), (9.0, 3.0), (3.0, 9.0)],
            [(0.25, 0.75), (15.5, 0.75), (0.25, 12.25)],
            [(-1.75, 3.5), (2.25, 3.5), (-1.75, 7.5)],
        ];
        for corners in placements {
            let m = affine_forward(corners[0], corners[1], corners[2]);
            assert_eq!(m[2], 0.0, "the placement must be axis-aligned");
            assert_eq!(m[4], 0.0, "the placement must be axis-aligned");
            let mut fast = BitmapState::new(20, 20, vec![0u8; 20 * 20 * 4]);
            let mut generic = BitmapState::new(20, 20, vec![0u8; 20 * 20 * 4]);
            let mut public = BitmapState::new(20, 20, vec![0u8; 20 * 20 * 4]);
            let det = m[1] * m[5] - m[2] * m[4];
            let src_rect = (0, 0, src.width as i32, src.height as i32);
            let dest_rect = intersect(&fast, affine_dest_bbox(m)).expect("a destination");
            let pass = AffinePass {
                map: m,
                inverse: [m[5] / det, -m[2] / det, -m[4] / det, m[1] / det],
                source: &src,
                source_rect: src_rect,
                dest_rect,
                stretch_type: 1,
                kernel: ModeKernel::Copy,
                opa: 255,
                source_over: false,
            };
            let separable = AffineAxisAlignedBilinear::new(&pass)
                .expect("an axis-aligned bilinear map takes the separable pass");
            separable.run(&mut fast, &pass);
            generic_pass_typed(&mut generic, corners, &src, 1, 255, 1);
            assert_eq!(
                fast.rgba, generic.rgba,
                "the separable pass must match the generic pass: {corners:?}"
            );
            affine_blit(
                &mut public,
                AffineBlit {
                    corners,
                    stretch_type: 0x1_0001,
                    clear: false,
                    clear_color: [0, 0, 0, 0],
                },
                BlitSource {
                    bitmap: &src,
                    rect: src_rect,
                },
                BlitOptions {
                    mode: 1,
                    opa: 255,
                    treat_as_opaque: false,
                    hold_alpha: false,
                    source_over: false,
                },
            );
            assert_eq!(
                public.rgba, generic.rgba,
                "affineCopy must write the generic pixels: {corners:?}"
            );
        }
    }

    /// The separable pass writes the same pixels when its rows are handed to
    /// `run_band` in pieces.
    ///
    /// A large pass splits into row bands and runs them in parallel; the band
    /// bookkeeping must not shift a row or lose a column.  The split is driven
    /// directly because the thread threshold would make this test pay for a
    /// large generic pass in a debug build.
    #[test]
    fn the_separable_bilinear_pass_covers_every_row_band() {
        let src = source_texture(24, 18);
        let corners = [(1.25, 2.5), (33.25, 2.5), (1.25, 26.5)];
        let mut whole = BitmapState::new(40, 32, vec![0u8; 40 * 32 * 4]);
        let mut banded = BitmapState::new(40, 32, vec![0u8; 40 * 32 * 4]);
        let mut generic = BitmapState::new(40, 32, vec![0u8; 40 * 32 * 4]);
        let m = affine_forward(corners[0], corners[1], corners[2]);
        let det = m[1] * m[5] - m[2] * m[4];
        let src_rect = (0, 0, src.width as i32, src.height as i32);
        let dest_rect = intersect(&whole, affine_dest_bbox(m)).expect("a destination");
        let pass = AffinePass {
            map: m,
            inverse: [m[5] / det, -m[2] / det, -m[4] / det, m[1] / det],
            source: &src,
            source_rect: src_rect,
            dest_rect,
            stretch_type: 1,
            kernel: ModeKernel::Copy,
            opa: 255,
            source_over: false,
        };
        let plan = AffineAxisAlignedBilinear::new(&pass).expect("a separable pass");
        plan.run(&mut whole, &pass);
        let row_bytes = 40 * 4;
        let top_start = dest_rect.1 as usize * row_bytes;
        let split = (dest_rect.1 + 12) as usize * row_bytes;
        let end = dest_rect.3 as usize * row_bytes;
        plan.run_band(
            &mut banded.rgba[top_start..split],
            dest_rect.1,
            row_bytes,
            &src,
        );
        plan.run_band(
            &mut banded.rgba[split..end],
            dest_rect.1 + 12,
            row_bytes,
            &src,
        );
        assert_eq!(
            whole.rgba, banded.rgba,
            "the rows must not depend on the band split"
        );
        generic_pass_typed(&mut generic, corners, &src, 1, 255, 1);
        assert_eq!(whole.rgba, generic.rgba);
    }

    /// A one-to-one stretch takes the exact source texel: the stretch pass and
    /// the rect pass blend the same source pixel with the same kernel.
    #[test]
    fn a_one_to_one_stretch_matches_the_rect_pass() {
        let src = source_texture(8, 4);
        let full = (0, 0, 8, 4);
        let mut stretched = BitmapState::new(16, 16, vec![0u8; 16 * 16 * 4]);
        let mut blitted = BitmapState::new(16, 16, vec![0u8; 16 * 16 * 4]);
        let options = BlitOptions {
            mode: 2,
            opa: 255,
            treat_as_opaque: false,
            hold_alpha: false,
            source_over: false,
        };
        stretch_blit_mode(
            &mut stretched,
            (3, 4, 11, 8),
            BlitSource {
                bitmap: &src,
                rect: full,
            },
            1,
            options,
        );
        operate_rect(
            &mut blitted,
            3,
            4,
            BlitSource {
                bitmap: &src,
                rect: full,
            },
            options,
        );
        assert_eq!(stretched.rgba, blitted.rgba);
    }

    /// A one-to-one integer copy is recognised as a copy, including the
    /// pixel-centre half-pixel origin. A fractional boundary and the
    /// blur-style resamplers stay on the generic sampler: their output is not
    /// the source texel.
    #[test]
    fn a_one_to_one_integer_affine_copy_is_recognised() {
        let src = source_texture(4, 4);
        let corners = [(2.0, 3.0), (6.0, 3.0), (2.0, 7.0)];
        let map = affine_forward(corners[0], corners[1], corners[2]);
        for kind in [0, 1, 2, 3, 6, 8, 13] {
            assert_eq!(
                affine_unit_copy(map, (0, 0, 4, 4), &src, kind, false),
                Some((2, 3)),
                "stretch kind {kind} is exact at integer centres"
            );
        }
        assert!(
            affine_unit_copy(map, (0, 0, 4, 4), &src, 16, false).is_none(),
            "a Gaussian kernel does not copy at an integer centre"
        );
        let half = affine_forward((-0.5, -0.5), (3.5, -0.5), (-0.5, 3.5));
        assert_eq!(
            affine_unit_copy(half, (0, 0, 4, 4), &src, 1, true),
            Some((0, 0)),
            "the affine half-pixel convention copies at its integer origin"
        );
        let noisy = affine_forward(
            (-0.499999999999864, -0.499999999999727),
            (3.500000000000136, -0.499999999999727),
            (-0.499999999999864, 3.500000000000273),
        );
        assert_eq!(
            affine_unit_copy(noisy, (0, 0, 4, 4), &src, 1, true),
            Some((0, 0)),
            "a floating-point half origin is still the pixel boundary"
        );
        let fractional = affine_forward((-0.25, -0.5), (3.75, -0.5), (-0.25, 3.5));
        assert!(
            affine_unit_copy(fractional, (0, 0, 4, 4), &src, 1, true).is_none(),
            "a fractional origin still resamples"
        );
    }

    // -----------------------------------------------------------------------
    // The row-based blend pass against the per-pixel loop it replaced
    //
    // The oracles below are the per-pixel loops the pass replaced, kept
    // verbatim: the pass has to write the very same bytes.
    // -----------------------------------------------------------------------

    /// The operation modes the engine maps (`blend_operation_mode`).
    const MODES: &[i64] = &[
        1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
        27, 28, 29,
    ];

    /// A bitmap whose pixels carry a pattern of every value, so a blend
    /// reads a different neighbour at every pixel.
    fn pattern_bitmap(width: u32, height: u32) -> BitmapState {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 37 % 251) as u8,
                    (y * 53 % 241) as u8,
                    ((x * 7 + y * 11) % 239) as u8,
                    ((x * 13 + y * 17) % 256) as u8,
                ]);
            }
        }
        BitmapState::new(width, height, rgba)
    }

    /// The per-pixel blend the row-based pass replaced: the kernel is
    /// resolved once, and every pixel is read and written through the
    /// bitmap's accessors.
    ///
    /// The arithmetic is the pre-change implementation, kept here as the
    /// oracle the row-based pass is proved against: the words, the tables
    /// and the results are the ones the reference's functors produce.
    fn apply_mode_kernel(kernel: ModeKernel, pixel: &mut [u8; 4], src: [u8; 4], opa: u8) {
        let destination = argb_word(*pixel);
        let source = argb_word(src);
        let opacity = opa;
        let opa = u32::from(opa);
        let result = match kernel {
            // The plain source-over works on the straight-alpha bytes, not on the
            // word, so it writes the pixel itself.
            ModeKernel::SourceOver => {
                blend_pixel_at(pixel, src, 255, opacity);
                return;
            }
            // The plain source-over with the destination's alpha held.
            ModeKernel::SourceOverHold => {
                let alpha = pixel[3];
                blend_pixel_at(pixel, src, 255, opacity);
                pixel[3] = alpha;
                return;
            }
            ModeKernel::Copy => source,
            ModeKernel::CopyColor => (destination & 0xff00_0000).wrapping_add(source & 0x00ff_ffff),
            ModeKernel::CopyOpaque => 0xff00_0000 | source,
            ModeKernel::ConstAlpha => const_alpha_blend(destination, source, opa),
            ModeKernel::ConstAlphaOnAlpha => {
                const_alpha_blend_on_alpha(destination, source, opa, blend_tables())
            }
            ModeKernel::ConstAlphaOnAddAlpha => {
                const_alpha_blend_on_add_alpha(destination, source, opa)
            }
            ModeKernel::Alpha => alpha_blend_keep_alpha(destination, source, opa),
            ModeKernel::AlphaOnAlpha => {
                alpha_blend_on_alpha(destination, source, opa, blend_tables())
            }
            ModeKernel::AlphaOnAddAlpha => alpha_blend_on_add_alpha(destination, source, opa),
            ModeKernel::AddAlpha => add_alpha(destination, source, opa),
            ModeKernel::AddAlphaOnAddAlpha => add_alpha_on_add_alpha(destination, source, opa),
            ModeKernel::Add => add(destination, source, opa),
            ModeKernel::Sub => sub(destination, source, opa),
            ModeKernel::Mul => {
                if opa == 255 {
                    mul(destination, source)
                } else {
                    mul_faded(destination, source, opa)
                }
            }
            ModeKernel::MulHoldAlpha => {
                let result = if opa == 255 {
                    mul(destination, source)
                } else {
                    mul_faded(destination, source, opa)
                };
                hold_alpha(result, destination)
            }
            ModeKernel::Dodge => {
                if opa == 255 {
                    hold_alpha(dodge(destination, source, blend_tables()), destination)
                } else {
                    hold_alpha(
                        dodge_faded(destination, source, opa, blend_tables()),
                        destination,
                    )
                }
            }
            ModeKernel::Darken => {
                if opa == 255 {
                    hold_alpha(darken(destination, source), destination)
                } else {
                    hold_alpha(darken_faded(destination, source, opa), destination)
                }
            }
            ModeKernel::Lighten => {
                if opa == 255 {
                    hold_alpha(lighten(destination, source), destination)
                } else {
                    hold_alpha(lighten_faded(destination, source, opa), destination)
                }
            }
            ModeKernel::Screen => {
                if opa == 255 {
                    hold_alpha(screen(destination, source), destination)
                } else {
                    hold_alpha(screen_faded(destination, source, opa), destination)
                }
            }
            // The Photoshop family keeps the destination's alpha and comes from
            // the render pipeline's shared table of per-channel functions.
            ModeKernel::PsNormal => PhotoshopBlend::NORMAL.blend_word(destination, source, opacity),
            ModeKernel::PsAdditive => {
                PhotoshopBlend::ADDITIVE.blend_word(destination, source, opacity)
            }
            ModeKernel::PsSubtractive => {
                PhotoshopBlend::SUBTRACTIVE.blend_word(destination, source, opacity)
            }
            ModeKernel::PsMultiplicative => {
                PhotoshopBlend::MULTIPLICATIVE.blend_word(destination, source, opacity)
            }
            ModeKernel::PsScreen => PhotoshopBlend::SCREEN.blend_word(destination, source, opacity),
            ModeKernel::PsOverlay => {
                PhotoshopBlend::OVERLAY.blend_word(destination, source, opacity)
            }
            ModeKernel::PsHardLight => {
                PhotoshopBlend::HARD_LIGHT.blend_word(destination, source, opacity)
            }
            ModeKernel::PsSoftLight => {
                PhotoshopBlend::SOFT_LIGHT.blend_word(destination, source, opacity)
            }
            ModeKernel::PsColorDodge => {
                PhotoshopBlend::COLOR_DODGE.blend_word(destination, source, opacity)
            }
            ModeKernel::PsColorDodge5 => {
                PhotoshopBlend::COLOR_DODGE5.blend_word(destination, source, opacity)
            }
            ModeKernel::PsColorBurn => {
                PhotoshopBlend::COLOR_BURN.blend_word(destination, source, opacity)
            }
            ModeKernel::PsLighten => {
                PhotoshopBlend::LIGHTEN.blend_word(destination, source, opacity)
            }
            ModeKernel::PsDarken => PhotoshopBlend::DARKEN.blend_word(destination, source, opacity),
            ModeKernel::PsDifference => {
                PhotoshopBlend::DIFFERENCE.blend_word(destination, source, opacity)
            }
            ModeKernel::PsDifference5 => {
                PhotoshopBlend::DIFFERENCE5.blend_word(destination, source, opacity)
            }
            ModeKernel::PsExclusion => {
                PhotoshopBlend::EXCLUSION.blend_word(destination, source, opacity)
            }
        };
        *pixel = word_pixel(result);
    }

    /// The per-pixel blend the row-based pass replaced: every pixel is read
    /// and written through the bitmap's accessors.
    fn blend_pixel_loop(
        dst: &mut BitmapState,
        x: i32,
        y: i32,
        src: [u8; 4],
        opa: u8,
        kernel: ModeKernel,
    ) {
        if x < 0 || y < 0 || x as u32 >= dst.width || y as u32 >= dst.height {
            return;
        }
        let mut pixel = read_pixel(dst, x, y);
        apply_mode_kernel(kernel, &mut pixel, src, opa);
        write_pixel(dst, x, y, pixel);
    }

    /// The per-pixel `operateRect` the row-based pass replaced.
    fn operate_rect_pixel_loop(
        dst_alpha: DestAlpha,
        dst: &mut BitmapState,
        dx: i32,
        dy: i32,
        source: BlitSource<'_>,
        options: BlitOptions,
    ) {
        let BlitSource {
            bitmap: src,
            rect: src_rect,
        } = source;
        let BlitOptions {
            mode,
            opa,
            hold_alpha,
            treat_as_opaque,
            source_over,
            ..
        } = options;
        let sw = src_rect.2.saturating_sub(src_rect.0);
        let sh = src_rect.3.saturating_sub(src_rect.1);
        if sw <= 0 || sh <= 0 {
            return;
        }
        if !pixels_usable(dst, "operateRect") || !pixels_usable(src, "operateRect") {
            return;
        }
        let kernel = if source_over {
            if hold_alpha {
                ModeKernel::SourceOverHold
            } else {
                ModeKernel::SourceOver
            }
        } else {
            match resolve_kernel_on(mode, opa, treat_as_opaque, hold_alpha, dst_alpha) {
                Blend::Kernel(kernel) => kernel,
                Blend::NoMethod => return,
                Blend::UnknownMode => return,
            }
        };
        let Some(dc) = intersect(dst, (dx, dy, dx.saturating_add(sw), dy.saturating_add(sh)))
        else {
            return;
        };
        for y in dc.1..dc.3 {
            for x in dc.0..dc.2 {
                let color = read_pixel(src, src_rect.0 + (x - dx), src_rect.1 + (y - dy));
                blend_pixel_loop(dst, x, y, color, opa, kernel);
            }
        }
    }

    /// The per-pixel `copyRect` the row-based pass replaced.
    fn blit_plane_pixel_loop(
        dst: &mut BitmapState,
        dx: i32,
        dy: i32,
        src: &BitmapState,
        src_rect: RectI,
        clip: RectI,
        plane: u8,
    ) {
        let sw = src_rect.2.saturating_sub(src_rect.0);
        let sh = src_rect.3.saturating_sub(src_rect.1);
        if sw <= 0 || sh <= 0 || src.width == 0 || src.height == 0 {
            return;
        }
        let Some(in_bounds) =
            intersect(dst, (dx, dy, dx.saturating_add(sw), dy.saturating_add(sh)))
        else {
            return;
        };
        let Some(dc) = intersect_rect(in_bounds, clip) else {
            return;
        };
        for y in dc.1..dc.3 {
            for x in dc.0..dc.2 {
                let sx = src_rect.0 + (x - dx);
                let sy = src_rect.1 + (y - dy);
                if sx < 0 || sy < 0 || sx as u32 >= src.width || sy as u32 >= src.height {
                    continue;
                }
                let s = read_pixel(src, sx, sy);
                if plane & (COPY_MAIN | COPY_MASK) == (COPY_MAIN | COPY_MASK) {
                    write_pixel(dst, x, y, s);
                    continue;
                }
                let mut d = read_pixel(dst, x, y);
                if plane & COPY_MAIN != 0 {
                    d[0..3].copy_from_slice(&s[0..3]);
                }
                if plane & COPY_MASK != 0 {
                    d[3] = s[3];
                }
                write_pixel(dst, x, y, d);
            }
        }
    }

    /// The per-pixel `stretchBlt` the row-based pass replaced.
    fn stretch_blit_plane_pixel_loop(
        dst: &mut BitmapState,
        dest: RectI,
        src: &BitmapState,
        src_rect: RectI,
        stretch_type: i64,
        plane: u8,
    ) {
        let Some(dc) = intersect(dst, dest) else {
            return;
        };
        for y in dc.1..dc.3 {
            for x in dc.0..dc.2 {
                let color = stretch_sample(src, src_rect, dest, x, y, stretch_type);
                if plane == (COPY_MAIN | COPY_MASK) {
                    write_pixel(dst, x, y, color);
                    continue;
                }
                let mut d = read_pixel(dst, x, y);
                if plane & COPY_MAIN != 0 {
                    d[0..3].copy_from_slice(&color[0..3]);
                }
                if plane & COPY_MASK != 0 {
                    d[3] = color[3];
                }
                write_pixel(dst, x, y, d);
            }
        }
    }

    /// The affine pass the row-based pass replaced: the clear and the
    /// per-pixel inverse map.
    ///
    /// The corners the test uses keep the pass on the generic path, so the
    /// oracle and the pass under test walk the same pixels.
    fn affine_blit_pixel_loop(
        dst_alpha: DestAlpha,
        dst: &mut BitmapState,
        affine: AffineBlit,
        source: BlitSource<'_>,
        options: BlitOptions,
        clip: RectI,
    ) {
        let AffineBlit {
            corners,
            stretch_type,
            clear,
            clear_color,
        } = affine;
        let [p0, p1, p2] = corners;
        let BlitSource {
            bitmap: src,
            rect: src_rect,
        } = source;
        let BlitOptions {
            mode,
            opa,
            treat_as_opaque,
            hold_alpha,
            source_over,
            ..
        } = options;
        let kernel = if source_over {
            ModeKernel::SourceOver
        } else {
            match resolve_kernel_on(mode, opa, treat_as_opaque, hold_alpha, dst_alpha) {
                Blend::Kernel(kernel) => kernel,
                _ => return,
            }
        };
        let m = affine_forward(p0, p1, p2);
        let det = m[1] * m[5] - m[2] * m[4];
        if det.abs() < 1e-12 {
            return;
        }
        let inv = [m[5] / det, -m[2] / det, -m[4] / det, m[1] / det];
        let Some(dc) = intersect(dst, affine_dest_bbox(m)) else {
            return;
        };
        let Some(dc) = intersect_rect(dc, clip) else {
            return;
        };
        if clear {
            for y in dc.1..dc.3 {
                for x in dc.0..dc.2 {
                    write_pixel(dst, x, y, clear_color);
                }
            }
        }
        let sw = (src_rect.2 - src_rect.0) as f64;
        let sh = (src_rect.3 - src_rect.1) as f64;
        let rect = (0, 0, dim_i32(src.width), dim_i32(src.height));
        let row_bytes = dst.width as usize * 4;
        for y in dc.1..dc.3 {
            let row_start = y as usize * row_bytes;
            let Some(row) = dst.rgba.get_mut(row_start..row_start + row_bytes) else {
                continue;
            };
            for x in dc.0..dc.2 {
                let px = x as f64 + 0.5 - m[0];
                let py = y as f64 + 0.5 - m[3];
                let u = inv[0] * px + inv[1] * py;
                let v = inv[2] * px + inv[3] * py;
                if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                    continue;
                }
                let fx = src_rect.0 as f32 + (u * sw) as f32 - 0.5;
                let fy = src_rect.1 as f32 + (v * sh) as f32 - 0.5;
                let color = sample_kind(src, rect, fx, fy, stretch_type);
                let offset = x as usize * 4;
                let mut destination = [
                    row[offset],
                    row[offset + 1],
                    row[offset + 2],
                    row[offset + 3],
                ];
                if source_over {
                    blend_pixel_at(&mut destination, color, 255, opa);
                } else {
                    match affine_blend(kernel) {
                        AffineBlend::Replace => {
                            destination = color;
                        }
                        AffineBlend::SourceOver => {
                            blend_pixel_at(&mut destination, color, 255, opa);
                        }
                        AffineBlend::Mode => {
                            apply_mode_kernel(kernel, &mut destination, color, opa);
                        }
                    }
                }
                row[offset..offset + 4].copy_from_slice(&destination);
            }
        }
    }

    /// The placements a pass is proved at: the source inside the
    /// destination, and the source hanging over each of its edges, so the
    /// pixels the source does not reach are exercised too.
    const PLACEMENTS: &[(i32, i32)] = &[(0, 0), (-1, -1), (4, 3), (-2, 1), (3, -1)];

    /// A bitmap whose pixels are all opaque.
    fn opaque_bitmap(width: u32, height: u32) -> BitmapState {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            rgba.extend_from_slice(&[17, 34, 51, 255]);
        }
        BitmapState::new(width, height, rgba)
    }

    /// A bitmap whose pixels are all transparent.
    fn transparent_bitmap(width: u32, height: u32) -> BitmapState {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            rgba.extend_from_slice(&[17, 34, 51, 0]);
        }
        BitmapState::new(width, height, rgba)
    }

    /// The block-wise form of the alpha blend writes the same bytes as the
    /// per-pixel loop.
    ///
    /// The block pass serves an opaque source (the weight table holds 255 for
    /// it at every destination alpha) and a transparent one (the blend leaves
    /// the destination alone where the destination's alpha is not zero), so
    /// the proof covers both, and a source that is neither, which the block
    /// pass leaves to the row loop.
    #[test]
    fn the_block_wise_alpha_blend_writes_the_same_pixels_as_the_per_pixel_loop() {
        let sources = [
            opaque_bitmap(8, 4),
            transparent_bitmap(8, 4),
            pattern_bitmap(8, 4),
        ];
        for dst_alpha in [DestAlpha::Straight, DestAlpha::Opaque] {
            for destination in [pattern_bitmap(8, 4), opaque_bitmap(8, 4)] {
                for source in &sources {
                    let options = BlitOptions {
                        mode: 2,
                        opa: 255,
                        treat_as_opaque: false,
                        hold_alpha: false,
                        source_over: false,
                    };
                    let source_rect = BlitSource {
                        bitmap: source,
                        rect: (0, 0, 8, 4),
                    };
                    let mut expected = destination.clone();
                    operate_rect_pixel_loop(dst_alpha, &mut expected, 0, 0, source_rect, options);
                    let mut actual = destination.clone();
                    operate_rect_on(dst_alpha, &mut actual, 0, 0, source_rect, options);
                    assert_eq!(
                        actual.rgba, expected.rgba,
                        "the block-wise alpha blend must write the same pixels"
                    );
                }
            }
        }
    }

    /// The row-based blend pass writes the very bytes the per-pixel loop
    /// wrote, for every operation mode, every destination face and every
    /// opacity.
    #[test]
    fn the_row_based_blend_pass_writes_the_same_pixels_as_the_per_pixel_loop() {
        let src = pattern_bitmap(4, 3);
        for mode in MODES {
            for dst_alpha in [DestAlpha::Straight, DestAlpha::Additive, DestAlpha::Opaque] {
                for opa in [0u8, 1, 128, 254, 255] {
                    for hold_alpha in [false, true] {
                        for treat_as_opaque in [false, true] {
                            for (dx, dy) in PLACEMENTS {
                                let options = BlitOptions {
                                    mode: *mode,
                                    opa,
                                    treat_as_opaque,
                                    hold_alpha,
                                    source_over: false,
                                };
                                let source = BlitSource {
                                    bitmap: &src,
                                    rect: (0, 0, 4, 3),
                                };
                                let mut expected = pattern_bitmap(6, 4);
                                operate_rect_pixel_loop(
                                    dst_alpha,
                                    &mut expected,
                                    *dx,
                                    *dy,
                                    source,
                                    options,
                                );
                                let mut actual = pattern_bitmap(6, 4);
                                operate_rect_on(dst_alpha, &mut actual, *dx, *dy, source, options);
                                assert_eq!(
                                    actual.rgba, expected.rgba,
                                    "mode {mode} on a {dst_alpha:?} destination at {opa} must write the same pixels"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// The row-based blend pass writes the very bytes the per-pixel loop
    /// wrote for the plain source-over the plugins ask for.
    #[test]
    fn the_row_based_source_over_writes_the_same_pixels_as_the_per_pixel_loop() {
        let src = pattern_bitmap(4, 3);
        for hold_alpha in [false, true] {
            for opa in [1u8, 128, 255] {
                for (dx, dy) in PLACEMENTS {
                    let options = BlitOptions {
                        mode: 0,
                        opa,
                        treat_as_opaque: false,
                        hold_alpha,
                        source_over: true,
                    };
                    let source = BlitSource {
                        bitmap: &src,
                        rect: (0, 0, 4, 3),
                    };
                    let mut expected = pattern_bitmap(6, 4);
                    operate_rect_pixel_loop(
                        DestAlpha::Straight,
                        &mut expected,
                        *dx,
                        *dy,
                        source,
                        options,
                    );
                    let mut actual = pattern_bitmap(6, 4);
                    operate_rect_on(DestAlpha::Straight, &mut actual, *dx, *dy, source, options);
                    assert_eq!(
                        actual.rgba, expected.rgba,
                        "the plain source-over at {opa} must write the same pixels"
                    );
                }
            }
        }
    }

    /// The row-based plane copy writes the very bytes the per-pixel loop
    /// wrote, for every plane selection.
    #[test]
    fn the_row_based_plane_copy_writes_the_same_pixels_as_the_per_pixel_loop() {
        let src = pattern_bitmap(4, 3);
        let clip = (i32::MIN, i32::MIN, i32::MAX, i32::MAX);
        for plane in [COPY_MAIN, COPY_MASK, COPY_MAIN | COPY_MASK, 0] {
            for (dx, dy) in PLACEMENTS {
                let mut expected = pattern_bitmap(6, 4);
                blit_plane_pixel_loop(&mut expected, *dx, *dy, &src, (0, 0, 4, 3), clip, plane);
                let mut actual = pattern_bitmap(6, 4);
                blit_plane(&mut actual, *dx, *dy, &src, (0, 0, 4, 3), clip, plane);
                assert_eq!(
                    actual.rgba, expected.rgba,
                    "the plane {plane} copy must write the same pixels"
                );
            }
        }
    }

    /// The row-based stretch copy writes the very bytes the per-pixel loop
    /// wrote, for every plane selection and every resampler.
    #[test]
    fn the_row_based_stretch_copy_writes_the_same_pixels_as_the_per_pixel_loop() {
        let src = pattern_bitmap(4, 3);
        for plane in [COPY_MAIN, COPY_MASK, COPY_MAIN | COPY_MASK, 0] {
            for stretch_type in [0i64, 1, 2, 3, 6, 8, 13] {
                for dest in [(0, 0, 6, 4), (-1, -1, 5, 3), (2, 1, 8, 5)] {
                    let mut expected = pattern_bitmap(6, 4);
                    stretch_blit_plane_pixel_loop(
                        &mut expected,
                        dest,
                        &src,
                        (0, 0, 4, 3),
                        stretch_type,
                        plane,
                    );
                    let mut actual = pattern_bitmap(6, 4);
                    stretch_blit_plane(&mut actual, dest, &src, (0, 0, 4, 3), stretch_type, plane);
                    assert_eq!(
                        actual.rgba, expected.rgba,
                        "the plane {plane} stretch at {stretch_type} must write the same pixels"
                    );
                }
            }
        }
    }

    /// The row-based affine pass writes the very bytes the per-pixel loop
    /// wrote, for every blend the affine pass runs.
    ///
    /// The corners keep the pass on its generic path: a copy of a whole
    /// unit quad takes the row shortcut instead, and the row shortcut is
    /// unchanged by this change.
    #[test]
    fn the_row_based_affine_pass_writes_the_same_pixels_as_the_per_pixel_loop() {
        let src = pattern_bitmap(4, 3);
        let cases: [(i64, [(f64, f64); 3]); 4] = [
            (2, [(0.0, 0.0), (4.0, 0.0), (0.0, 3.0)]),
            (2, [(0.25, 0.5), (5.5, 1.25), (1.75, 3.5)]),
            (2, [(-0.5, -0.5), (3.5, -0.5), (-0.5, 2.5)]),
            (1, [(0.25, 0.5), (5.5, 1.25), (1.75, 3.5)]),
        ];
        for (mode, corners) in cases {
            let affine = AffineBlit {
                corners,
                stretch_type: 1,
                clear: false,
                clear_color: [0, 0, 0, 0],
            };
            let options = BlitOptions {
                mode,
                opa: 255,
                treat_as_opaque: false,
                hold_alpha: false,
                source_over: false,
            };
            // The pass under test.
            let mut actual = pattern_bitmap(6, 4);
            affine_blit_clipped(
                &mut actual,
                affine,
                BlitSource {
                    bitmap: &src,
                    rect: (0, 0, 4, 3),
                },
                options,
                (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            );
            // The oracle: the same pass with the per-pixel loop.
            let mut expected = pattern_bitmap(6, 4);
            affine_blit_pixel_loop(
                DestAlpha::Straight,
                &mut expected,
                affine,
                BlitSource {
                    bitmap: &src,
                    rect: (0, 0, 4, 3),
                },
                options,
                (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            );
            assert_eq!(
                actual.rgba, expected.rgba,
                "the affine pass at mode {mode} must write the same pixels"
            );
        }
    }

    /// The row-based affine clear writes the very bytes the per-pixel loop
    /// wrote.
    #[test]
    fn the_row_based_affine_clear_writes_the_same_pixels_as_the_per_pixel_loop() {
        let src = pattern_bitmap(4, 3);
        let affine = AffineBlit {
            corners: [(0.25, 0.5), (5.5, 1.25), (1.75, 3.5)],
            stretch_type: 1,
            clear: true,
            clear_color: [9, 8, 7, 6],
        };
        let options = BlitOptions {
            mode: 2,
            opa: 255,
            treat_as_opaque: false,
            hold_alpha: false,
            source_over: false,
        };
        let mut actual = pattern_bitmap(6, 4);
        affine_blit_clipped(
            &mut actual,
            affine,
            BlitSource {
                bitmap: &src,
                rect: (0, 0, 4, 3),
            },
            options,
            (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
        );
        // The oracle: the same pass with the per-pixel loop.
        let mut expected = pattern_bitmap(6, 4);
        affine_blit_pixel_loop(
            DestAlpha::Straight,
            &mut expected,
            affine,
            BlitSource {
                bitmap: &src,
                rect: (0, 0, 4, 3),
            },
            options,
            (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
        );
        assert_eq!(
            actual.rgba, expected.rgba,
            "the affine clear must write the same pixels"
        );
    }

    // -----------------------------------------------------------------------
    // The tables the constant colour's blends read
    // -----------------------------------------------------------------------

    /// The weight the reference's opacity-on-opacity table holds.
    ///
    /// Reference: the table the constant colour's blend on an alpha
    /// destination reads holds `(sa / da) / (1 - sa + sa / da)`, the second
    /// step in single precision, truncated to a byte
    /// (`reference/krkr2/cpp/core/visual/tvpgl.cpp:233-244`).
    fn reference_opacity_on_opacity(destination_alpha: u8, source_opacity: u8) -> u8 {
        if destination_alpha == 0 {
            return 255;
        }
        let at = destination_alpha as f32 / 255.0;
        let bt = source_opacity as f32 / 255.0;
        let mut share = bt / at;
        share /= 1.0 - bt + share;
        let value = (share * 255.0) as i32;
        if value >= 256 { 255 } else { value as u8 }
    }

    /// The destination alpha the reference's negative-multiplication table
    /// holds.
    ///
    /// Reference: the table holds `255 - (255 - dst) * (255 - src) / 255`, the
    /// division truncating
    /// (`reference/krkr2/cpp/core/visual/tvpgl.cpp:248-249`).
    fn reference_negative_mul(destination_alpha: u8, source_opacity: u8) -> u8 {
        let product = (255 - u32::from(destination_alpha)) * (255 - u32::from(source_opacity));
        (255 - product / 255) as u8
    }

    /// Every entry of the two tables the constant colour's blends read is the
    /// value the reference's tables hold.
    #[test]
    fn the_constant_colour_tables_hold_the_reference_values() {
        let tables = blend_tables();
        for destination_alpha in 0..=u8::MAX {
            for source_opacity in 0..=u8::MAX {
                let index = (usize::from(source_opacity) << 8) | usize::from(destination_alpha);
                assert_eq!(
                    tables.opacity_on_opacity[index],
                    reference_opacity_on_opacity(destination_alpha, source_opacity),
                    "the weight for the destination alpha {destination_alpha} and the \
                     source opacity {source_opacity}"
                );
                assert_eq!(
                    tables.negative_mul[index],
                    reference_negative_mul(destination_alpha, source_opacity),
                    "the destination alpha for the destination alpha {destination_alpha} \
                     and the source opacity {source_opacity}"
                );
            }
        }
    }

    /// A scaled placement samples the nearest texel, not a bilinear blend
    /// (`reference/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:455-456`).
    #[test]
    fn a_scaled_placement_samples_the_nearest_texel() {
        let source = BitmapState::new(
            2,
            2,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
            ],
        );
        // The 2x2 source is placed on a 4x4 quad at (1, 1), so every source
        // texel covers a 2x2 block of the destination.
        let corners = [(1.0, 1.0), (5.0, 1.0), (1.0, 5.0)];
        let mut bitmap = BitmapState::new(8, 8, vec![0u8; 8 * 8 * 4]);
        draw_image(
            &mut bitmap,
            &ImageDraw {
                source: 0,
                rect: (0, 0, 2, 2),
                corners,
                opacity: 255,
                mode: 2,
                source_over: true,
            },
            &source,
        );
        let texel = |x: usize, y: usize| {
            let offset = (y * 8 + x) * 4;
            [
                bitmap.rgba[offset],
                bitmap.rgba[offset + 1],
                bitmap.rgba[offset + 2],
                bitmap.rgba[offset + 3],
            ]
        };
        assert_eq!(texel(1, 1), [10, 20, 30, 255], "the first texel");
        assert_eq!(texel(2, 1), [10, 20, 30, 255], "the first texel is 2 wide");
        assert_eq!(texel(3, 1), [40, 50, 60, 255], "the second texel");
        assert_eq!(texel(1, 3), [70, 80, 90, 255], "the third texel");
        assert_eq!(texel(3, 3), [100, 110, 120, 255], "the fourth texel");
        // The quad covers four by four pixels, so the texel next to it is
        // untouched.
        assert_eq!(texel(5, 1), [0, 0, 0, 0]);
    }

    #[test]
    fn a_unit_axis_aligned_placement_matches_the_affine_path_exactly() {
        // The reference resumes every leaf with `stNearest`
        // (`reference/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:456-472`,
        // `:934-940`). A whole-pixel unit placement maps one source texel to
        // one destination pixel, so the direct blit and the affine sampler
        // must agree pixel for pixel.
        let source = BitmapState::new(
            2,
            2,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
            ],
        );
        let corners = [(2.0, 3.0), (4.0, 3.0), (2.0, 5.0)];
        assert_eq!(unit_axis_aligned_origin(corners, 2, 2), Some((2, 3)));
        let mut fast = BitmapState::new(6, 6, vec![0u8; 6 * 6 * 4]);
        let mut affine = BitmapState::new(6, 6, vec![0u8; 6 * 6 * 4]);
        draw_image(
            &mut fast,
            &ImageDraw {
                source: 0,
                rect: (0, 0, 2, 2),
                corners,
                opacity: 255,
                mode: 2,
                source_over: true,
            },
            &source,
        );
        affine_blit(
            &mut affine,
            AffineBlit {
                corners,
                stretch_type: 0,
                clear: false,
                clear_color: [0, 0, 0, 0],
            },
            BlitSource {
                bitmap: &source,
                rect: (0, 0, 2, 2),
            },
            BlitOptions {
                mode: 2,
                opa: 255,
                treat_as_opaque: false,
                hold_alpha: false,
                source_over: true,
            },
        );
        assert_eq!(fast.rgba, affine.rgba);
        let texel = |bitmap: &BitmapState, x: usize, y: usize| {
            let offset = (y * 6 + x) * 4;
            [
                bitmap.rgba[offset],
                bitmap.rgba[offset + 1],
                bitmap.rgba[offset + 2],
                bitmap.rgba[offset + 3],
            ]
        };
        assert_eq!(texel(&fast, 2, 3), [10, 20, 30, 255]);
        assert_eq!(texel(&fast, 3, 4), [100, 110, 120, 255]);
        // A rotation or a fractional origin is not a whole-pixel placement.
        assert_eq!(
            unit_axis_aligned_origin([(2.0, 3.0), (3.0, 4.0), (1.0, 4.0)], 2, 2),
            None
        );
        assert_eq!(
            unit_axis_aligned_origin([(2.5, 3.0), (4.5, 3.0), (2.5, 5.0)], 2, 2),
            None
        );
    }

    /// The draw list draws the pixels the calls it replaces drew.
    ///
    /// The list is the pose: the engine renders it, and a backend that can
    /// draw the list draws it instead. The two must draw the same picture,
    /// so the list is compared against the calls it stands for, pixel for
    /// pixel.
    #[test]
    fn the_draw_list_draws_the_pixels_the_calls_drew() {
        let source = BitmapState::new(
            4,
            4,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255, 130, 140,
                150, 255, 160, 170, 180, 255, 190, 200, 210, 255, 220, 230, 240, 255, 250, 5, 15,
                255,
            ],
        );
        let leaf = BitmapState::new(6, 6, vec![0u8; 6 * 6 * 4]);
        let mut sources: DrawSources = crate::hasher::map();
        sources.insert(0, Arc::new(source.clone()));
        sources.insert(1, Arc::new(leaf.clone()));
        // The first draw is a scaled placement, the second a whole-pixel one,
        // the third a surface composited at a position.
        let ops = vec![
            DrawOp::Image(ImageDraw {
                source: 0,
                rect: (0, 0, 4, 4),
                corners: [(1.0, 1.0), (7.0, 1.0), (1.0, 7.0)],
                opacity: 255,
                mode: 2,
                source_over: true,
            }),
            DrawOp::Image(ImageDraw {
                source: 0,
                rect: (0, 0, 4, 4),
                corners: [(10.0, 2.0), (14.0, 2.0), (10.0, 6.0)],
                opacity: 200,
                mode: 2,
                source_over: true,
            }),
            DrawOp::Composite(CompositeDraw {
                source: 1,
                rect: (0, 0, 6, 6),
                x: 20,
                y: 3,
                opacity: 128,
                mode: 2,
                source_over: true,
            }),
        ];
        let mut listed = BitmapState::new(32, 16, vec![0u8; 32 * 16 * 4]);
        draw_ops(&mut listed, &ops, &sources);
        // The same picture, drawn with the calls the list stands for.
        let mut called = BitmapState::new(32, 16, vec![0u8; 32 * 16 * 4]);
        draw_image(
            &mut called,
            &ImageDraw {
                source: 0,
                rect: (0, 0, 4, 4),
                corners: [(1.0, 1.0), (7.0, 1.0), (1.0, 7.0)],
                opacity: 255,
                mode: 2,
                source_over: true,
            },
            &source,
        );
        draw_image(
            &mut called,
            &ImageDraw {
                source: 0,
                rect: (0, 0, 4, 4),
                corners: [(10.0, 2.0), (14.0, 2.0), (10.0, 6.0)],
                opacity: 200,
                mode: 2,
                source_over: true,
            },
            &source,
        );
        operate_rect(
            &mut called,
            20,
            3,
            BlitSource {
                bitmap: &leaf,
                rect: (0, 0, 6, 6),
            },
            BlitOptions {
                mode: 2,
                opa: 128,
                treat_as_opaque: false,
                hold_alpha: false,
                source_over: true,
            },
        );
        assert_eq!(listed.rgba, called.rgba);
    }

    /// The per-pixel fill the row walk replaced: every pixel is read and
    /// written through the bitmap's accessors.
    ///
    /// The arithmetic is the pre-change implementation, kept here as the
    /// oracle the row walk is proved against.
    fn fill_color_on_alpha_pixel_loop(
        bitmap: &mut BitmapState,
        rect: RectI,
        color: [u8; 4],
        opa: i32,
    ) {
        let Some((x0, y0, x1, y1)) = intersect(bitmap, rect) else {
            return;
        };
        if opa >= 255 {
            let rgba = [color[0], color[1], color[2], 255];
            for y in y0..y1 {
                for x in x0..x1 {
                    write_pixel(bitmap, x, y, rgba);
                }
            }
        } else {
            let opa = opa as u8;
            let tables = blend_tables();
            for y in y0..y1 {
                for x in x0..x1 {
                    let d = read_pixel(bitmap, x, y);
                    let index = (usize::from(opa) << 8) | usize::from(d[3]);
                    let alpha = tables.opacity_on_opacity[index];
                    let out_a = tables.negative_mul[index];
                    let mut out = [0u8; 4];
                    for c in 0..3 {
                        out[c] = blend_channel(d[c], color[c], alpha);
                    }
                    out[3] = out_a;
                    write_pixel(bitmap, x, y, out);
                }
            }
        }
        bitmap.mark_dirty_rect(clipped_region((x0, y0, x1, y1)));
    }

    /// The row walk writes the same pixels as the per-pixel walk.
    ///
    /// The rectangle hangs over the bitmap's edges, so the clipped
    /// rectangle is exercised too, and the plain fill and the blended fill
    /// are both covered.
    #[test]
    fn the_row_walk_writes_the_same_pixels_as_the_per_pixel_walk() {
        let mut source = BitmapState::new(16, 12, vec![0u8; 16 * 12 * 4]);
        for (index, pixel) in source.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel[0] = (index * 13 % 251) as u8;
            pixel[1] = (index * 7 % 241) as u8;
            pixel[2] = (index * 3 % 239) as u8;
            pixel[3] = (index * 17 % 256) as u8;
        }
        let rect = (-3, -2, 11, 9);
        for opa in [255, 128, 1] {
            let mut walked = source.clone();
            let mut looped = source.clone();
            fill_color_on_alpha(&mut walked, rect, [40, 80, 120, 200], opa);
            fill_color_on_alpha_pixel_loop(&mut looped, rect, [40, 80, 120, 200], opa);
            assert_eq!(walked.rgba, looped.rgba, "the pixels differ at opa={opa}");
            assert_eq!(
                walked.dirty_region, looped.dirty_region,
                "the dirty region differs at opa={opa}"
            );
        }
    }

    /// A source of `size` pixels in one colour.
    fn uniform_source(size: u32, colour: [u8; 4]) -> BitmapState {
        let mut rgba = Vec::with_capacity((size * size * 4) as usize);
        for _ in 0..size * size {
            rgba.extend_from_slice(&colour);
        }
        BitmapState::new(size, size, rgba)
    }

    /// The sources a draw list reads.
    fn sources(source: BitmapState) -> DrawSources {
        let mut sources: DrawSources = crate::hasher::map();
        sources.insert(0u32, Arc::new(source));
        sources
    }

    /// A clipped draw reaches the pixels inside its rectangle alone.
    ///
    /// The rectangle is the one the item's paint box and the viewport of the
    /// shape that encloses it meet at
    /// (`reference/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:48-80`),
    /// and the pixels outside it keep what they hold.
    #[test]
    fn a_clipped_draw_is_confined_to_its_rectangle() {
        let mut dst = BitmapState::new(16, 16, vec![0u8; 16 * 16 * 4]);
        let sources = sources(uniform_source(16, [255, 255, 255, 255]));
        let draw = DrawOp::Clipped {
            clip: (4, 4, 12, 12),
            draw: Box::new(DrawOp::Image(ImageDraw {
                source: 0,
                rect: (0, 0, 16, 16),
                corners: [(0.0, 0.0), (16.0, 0.0), (0.0, 16.0)],
                opacity: 255,
                mode: 2,
                source_over: true,
            })),
        };
        draw_ops(&mut dst, &[draw], &sources);
        for y in 0..16usize {
            for x in 0..16usize {
                let pixel = dst.rgba.as_chunks::<4>().0[y * 16 + x];
                if (4..12).contains(&x) && (4..12).contains(&y) {
                    assert_eq!(
                        pixel,
                        [255, 255, 255, 255],
                        "the pixel ({x},{y}) is inside the clip"
                    );
                } else {
                    assert_eq!(
                        pixel,
                        [0, 0, 0, 0],
                        "the pixel ({x},{y}) is outside the clip"
                    );
                }
            }
        }
    }

    /// A clipped affine draw is confined to its rectangle as well.
    ///
    /// The placement is skewed, so the draw takes the resampling path, and
    /// the clip still holds the pixels the draw does not reach.
    #[test]
    fn a_clipped_affine_draw_is_confined_to_its_rectangle() {
        let mut dst = BitmapState::new(16, 16, vec![0u8; 16 * 16 * 4]);
        let sources = sources(uniform_source(16, [255, 255, 255, 255]));
        let draw = DrawOp::Clipped {
            clip: (4, 4, 12, 12),
            draw: Box::new(DrawOp::Image(ImageDraw {
                source: 0,
                rect: (0, 0, 16, 16),
                corners: [(0.0, 0.0), (16.0, 4.0), (4.0, 16.0)],
                opacity: 255,
                mode: 2,
                source_over: true,
            })),
        };
        draw_ops(&mut dst, &[draw], &sources);
        for y in 0..16usize {
            for x in 0..16usize {
                let pixel = dst.rgba.as_chunks::<4>().0[y * 16 + x];
                if (4..12).contains(&x) && (4..12).contains(&y) {
                    assert!(
                        pixel[3] != 0,
                        "the pixel ({x},{y}) is inside the clip and covered"
                    );
                } else {
                    assert_eq!(
                        pixel,
                        [0, 0, 0, 0],
                        "the pixel ({x},{y}) is outside the clip"
                    );
                }
            }
        }
    }

    /// A draw that is not clipped reaches every pixel it covers.
    #[test]
    fn an_unclipped_draw_reaches_every_pixel_it_covers() {
        let mut dst = BitmapState::new(16, 16, vec![0u8; 16 * 16 * 4]);
        let sources = sources(uniform_source(16, [255, 255, 255, 255]));
        let draw = DrawOp::Image(ImageDraw {
            source: 0,
            rect: (0, 0, 16, 16),
            corners: [(0.0, 0.0), (16.0, 0.0), (0.0, 16.0)],
            opacity: 255,
            mode: 2,
            source_over: true,
        });
        draw_ops(&mut dst, &[draw], &sources);
        assert!(
            dst.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255),
            "the draw reaches every pixel"
        );
    }
}
