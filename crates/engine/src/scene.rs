//! The layer-system state model.
//!
//! This is the state half of the middle layer: the logical `Scene` value and
//! its windows, layers, bitmaps and fonts, plus every CPU operation on them.
//! The caller owns the [`Scene`]; there are no globals, no locks and no
//! hidden caches. Everything is id-based, and operations on an unknown id are
//! no-ops.
//!
//! The module is deliberately backend-free and Bevy-free. It knows nothing
//! about drawing, script objects or native registration: the L1
//! `RenderPipeline` consumes a projected scene tree elsewhere, and the L3
//! `compat` native adapter calls into these operations. The one renderer
//! object it names is the effect pipeline handle a layer's custom-shader draw
//! binds ([`Scene::effect_pipelines`]); the handle is a value the projection
//! passes on, not a service the scene calls.

use std::cell::{Ref, RefCell};
use std::collections::BTreeSet;
use std::sync::Arc;

use api::blend::BlendMode;
use api::config::CacheLimit;
use api::error::RenderError;
use api::geometry::{PixelRegion, RectF};
use api::media::DecodedImage;

use render::scene::{RenderContent, RenderNode};
use render::{
    RenderPipeline, RenderState, RenderTarget, RenderTargetDesc, Texture, TextureDesc,
    copy_render_target_to_render_target, copy_render_target_to_texture, create_render_target,
    create_texture, destroy_render_target, drop_texture, read_render_target, render_to_target,
    upload_texture,
};

use crate::hasher::{Map, Set, map, set};
use crate::imagedecode::{ImageOutcome, ImageSizeError, ImageState, PendingImage};
use crate::layer_ops::RectI;
use crate::layer_order::LayerOrderIndex;
use crate::shader::{EffectDraw, EffectPipelines};
use crate::trans::Trans;

/// One logical window.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WindowState {
    /// Unique window id, stable for the lifetime of the scene.
    pub id: u32,
    /// Human-readable window title (used for the host window title).
    pub title: String,
    /// Window client size in pixels (`Window.width`/`innerWidth`). It is not
    /// the logical screen: that is the primary layer's rect.
    pub inner_size: (u32, u32),
    /// Whether the host shows the window.
    pub visible: bool,
    /// Window opacity in `0.0..=1.0`.
    pub opacity: f32,
    /// The layer scripts use as `window.primaryLayer`.
    pub primary_layer: Option<u32>,
    /// The focused layer of the window's **input domain** — the domain a
    /// window-level focus read/write and all input events bind to. It is the
    /// focus of [`Self::focus_domains`]'s first entry, kept in step by
    /// [`WindowState::sync_focused_layer`].
    pub focused_layer: Option<u32>,
    /// Focus domain ids in registration order: one per parentless root
    /// layer, in the order the roots were created. Index 0 is the window's
    /// input domain; every further domain is pushed in creation order, one
    /// per parentless root.
    pub focus_domains: Vec<u32>,
    /// The focused layer of each registered domain, when one is set. A
    /// domain absent from the map has no focus.
    pub domain_focus: Map<u32, u32>,
    /// Render order, back -> front.
    pub layers: Vec<u32>,
}

impl WindowState {
    /// The domain the window's input and `focusedLayer` reads/writes bind
    /// to: the first-registered root's domain. `None` while the window has
    /// no parentless layer.
    fn input_domain(&self) -> Option<u32> {
        self.focus_domains.first().copied()
    }

    /// Refresh [`Self::focused_layer`] from the input domain's slot. Every
    /// focus mutation goes through here so the window-level mirror and the
    /// per-domain map cannot disagree.
    fn sync_focused_layer(&mut self) {
        self.focused_layer = self
            .input_domain()
            .and_then(|domain| self.domain_focus.get(&domain).copied());
    }
}

/// Clamp a `u32` pixel dimension to a non-negative `i32` (a plain `as i32`
/// would wrap for sizes above `i32::MAX`).
fn dim_i32(v: u32) -> i32 {
    v.min(i32::MAX as u32) as i32
}

/// A script colour (`0xAARRGGBB`) to straight-alpha RGBA.
fn argb_to_rgba(color: i64) -> [u8; 4] {
    let value = color as u32;
    [
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    ]
}

/// One logical layer (sprite surface) attached to a window.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LayerState {
    /// Unique layer id, stable for the lifetime of the scene.
    pub id: u32,
    /// Owning window id.
    pub window: u32,
    /// Parent layer id, or None to attach directly to the window.
    pub parent: Option<u32>,
    /// Focus domain id: the id of the parentless root whose focus manager
    /// this layer belongs to. A parentless layer founds its own domain (its
    /// own id); a child inherits its parent's. Fixed at creation: the domain
    /// is assigned once and never reassigned, so all focus moves and searches
    /// stay inside one domain.
    pub domain: u32,
    /// Direct child layer ids in maintained (back → front sibling) order.
    pub children: Vec<u32>,
    /// Bitmap id shown on this layer, if any.
    pub bitmap: Option<u32>,
    /// Position + size in window coordinates.
    pub rect: Rect,
    /// Whether this layer (ignoring ancestors) is visible.
    pub visible: bool,
    /// Layer opacity in `0.0..=1.0`.
    pub opacity: f32,
    /// Generic blend behaviour ([`BlendMode::SourceOver`] by default). This is
    /// the render pipeline's complete blend vocabulary, so the `RenderScene`
    /// projection does not lose `Layer.type` updates. The compatibility layer
    /// owns the script-facing `Layer.type` numbering and maps it onto these
    /// modes.
    pub blend: BlendMode,
    /// Sibling sort key: the sibling position in relative order mode, or the
    /// stored absolute index while the parent is in absolute order mode.
    pub z_order: i32,
    /// Image placement inside the layer (script `layer.imageLeft`/
    /// `layer.imageTop`, typically ≤ 0) and the drawn image size
    /// (`layer.imageWidth`/`layer.imageHeight`, may exceed the layer rect —
    /// the layer clips it). The game's buttons
    /// use a sprite sheet here: `setImagePos(-frameW*n, 0)` selects a frame.
    pub image_left: i32,
    /// Script `layer.imageTop`; see `image_left`.
    pub image_top: i32,
    /// Script `layer.imageWidth` (drawn image width; may exceed the layer rect).
    pub image_width: u32,
    /// Script `layer.imageHeight` (drawn image height).
    pub image_height: u32,
    /// The province plane: an 8-bit plane (`province_width * province_height`
    /// bytes, one byte per pixel) backing `getProvincePixel`/`setProvincePixel`
    /// and the `provinceImageBuffer*` properties. `None` until
    /// `setProvincePixel` or a `provinceImageBufferForWrite` read allocates
    /// it. The plane is layer owned, so it is not shared through `bitmap`.
    pub province: Option<Box<[u8]>>,
    /// Province plane width in pixels (0 when absent).
    pub province_width: u32,
    /// Province plane height in pixels (0 when absent).
    pub province_height: u32,
    /// Alpha threshold for `htMask` hit-testing; `≤0` accepts any pixel.
    ///
    /// A layer starts at the constructor's threshold; the window's screen
    /// root starts at zero, so it takes every pixel of its area.
    pub hit_threshold: i32,
    /// Hit-test mode: `htMask=0` (per-pixel threshold) or `htProvince=1`
    /// (non-transparent province). Stored so
    /// `SelectItemBase` can set it; the render input bridge and
    /// [`Scene::layer_hit_next`] read it during hit-testing.
    pub hit_type: i32,
    /// Whether the layer accepts the hit test running on it.
    ///
    /// A hit test starts accepted and the caller may clear the flag while
    /// the test runs; the flag after the test is the test's verdict.
    pub hit_test_accepted: bool,
    /// Mouse-cursor id (e.g. `crDefault=0`, `crHandPoint=-21`). Stored;
    /// the desktop cursor is not yet driven.
    pub cursor: i32,
    /// Outward draw face: the value the script reads and writes. `128` means
    /// "resolve the face from the layer's type"; the concrete faces are `0`
    /// (alpha), `1` (opaque), `2` (mask), `3` (province) and `4` (add
    /// alpha). The compat layer owns the vocabulary and the resolution; the
    /// projection always draws the main image.
    pub face: i32,
    /// Clip rect set by `Layer.setClip(left, top, width, height)`: a
    /// half-open `[x, x+w) x [y, y+h)` region in image pixels. `None` means
    /// the whole main image (it is initialized to the image size). Pixel
    /// operations (`colorRect`, `colorize`, `noise`, ...) clip against it.
    pub clip: Option<Rect>,
    /// `holdAlpha` — keep the alpha when drawing. Stored only for now.
    pub hold_alpha: bool,
    /// Whether the layer may receive focus (script `layer.focusable`).
    pub focusable: bool,
    /// Whether the layer joins the window's focus chain (`nextFocusable`/
    /// `prevFocusable`); default true.
    pub join_focus_chain: bool,
    /// The transient layer selected by the last `nextFocusable`/
    /// `prevFocusable` search. The native `onSearch*Focusable`/
    /// `onBeforeFocus` handlers may redirect it.
    pub focus_work: Option<u32>,
    /// Whether the layer's input/attention is active (script `layer.enabled`).
    pub enabled: bool,
    /// The layer's name (script `layer.name`).
    pub name: String,
    /// The attention anchor point (script `layer.attentionLeft`).
    pub attention_left: i32,
    /// Script `layer.attentionTop`; see `attention_left`.
    pub attention_top: i32,
    /// Whether the layer participates in the attention/hint system (script
    /// `layer.useAttention`).
    pub use_attention: bool,
    /// Request the layer be rendered to a cache (script `layer.cached`).
    pub cached: bool,
    /// The number of active consumers that require this layer's whole
    /// subtree rendered
    /// into [`Self::cache_bitmap`]. Nonzero makes the projection draw the
    /// cache in place of the layer's own image and descendants.
    pub cache_enabled_count: u32,
    /// The bitmap a whole-subtree transition draws its frame into. `None`
    /// until the transition first needs one; freed with the last
    /// [`Scene::dec_cache_enabled_count`]. It is distinct from
    /// [`Self::cache_content`] so the blend never overwrites the content it
    /// reads.
    pub cache_bitmap: Option<u32>,
    /// The composited subtree content while `cache_enabled_count` is nonzero.
    /// `None` until
    /// the layer first needs one; freed with the last
    /// [`Scene::dec_cache_enabled_count`].
    pub cache_content: Option<u32>,
    /// The image drawn in place of this layer's own image while a transition
    /// blends it with another layer's image without consuming the subtree.
    /// The projection draws it at the main image's placement and the layer's
    /// children keep drawing live, so it is never part of a cached subtree.
    /// `None` until the transition first needs one; the transition clears it
    /// when it ends ([`Scene::set_transition_self_image`]).
    pub transition_self: Option<u32>,
    /// The custom-shader draw a running transition composites, when the
    /// backend can run effect pipelines. The projection draws its passes in
    /// place of the layer's image; the layer keeps its bitmap untouched, so
    /// the transition costs no per-tick pixel work. `None` while no such
    /// transition runs ([`Scene::set_effect`]).
    pub effect: Option<EffectDraw>,
    /// The draw list the layer's image is composed from.
    ///
    /// The list is the pose the layer shows: the textured draws, the
    /// surfaces and the fills that make it up, in the order they are
    /// composited. The list is per-frame content: the caller that composes
    /// a pose replaces it, and the renderer draws it once.
    ///
    /// The list is empty while the layer shows only its own image.
    pub draws: Vec<crate::layer_ops::DrawOp>,
    /// The colour the pose surface is cleared with before the list is drawn.
    ///
    /// The pose lives on the surface, and the surface is what the list is
    /// composited onto, so the clear belongs to the surface: the layer's own
    /// image keeps the content the pose is drawn over. `None` clears nothing,
    /// and the pose accumulates on the surface the way the frames left it.
    pub pose_clear: Option<[u8; 4]>,
    /// The region of the layer's own composited content that must be
    /// reconstructed, in the layer's own coordinate space.
    ///
    /// `None` — the composited content is current: nothing a composite sees
    /// changed since the content was written.
    ///
    /// The region is the layer's own contribution and its descendants': a
    /// change to the layer's image or state marks the layer's rectangle, and
    /// a change to a descendant marks the descendant's rectangle converted
    /// into this layer's space. The composite of the layer reconstructs the
    /// region alone and leaves the rest of the content untouched.
    ///
    /// The region is the one record of what a composite has to redo: the
    /// content bitmap beside it says nothing on its own.
    pub content_region: Option<Rect>,
    /// The layer's hint (script `layer.hint`) and the hint-system flags.
    pub hint: String,
    /// Whether the layer inherits the parent's hint.
    pub show_parent_hint: bool,
    /// Whether the layer opts out of hint sensing.
    pub ignore_hint_sensing: bool,
    /// The stored IME mode and the stored neutral colour (ARGB).
    pub ime_mode: i32,
    /// The stored neutral colour (ARGB).
    pub neutral_color: i64,
    /// Whether this layer orders its children by their stored absolute index
    /// (`absolute`) instead of their maintained sibling position.
    pub absolute_order_mode: bool,
    /// See `pending_paint`.
    pub call_on_paint: bool,
    /// The layer's image-modified flag: set by pixel operations, clearable by
    /// script.
    pub image_modified: bool,
    /// Font id (into [`Scene::fonts`]) backing `layer.font`, or `None` until
    /// the script reads `layer.font` (which lazily allocates one). `drawText`
    /// resolves the requested face from here.
    pub font_id: Option<u32>,
    /// Whether this layer is its window's `primary_layer`.
    pub is_primary: bool,
    /// Set by the script-visible `update()` (and `loadImages`/`setSize*`, which
    /// call it) and cleared by
    /// the engine once it dispatches the layer's `onPaint` handler. The
    /// game's `AffineLayer.onPaint` copies its hidden inner `_image` layer's
    /// bitmap onto the visible outer layer, so this flag is what makes the
    /// intro logo and every `Sprite`/`AffineLayer` render.
    pub pending_paint: bool,
    /// A shut-down layer is inert — hit-testing, input dispatch, `onPaint`
    /// polling and
    /// rendering must not touch it.
    ///
    /// [`Scene::invalidate_layer`] marks the layer here **before** unregistering
    /// it (the record then leaves [`Scene::layers`] immediately, so a stale id
    /// becomes a typed miss); the flag also survives on any record a caller
    /// marks directly, and every consumer — [`Scene::node_visible`],
    /// [`Scene::layer_hit_next`], [`Scene::window_layer_order`] — skips it.
    pub shutdown: bool,
}

impl LayerState {
    /// The image this layer draws in place of its main image: the transition
    /// self image while a transition blends it with another layer's image,
    /// otherwise the main image.
    pub fn drawn_image(&self) -> Option<u32> {
        self.transition_self.or(self.bitmap)
    }

    /// The bitmaps this layer holds.
    ///
    /// A layer holds its main image, the bitmap its subtree is cached in, the
    /// content that subtree composites into, the self image a running
    /// transition blends and the sources its effect draw samples. The list
    /// is the layer's own: it is what the engine's copies of the bitmaps
    /// follow.
    pub fn held_bitmaps(&self) -> impl Iterator<Item = u32> + '_ {
        // The effect's sources are collected first: the iterator they come
        // from borrows the effect, so they are owned before the chain is
        // built.
        let effect: Option<Vec<u32>> = self
            .effect
            .as_ref()
            .map(|effect| effect.bitmaps().collect());
        self.bitmap
            .into_iter()
            .chain(self.cache_bitmap)
            .chain(self.cache_content)
            .chain(self.transition_self)
            .chain(effect.into_iter().flatten())
    }
}

/// One layer a hit test accepted, with the point in the layer's own
/// coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitCandidate {
    /// The layer the point hit.
    pub layer: u32,
    /// The point in the layer's own coordinates.
    pub x: i32,
    /// The point in the layer's own coordinates.
    pub y: i32,
}

/// What a hit test derives for one layer of the paint order.
///
/// The entry is derived from the parent's, so one pass over the order
/// resolves the ancestors a candidate needs instead of walking them again
/// for every candidate.
#[derive(Debug, Clone, Copy)]
struct HitEntry {
    /// The layer's absolute offset in the window, or `None` when its
    /// ancestor chain does not resolve.
    offset: Option<(i32, i32)>,
    /// Whether the layer and every ancestor are visible.
    visible: bool,
    /// Whether the point is inside every ancestor's clip rectangle.
    inside_ancestors: bool,
}

/// One derived hit entry, plus the index of the entry for its parent layer.
#[derive(Debug, Clone, Copy)]
struct HitEntryItem {
    /// The layer this entry describes.
    id: u32,
    /// The entry of the layer's parent, when the parent precedes it.
    parent: Option<usize>,
    /// What the hit test derives for the layer.
    entry: HitEntry,
}

/// A forward cursor over a borrowed paint order.
///
/// Each parent-first entry keeps its parent's index. Finding the next entry's
/// parent follows those links, so a depth-first walk derives every entry once
/// without a map or a second ancestor stack.
struct HitEntryCursor<'a> {
    scene: &'a Scene,
    order: std::slice::Iter<'a, u32>,
    px: i32,
    py: i32,
    entries: Vec<HitEntryItem>,
}

impl<'a> HitEntryCursor<'a> {
    fn new(scene: &'a Scene, order: &'a [u32], px: i32, py: i32) -> Self {
        Self {
            scene,
            order: order.iter(),
            px,
            py,
            entries: Vec::with_capacity(order.len()),
        }
    }

    fn into_entries(mut self) -> Vec<HitEntryItem> {
        while self.next().is_some() {}
        self.entries
    }
}

impl Iterator for HitEntryCursor<'_> {
    type Item = HitEntryItem;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let id = *self.order.next()?;
            let Some(layer) = self.scene.layer(id) else {
                continue;
            };
            let mut parent = self.entries.len().checked_sub(1);
            while let Some(index) = parent {
                let item = &self.entries[index];
                if layer.parent == Some(item.id) {
                    break;
                }
                parent = item.parent;
            }
            let parent_entry = parent.map(|index| self.entries[index].entry);
            let entry = self
                .scene
                .hit_entry(id, layer, self.px, self.py, parent_entry);
            let item = HitEntryItem { id, parent, entry };
            self.entries.push(item);
            return Some(item);
        }
    }
}

/// One decoded bitmap (RGBA8, straight alpha).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BitmapState {
    /// Unique bitmap id, stable for the lifetime of the scene.
    pub id: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Straight-alpha RGBA8 pixels, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
    /// Storage name it was loaded from, if any.
    pub name: Option<String>,
    /// Set when contents changed; the L1 pipeline re-uploads on true.
    pub dirty: bool,
    /// The part of the bitmap that changed since the last upload.
    ///
    /// `None` means every pixel changed and the upload sends them all;
    /// `Some(region)` means only that rectangle changed, and the upload
    /// sends its pixels alone. The region matters only while the bitmap is
    /// dirty.
    pub dirty_region: Option<PixelRegion>,
    /// True when a script `Bitmap` object owns this id (created through the
    /// `Bitmap` natives). A layer's MainImage can point at such a bitmap, so
    /// destroying the layer must not free it while the script object can
    /// still read it.
    pub script_owned: bool,
    /// The decode whose pixels have not landed yet, or `None` when the
    /// bitmap holds its pixels.
    ///
    /// A pending bitmap carries the probed dimensions and no pixels: every
    /// read of the pixels waits for the decode through
    /// [`Scene::resolve_bitmap`].
    pub pending: Option<PendingImage>,
}

impl BitmapState {
    /// Create an owned bitmap with the given dimensions and straight-alpha
    /// RGBA8 pixels. Starts clean, unnamed and script-owned by the caller.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        Self {
            id: 0,
            width,
            height,
            rgba,
            name: None,
            dirty: false,
            dirty_region: None,
            script_owned: false,
            pending: None,
        }
    }

    /// Mark pixels as changed. Native drawing operations use this instead of
    /// relying on a renderer-specific upload mechanism.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
        self.dirty_region = None;
    }

    /// Mark a rectangle of the bitmap as changed.
    ///
    /// The rectangle is clipped to the bitmap's bounds; one that covers no
    /// pixel marks nothing. The marked region accumulates: a second
    /// rectangle widens it to the union of the two. A bitmap that is already
    /// fully dirty stays fully dirty, and a clean bitmap starts a new
    /// region with this rectangle.
    pub fn mark_dirty_rect(&mut self, rect: PixelRegion) {
        let whole = PixelRegion::new(0, 0, self.width, self.height);
        let Some(clipped) = rect.intersection(&whole) else {
            return;
        };
        let region = match self.dirty_region {
            Some(current) => current.union(&clipped),
            // A clean bitmap has no region yet, so the rectangle starts one.
            None if !self.dirty => clipped,
            // A dirty bitmap without a region is fully dirty.
            None => whole,
        };
        self.dirty = true;
        // A region that covers the whole bitmap is the same as no region.
        self.dirty_region = if region == whole { None } else { Some(region) };
    }

    /// Return the byte offset of a pixel, or `None` outside the bitmap or
    /// when the offset is not representable.
    pub fn pixel_offset(&self, x: u32, y: u32) -> Option<usize> {
        if x >= self.width || y >= self.height {
            return None;
        }
        usize::try_from(y)
            .ok()?
            .checked_mul(usize::try_from(self.width).ok()?)?
            .checked_add(usize::try_from(x).ok()?)?
            .checked_mul(4)
    }
}

/// The number of bytes an image of `width` x `height` RGBA8 pixels holds.
///
/// `None` when the count is not representable, so a caller can refuse the
/// size instead of wrapping it.
fn image_pixel_bytes(width: u32, height: u32) -> Option<usize> {
    usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)
        .and_then(|pixels| pixels.checked_mul(4))
}

/// Whether a bitmap's buffer covers every pixel its declared size names.
///
/// An empty buffer is never an addressable image: `Vec::new().as_ptr()` is a
/// dangling one-byte pointer, so a bitmap that holds no pixel has no address.
pub(crate) fn bitmap_holds_pixels(bitmap: &BitmapState) -> bool {
    image_pixel_bytes(bitmap.width, bitmap.height)
        .is_some_and(|bytes| bytes > 0 && bytes <= bitmap.rgba.len())
}

/// Byte offset of `(x, y)` in a plane whose rows are `pitch` bytes wide.
///
/// `None` when the row computation is not representable, so a declared plane
/// size can never wrap its way into a valid index.
fn plane_offset(pitch: u32, x: u32, y: u32) -> Option<usize> {
    usize::try_from(y)
        .ok()?
        .checked_mul(usize::try_from(pitch).ok()?)?
        .checked_add(usize::try_from(x).ok()?)
}

/// A fully transparent image of `width` x `height` pixels.
///
/// It stands in for an image whose decode failed or was cancelled: the
/// bitmap keeps the size the header probe reported, and every pixel is
/// transparent. `None` when the image cannot be allocated.
fn blank_transparent(width: u32, height: u32) -> Option<Vec<u8>> {
    let count = image_pixel_bytes(width, height)?;
    let mut blank = Vec::new();
    if blank.try_reserve_exact(count).is_err() {
        return None;
    }
    blank.resize(count, 0);
    Some(blank)
}

/// Installs a blank transparent image of the bitmap's own size.
///
/// The bitmap keeps its size and its pixels become transparent. A blank that
/// cannot be allocated leaves the bitmap without pixels, which the frame's
/// upload reports as an inconsistent bitmap.
fn install_blank(bitmap: &mut BitmapState) {
    let width = bitmap.width;
    let height = bitmap.height;
    match blank_transparent(width, height) {
        Some(blank) => bitmap.rgba = blank,
        None => {
            log::error!("engine.scene: a blank {width}x{height} image could not be allocated");
            bitmap.rgba = Vec::new();
        }
    }
}

///
/// The surface holds premultiplied pixels and the layer's image holds
/// straight-alpha pixels, so the read-back is divided by its alpha. A pixel
/// with no alpha has no colour to keep.
fn unpremultiply_region(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha == 0 {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
            continue;
        }
        for channel in &mut pixel[..3] {
            let value = u32::from(*channel) * 255 / alpha;
            *channel = value.min(255) as u8;
        }
    }
}

/// A colour in the form a pose surface holds.
///
/// The surface holds premultiplied pixels, so the colour's channels are
/// scaled by its alpha: the read-back divides them by it again, and the
/// colour a script reads is the one the clear named.
fn premultiplied(colour: [u8; 4]) -> [u8; 4] {
    let alpha = u32::from(colour[3]);
    [
        (u32::from(colour[0]) * alpha / 255) as u8,
        (u32::from(colour[1]) * alpha / 255) as u8,
        (u32::from(colour[2]) * alpha / 255) as u8,
        colour[3],
    ]
}

/// Composites the pose over the image's pixels.
///
/// The pose is in the straight-alpha form the image holds, so the image's
/// pixels are composited with the same alpha-correct rule the CPU pass
/// uses. The pose covers the image's top-left corner: the surface is
/// anchored at the layer's origin.
fn composite_pose_over(
    image: &mut [u8],
    image_width: u32,
    pose: &[u8],
    pose_width: u32,
    pose_height: u32,
) {
    for y in 0..pose_height as usize {
        for x in 0..pose_width as usize {
            let index = (y * image_width as usize + x) * 4;
            let Some(slot) = image.get_mut(index..index + 4) else {
                return;
            };
            let source_index = (y * pose_width as usize + x) * 4;
            let Some(source) = pose.get(source_index..source_index + 4) else {
                return;
            };
            let Ok(pixel) = <&mut [u8; 4]>::try_from(slot) else {
                return;
            };
            crate::raster::blend_pixel_at(
                pixel,
                [source[0], source[1], source[2], source[3]],
                255,
                255,
            );
        }
    }
}

/// One font face used by `Layer.drawText` (rasterized by the L1 `FontSystem`).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FontState {
    /// Unique font id, stable for the lifetime of the scene.
    pub id: u32,
    /// Requested face/family name.
    pub face: String,
    /// Requested height in pixels.
    pub height: i32,
    /// Text color (RGBA, straight alpha).
    pub color: [u8; 4],
    /// Bold style flag.
    pub bold: bool,
    /// Italic style flag.
    pub italic: bool,
    /// Strikeout style flag.
    pub strikeout: bool,
    /// Underline style flag.
    pub underline: bool,
    /// Rotation in tenths of a degree (game code does `font.angle \ 10`).
    pub angle: f64,
}

/// What a change to the scene touches, and who keeps the region.
///
/// The region of a layer is the part of its own composited content that is
/// not current, so it is kept by the layers whose content a change reaches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeScope {
    /// The layer's own state changed. A layer keeps a recalculation region
    /// only while its caching is enabled, and the ancestors keep their region
    /// while they cache.
    Layer,
    /// The pixels the layer draws changed. Every layer that holds those
    /// pixels holds a content that is no longer current — the layer draws
    /// the source image, and its ancestors hold the layer's contribution —
    /// so every one of them keeps the region, caching or not.
    Content,
}

/// Rectangle in window coordinates.
///
/// The origin is the space of whatever holds the rectangle: a layer's
/// rectangle is in its parent's space, and a content region is in the
/// layer's own space.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Rect {
    /// Left edge in window coordinates.
    pub x: i32,
    /// Top edge in window coordinates.
    pub y: i32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
}

impl Rect {
    /// Create a rectangle from its edges and size, in window coordinates.
    pub fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    /// The exclusive right edge, saturating.
    pub fn right(&self) -> i32 {
        self.x.saturating_add(rect_i32(self.w))
    }

    /// The exclusive bottom edge, saturating.
    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(rect_i32(self.h))
    }

    /// Whether the rectangle covers no pixel.
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// The smallest rectangle holding both.
    pub fn union(&self, other: &Rect) -> Rect {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Rect::new(
            left,
            top,
            (right.saturating_sub(left).max(0)) as u32,
            (bottom.saturating_sub(top).max(0)) as u32,
        )
    }

    /// The overlapping rectangle, or `None` when the two do not overlap.
    pub fn intersection(&self, other: &Rect) -> Option<Rect> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        (right > left && bottom > top)
            .then(|| Rect::new(left, top, (right - left) as u32, (bottom - top) as u32))
    }

    /// The rectangle moved by an offset.
    pub fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(
            self.x.saturating_add(dx),
            self.y.saturating_add(dy),
            self.w,
            self.h,
        )
    }

    /// The rectangle's area in pixels.
    pub fn area(&self) -> u64 {
        u64::from(self.w) * u64::from(self.h)
    }
}

/// An `i32` bound for a pixel dimension.
fn rect_i32(value: u32) -> i32 {
    value.min(i32::MAX as u32) as i32
}

/// The image-load variant a [`DecodedImageKey`] identifies.
///
/// The image load has two variants: a full-colour load and a province
/// plane read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecodedImageMode {
    /// A full-colour RGBA load.
    Full,
    /// A province plane read from the decoded image's red channel.
    Province,
}

/// The key identifying one entry in the scene's decoded-image cache.
///
/// The key carries the normalized name, the colour-key index, the load
/// variant and the desired size; the name is normalized by
/// [`DecodedImageKey::new`] the same way the storage layer normalizes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DecodedImageKey {
    /// Normalized storage name.
    pub name: String,
    /// Colour-key index.
    pub color_key: u32,
    /// Load variant.
    pub mode: DecodedImageMode,
    /// Desired width; `0` keeps the image's own size.
    pub desired_width: u32,
    /// Desired height; `0` keeps the image's own size.
    pub desired_height: u32,
}

impl DecodedImageKey {
    /// Build a key, normalizing `name` with the storage layer's rule
    /// (lowercased, `\` collapsed to `/`).
    pub fn new(
        name: &str,
        color_key: u32,
        mode: DecodedImageMode,
        desired_width: u32,
        desired_height: u32,
    ) -> Self {
        Self {
            name: crate::normalize_in_archive_name(name),
            color_key,
            mode,
            desired_width,
            desired_height,
        }
    }
}

/// The scene's decoded-image cache: the entries, the byte accounting, the
/// least-recently-used order and the byte limit.
///
/// The limit counts the decoded bytes (`Width * Height * PixelSize`).
/// The cache is disabled by default.
#[derive(Debug)]
struct DecodedImageCache {
    /// Cached images by key.
    entries: crate::hasher::Map<DecodedImageKey, DecodedImage>,
    /// Recency order: index 0 is the least recently used, the back is the
    /// most recently used.
    order: Vec<DecodedImageKey>,
    /// Sum of the cached images' `rgba` byte counts.
    total_bytes: u64,
    /// Cache bound.
    limit: CacheLimit,
}

impl Default for DecodedImageCache {
    fn default() -> Self {
        Self {
            entries: crate::hasher::map(),
            order: Vec::new(),
            total_bytes: 0,
            limit: CacheLimit::Disabled,
        }
    }
}

impl DecodedImageCache {
    /// Whether the cache stores entries.
    fn enabled(&self) -> bool {
        self.limit.is_enabled()
    }

    /// Look `key` up, mark it most recently used and return an owned copy of
    /// the pixels.
    fn take_copy(&mut self, key: &DecodedImageKey) -> Option<DecodedImage> {
        let image = self.entries.get(key)?.clone();
        self.order.retain(|entry| entry != key);
        self.order.push(key.clone());
        Some(image)
    }

    /// Mark `key` most recently used and report whether the cache holds it.
    ///
    /// The pixels are not copied: a caller that only wants the entry's
    /// recency pays nothing for it.
    fn touch(&mut self, key: &DecodedImageKey) -> bool {
        if !self.entries.contains_key(key) {
            return false;
        }
        self.order.retain(|entry| entry != key);
        self.order.push(key.clone());
        true
    }

    /// Drop least-recently-used entries until the total is within the limit.
    fn evict_to_limit(&mut self) {
        let Some(limit) = self.limit.option() else {
            return;
        };
        if limit == 0 {
            return;
        }
        while self.total_bytes > limit {
            let Some(key) = self.order.first().cloned() else {
                break;
            };
            self.order.remove(0);
            if let Some(image) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(image.rgba.len() as u64);
            }
        }
    }

    /// Store `image` under `key`. The limit is checked before the insert, so
    /// the total may exceed it by the new entry's size.
    fn insert(&mut self, key: DecodedImageKey, image: DecodedImage) {
        self.evict_to_limit();
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.rgba.len() as u64);
            self.order.retain(|entry| entry != &key);
        }
        self.total_bytes = self.total_bytes.saturating_add(image.rgba.len() as u64);
        self.entries.insert(key.clone(), image);
        self.order.push(key);
    }
}

/// A decode the scene is holding for the decoded-image cache.
///
/// A preload is a decode that was queued for the cache without a bitmap to
/// hold it: the pixels land in the cache when the decode has produced them,
/// and the frame boundary takes them there.
#[derive(Debug)]
struct PreloadDecode {
    /// The cache entry the pixels take.
    key: DecodedImageKey,
    /// The probed width of the image.
    width: u32,
    /// The probed height of the image.
    height: u32,
    /// The decode that produces the pixels.
    pending: PendingImage,
}

/// The whole logical scene.
#[derive(Debug)]
#[non_exhaustive]
pub struct Scene {
    /// All windows, in creation order. Callers may edit this directly (the
    /// id lookups fall back to a linear scan).
    pub windows: Vec<WindowState>,
    /// All layers, in creation order. Callers may edit this directly.
    pub layers: Vec<LayerState>,
    /// All bitmaps, in creation order.
    ///
    /// The scene hands a bitmap out for mutation through
    /// [`Scene::bitmap_mut`], [`Scene::with_two_bitmaps`] and the other
    /// borrow methods, and it registers every bitmap it hands out; the frame
    /// uploads the registered bitmaps whose pixels changed. A caller that
    /// changes the pixels of a bitmap therefore takes the bitmap through one
    /// of those methods and marks it dirty there.
    pub bitmaps: Vec<BitmapState>,
    /// All fonts, in creation order. Callers may edit this directly.
    pub fonts: Vec<FontState>,
    next_window: u32,
    next_layer: u32,
    next_bitmap: u32,
    next_font: u32,
    /// `window.id` → index into `windows`, for O(1) [`Scene::window`] /
    /// [`Scene::window_mut`]. Repaired on the scene API's own removals and
    /// verified defensively: callers can still mutate the public `windows`
    /// vec directly, in which case the lookup falls back to a linear scan
    /// (and still returns the correct result).
    window_index: crate::hasher::Map<u32, usize>,
    /// `layer.id` → index into `layers`. Rebuilt whenever a layer is
    /// removed; verified defensively like [`Scene::window_index`].
    layer_index: crate::hasher::Map<u32, usize>,
    /// `bitmap.id` → index into `bitmaps`.
    bitmap_index: crate::hasher::Map<u32, usize>,
    /// `font.id` → index into `fonts`.
    font_index: crate::hasher::Map<u32, usize>,
    /// The paint order of every window's layers.
    ///
    /// The index is built when a window's order is asked for and reused
    /// until the scene's structure moves, so a frame that walks the layer
    /// tree many times pays for one build.
    layer_order: RefCell<LayerOrderIndex>,
    /// The backend handles of the programs the layers' custom-shader draws
    /// name.
    ///
    /// The engine fills the table when it creates the pipelines for the
    /// programs it ships; a table without an entry means the backend cannot
    /// run effect pipelines, and a transition that needs one blends on the CPU.
    pub effect_pipelines: EffectPipelines,
    /// Decoded-image cache.
    image_cache: DecodedImageCache,
    /// The decodes that will fill the decoded-image cache when they land.
    ///
    /// A preload is a decode that was queued for the cache without a bitmap
    /// to hold it: the caller queues the decode and continues, and the frame
    /// boundary takes the pixels of the decodes that have landed into the
    /// cache.
    preloads: Vec<PreloadDecode>,
    /// Monotonic counter bumped by every change to the tree's structure (see
    /// [`Scene::structure_revision`]).
    structure_revision: u64,
    /// Monotonic counter bumped by every bitmap content change (see
    /// [`Scene::content_revision`]).
    content_revision: u64,
    /// Whether the scene changed since the last presented frame.
    ///
    /// The flag is set by every change that can alter the picture, and
    /// cleared by the engine only after a frame the display accepted: a
    /// frame that was skipped leaves the previous frame's content on screen,
    /// and the change must be drawn again.
    dirty: bool,
    /// The bitmaps whose pixels may have changed since the last upload.
    ///
    /// A mutable access is a possible content change — the same contract the
    /// content revision already has — so the scene keeps every bitmap it
    /// handed out for mutation. The upload pass walks this set instead of
    /// the bitmap table, and drops the bitmaps whose pixels did not change.
    dirty_bitmaps: BTreeSet<u32>,
    /// The bitmaps whose pixels are still being decoded.
    ///
    /// The set names the bitmaps that carry a pending decode; the decode
    /// itself is the bitmap's own. The frame resolves the bitmaps in this
    /// set instead of walking the bitmap table.
    pending_bitmaps: BTreeSet<u32>,
    /// The bitmaps removed since the last texture prune.
    ///
    /// The engine drops the texture of every bitmap named here, so the prune
    /// does not walk the texture table to find the stale ones.
    removed_bitmaps: BTreeSet<u32>,
    /// The sources the draw lists read, by id.
    ///
    /// A source is a bitmap a draw list reads but no layer shows: the tinted
    /// icon a pose draws, or the surface a pose composited on its own. The
    /// table owns them, so a list that names a source keeps it alive and a
    /// backend that draws the list has the pixels to draw from.
    draw_sources: crate::layer_ops::DrawSources,
    /// The id the next registered source receives.
    next_draw_source: u32,
    /// The revision of each draw source's pixels, and the revision its
    /// texture was filled at, by source id.
    ///
    /// A source's pixels do not change while the source lives: the scene
    /// owns them, a draw list reads them and the backend samples them. The
    /// revision says which pixels the texture holds, so a source whose
    /// pixels did not change is not sent to the backend again.
    draw_source_revisions: Map<u32, DrawSourceRevision>,
    /// The surfaces the layers' poses are drawn into, by the bitmap the
    /// pose is composed onto.
    ///
    /// A surface holds the pose the layer shows, in the premultiplied form
    /// the backend's composite works in. The layer's own image holds the
    /// content the pose is drawn over, and the two are brought together
    /// when a script asks for the pixels.
    pose_surfaces: Map<u32, PoseSurface>,
    /// The backend that reads a layer's pose surface back.
    ///
    /// The engine installs it: the read-back is a backend operation, and the
    /// engine owns the pipeline and the render state. The closure takes the
    /// bitmap the pose belongs to, and answers with the pixels the pose
    /// shows.
    pose_sync: Option<PoseSync>,
    /// The pose's revision, by the bitmap the pose is composed onto.
    ///
    /// The revision moves every time the pose is redrawn, so the pixels a
    /// reader holds are the pose's only while it stays.
    pose_revisions: Map<u32, u64>,
    /// The pose's synced pixels, by the bitmap the pose is composed onto.
    ///
    /// The pixels are the image's pixels with the pose over them, and the
    /// revision is the pose's revision they were synced at. The cache holds
    /// them so a reader borrows them instead of copying the whole image.
    pose_pixels: Map<u32, (u64, Vec<u8>)>,
    /// The textures the draw sources are sampled from, by source id.
    ///
    /// A source is not a layer image, so the frame does not upload it: the
    /// backend that draws a list uploads the sources it draws from.
    draw_textures: Map<u32, Texture>,
    /// The textures of the draw sources that were released.
    ///
    /// The sources a pose registers are the tinted icons a cache holds and
    /// the surfaces the pose composited. The scene cannot free a texture —
    /// the engine owns the device — so the released ones are handed over
    /// and the engine drops them.
    released_draw_textures: Vec<Texture>,
    /// The device work the compatibility layer asked for.
    ///
    /// The requests are the compatibility layer's device work: the composite
    /// of a layer's subtree and the release of the surface a composite was
    /// drawn into. The scene holds the requests, never the device: the engine
    /// owns the device and runs the requests, so the scene stays `Send`.
    device_requests: Vec<DeviceRequest>,
    /// Whether the engine that owns this scene draws through a device.
    ///
    /// The engine owns the device and runs the scene's device requests. A
    /// scene that belongs to no engine has no device, and the compatibility
    /// layer composites on the CPU instead.
    pub device_present: bool,
    /// Whether the host draws the layers' draw lists itself.
    ///
    /// The compatibility layer sets a layer's draw list and asks the scene
    /// to draw it. A host that draws the lists on its backend — the engine's
    /// frame — says so, and the compatibility layer leaves the list to it, so
    /// the list is drawn once.
    /// Whether the host draws the layers' draw lists itself.
    ///
    /// The host that draws the lists on its backend says so, and the caller
    /// that sets a list leaves it to the host instead of drawing it on the
    /// CPU.
    pub host_draws_lists: bool,
}

/// The backend that reads a layer's pose surface back.
///
/// The closure takes the bitmap the pose belongs to, and answers with the
/// pixels the pose shows. The composition root builds it: the read-back is a
/// backend operation, and the engine owns the pipeline and the render state.
/// The seam that reads a pose's pixels back from the backend.
type PoseSyncFn = Box<dyn FnMut(u32) -> Result<Option<Vec<u8>>, String> + Send>;

/// The seam the composition root installs: it answers with the pixels a
/// script reads for a bitmap whose pose lives on the backend.
pub struct PoseSync(PoseSyncFn);

impl PoseSync {
    /// Builds the seam from a closure.
    ///
    /// The closure is `Send`, so the scene that holds it stays `Send`: the
    /// engine's decode pool resolves bitmaps off the calling thread and moves
    /// the scene with them.
    pub fn new(sync: impl FnMut(u32) -> Result<Option<Vec<u8>>, String> + Send + 'static) -> Self {
        Self(Box::new(sync))
    }
}

impl std::ops::Deref for PoseSync {
    type Target = PoseSyncFn;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for PoseSync {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl std::fmt::Debug for PoseSync {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PoseSync")
    }
}

/// The device work the compatibility layer asked for.
///
/// The requests are the compatibility layer's device work: the composite of a
/// layer's subtree and the release of the surface a composite was drawn into.
///
/// The scene holds the requests, never the device. The device belongs to the
/// engine, which owns the frame thread's backend state, and the engine runs
/// the requests with it — so the scene stays `Send`, and the device's
/// lifetime is the frame thread's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceRequest {
    /// Composite the layer's subtree on the device.
    Composite(u32),
    /// Release the surface the layer's composite was drawn into.
    ReleaseSurface(u32),
    /// Copy the pose of the source bitmap into the destination bitmap.
    ///
    /// The pose lives on the backend, so the copy stays there: the pixels
    /// never reach the host. The two bitmaps are the source's and the
    /// destination's own.
    CopyPose {
        /// The bitmap whose pose is copied.
        source: u32,
        /// The bitmap the pose is copied into.
        dest: u32,
    },
}

/// The offscreen surface a layer's draw list is drawn into.
///
/// The surface holds the pose in the premultiplied form the backend's
/// composite works in, so the pose accumulates on it from frame to frame
/// exactly as it accumulates on the CPU. The surface starts transparent:
/// the pose is independent of the layer's own content, and source-over is
/// associative, so the pose over the pose of the earlier frames is the same
/// as the pose over the content.
///
/// The surface is anchored at the layer's origin and grows only when the
/// pose's region outgrows it: the pose animates, so the region changes
/// every frame, and a surface that followed the region would be created and
/// destroyed every frame.
#[derive(Clone)]
struct PoseSurface {
    /// The surface the pose is drawn into.
    target: RenderTarget,
    /// The texture the surface's pixels are copied into, so the layer's
    /// render tree samples the pose.
    texture: Texture,
    /// The width of the surface in pixels.
    width: u32,
    /// The height of the surface in pixels.
    height: u32,
    /// Whether the pose was drawn onto the surface.
    ///
    /// The surface holds undefined pixels until something is drawn into it,
    /// so the first draw starts it transparent.
    drawn: bool,
}

impl std::fmt::Debug for PoseSurface {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PoseSurface")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// The revision of a draw source's pixels, and the revision its texture was
/// filled at.
///
/// The scene owns a source's pixels: a draw list reads them and the backend
/// samples them, and nothing writes them while the source lives. The
/// revision says which pixels the texture holds, so a source whose pixels
/// did not change is not sent to the backend again.
#[derive(Clone, Copy, Debug)]
struct DrawSourceRevision {
    /// The revision of the source's pixels.
    ///
    /// The revision is the scene's content revision at the moment the scene
    /// took the pixels; it moves when the scene takes new pixels for the
    /// source.
    content: u64,
    /// The revision the source's texture was filled at, or `None` when the
    /// texture holds none of the source's pixels.
    filled: Option<u64>,
}

impl Default for Scene {
    fn default() -> Self {
        Self {
            windows: Vec::new(),
            layers: Vec::new(),
            bitmaps: Vec::new(),
            fonts: Vec::new(),
            next_window: 0,
            next_layer: 0,
            next_bitmap: 0,
            next_font: 0,
            window_index: crate::hasher::map(),
            layer_index: crate::hasher::map(),
            bitmap_index: crate::hasher::map(),
            font_index: crate::hasher::map(),
            layer_order: RefCell::new(LayerOrderIndex::default()),
            effect_pipelines: EffectPipelines::new(),
            image_cache: DecodedImageCache::default(),
            preloads: Vec::new(),
            structure_revision: 0,
            content_revision: 0,
            dirty: false,
            dirty_bitmaps: BTreeSet::new(),
            pending_bitmaps: BTreeSet::new(),
            removed_bitmaps: BTreeSet::new(),
            draw_sources: crate::hasher::map(),
            next_draw_source: 0,
            draw_source_revisions: crate::hasher::map(),
            pose_surfaces: crate::hasher::map(),
            pose_sync: None,
            pose_revisions: crate::hasher::map(),
            pose_pixels: crate::hasher::map(),
            draw_textures: crate::hasher::map(),
            released_draw_textures: Vec::new(),
            device_requests: Vec::new(),
            device_present: false,
            host_draws_lists: false,
        }
    }
}

impl Scene {
    /// Monotonic counter bumped by every change to the tree's structure:
    /// window/layer creation and removal, sibling order, parenting, the
    /// geometry and draw properties the projection reads, and bitmap
    /// creation, removal and resize. The projection compares it across frames
    /// to skip an unchanged rebuild; a bitmap content change does not touch
    /// it. [`Scene::set_bitmap_clean`] deliberately does not bump: clearing a
    /// renderer-internal dirty flag is not a scene change.
    pub fn structure_revision(&self) -> u64 {
        self.structure_revision
    }

    /// Monotonic counter bumped by every bitmap content change, including a
    /// resize; a change to the layer tree does not move it. The subtree-cache
    /// pass compares it (with [`Scene::structure_revision`]) to decide
    /// whether any composited content can be stale.
    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    /// Whether the scene changed since the last presented frame.
    ///
    /// A change that can alter the picture sets the flag, so a frame with
    /// nothing to show is not drawn again. The flag is cleared only after a
    /// frame the display accepted: a frame that was skipped leaves the
    /// previous frame's content on screen, and the change must be drawn
    /// again.
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// Record that the scene changed.
    ///
    /// The engine calls this for a change it made outside the scene, and
    /// the scene calls it for a change that does not move a revision.
    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Clear the change flag.
    ///
    /// Only the engine clears it, and only after a frame the display
    /// accepted.
    pub(crate) fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    /// Bump [`Scene::structure_revision`]. Over-approximating (bumping on a
    /// `*_mut` accessor that ends up not writing) is safe: it only costs a
    /// resync.
    fn touch_structure(&mut self) {
        self.structure_revision = self.structure_revision.wrapping_add(1);
        self.mark_dirty();
    }

    /// Bump [`Scene::content_revision`].
    fn touch_content(&mut self) {
        self.content_revision = self.content_revision.wrapping_add(1);
        self.mark_dirty();
    }

    /// Create a window and return its new id. Starts visible, fully opaque
    /// and without a primary layer (the first layer added becomes primary).
    pub fn add_window(&mut self, title: impl Into<String>, inner_size: (u32, u32)) -> u32 {
        let id = self.next_window;
        self.next_window += 1;
        self.window_index.insert(id, self.windows.len());
        self.windows.push(WindowState {
            id,
            title: title.into(),
            inner_size,
            visible: true,
            opacity: 1.0,
            primary_layer: None,
            focused_layer: None,
            focus_domains: Vec::new(),
            domain_focus: map(),
            layers: Vec::new(),
        });
        self.touch_structure();
        id
    }

    /// Look up a window by id. Uses the id→index map, falling back to a
    /// linear scan if callers edited [`Scene::windows`] directly.
    pub fn window(&self, id: u32) -> Option<&WindowState> {
        if let Some(index) = self.window_index.get(&id).copied()
            && let Some(window) = self.windows.get(index)
            && window.id == id
        {
            return Some(window);
        }
        self.windows.iter().find(|w| w.id == id)
    }

    /// Mutably look up a window by id, bumping [`Scene::structure_revision`].
    /// A window mutation can change the root render order, so the subtree
    /// caches of its layers are marked stale.
    pub fn window_mut(&mut self, id: u32) -> Option<&mut WindowState> {
        self.invalidate_window_cache(id);
        self.touch_structure();
        let index = self
            .window_index
            .get(&id)
            .copied()
            .filter(|&index| self.windows.get(index).is_some_and(|w| w.id == id));
        match index {
            Some(index) => self.windows.get_mut(index),
            None => self.windows.iter_mut().find(|w| w.id == id),
        }
    }

    /// Move a window to the front of the draw order.
    ///
    /// The scene draws its windows in the order it holds them and the last
    /// one is the front-most, so showing a window moves it to the end: the
    /// front window both draws on top and owns the pointer.
    ///
    /// Returns true when the window was present.
    pub fn bring_window_to_front(&mut self, id: u32) -> bool {
        let Some(index) = self.windows.iter().position(|window| window.id == id) else {
            return false;
        };
        if index + 1 == self.windows.len() {
            return true;
        }
        let window = self.windows.remove(index);
        self.windows.push(window);
        self.window_index.clear();
        for (index, window) in self.windows.iter().enumerate() {
            self.window_index.insert(window.id, index);
        }
        self.touch_structure();
        true
    }

    /// Remove a window record; the window's layers survive until their own
    /// script objects are finalized.
    ///
    /// The native window teardown unregisters the window, releases the draw
    /// device and invalidates **only** the objects the script registered
    /// through `Window.add`; the primary-layer detach is not performed. A
    /// layer's native instance belongs to its **script object**, so the
    /// window's death does not take the layers with it: each layer is torn
    /// down by its own `Invalidate`.
    ///
    /// The surviving layer records are inert: with the window record gone they
    /// are in no window's draw order (`Scene::window_layer_order` returns an
    /// empty list for a missing window), so they are not drawn, not hit-tested
    /// and not focused. Each record — with the bitmap and the font it owns —
    /// is released by [`Scene::remove_layer`] when its own script object is
    /// finalized, so a layer finalizer still finds a live record.
    ///
    /// Returns true when the window was present.
    pub fn remove_window(&mut self, id: u32) -> bool {
        if self.window(id).is_none() {
            return false;
        }
        self.windows.retain(|window| window.id != id);
        self.window_index.clear();
        for (index, window) in self.windows.iter().enumerate() {
            self.window_index.insert(window.id, index);
        }
        self.touch_structure();
        true
    }

    /// Add a layer. `parent == None` attaches to the window directly.
    pub fn add_layer(&mut self, window: u32, parent: Option<u32>) -> u32 {
        let id = self.add_detached_layer();
        self.attach_layer(id, window, parent);
        id
    }

    /// Allocate a layer with the default state (default rect, no owner,
    /// manager or parent) but leave it detached from
    /// every window, parent and focus domain. [`Scene::attach_layer`] is the
    /// later `Construct` join.
    ///
    /// A detached layer is reachable through [`Scene::layer`] and
    /// [`Scene::layers`], so its properties can be read and written, but it
    /// is not in any `window.layers` list or child list, so it is not
    /// rendered, hit-tested or focus-searched until it is attached.
    pub fn add_detached_layer(&mut self) -> u32 {
        let id = self.next_layer;
        self.next_layer += 1;
        self.layer_index.insert(id, self.layers.len());
        self.layers.push(Self::detached_layer_state(id));
        self.touch_structure();
        id
    }

    /// The field initializers a freshly allocated layer is born with. The
    /// rect and main image are completed by the caller.
    fn detached_layer_state(id: u32) -> LayerState {
        LayerState {
            id,
            // No window yet; [`Scene::attach_layer`] assigns the real one.
            // `u32::MAX` cannot be a window id (`next_window` counts up from
            // 0), so window-scoped lookups never match a detached layer.
            window: u32::MAX,
            parent: None,
            domain: id,
            children: Vec::new(),
            bitmap: None,
            rect: Rect::default(),
            visible: false,
            opacity: 1.0,
            blend: BlendMode::SourceOver,
            z_order: 0,
            image_left: 0,
            image_top: 0,
            image_width: 0,
            image_height: 0,
            province: None,
            province_width: 0,
            province_height: 0,
            // The constructor's threshold; the screen root lowers it to zero
            // when it joins a window.
            hit_threshold: 16,
            hit_type: 0,
            hit_test_accepted: true,
            cursor: 0,
            face: 128,
            clip: None,
            hold_alpha: false,
            focusable: false,
            join_focus_chain: true,
            focus_work: None,
            enabled: true,
            name: String::new(),
            attention_left: 0,
            attention_top: 0,
            use_attention: false,
            cached: false,
            cache_enabled_count: 0,
            cache_bitmap: None,
            cache_content: None,
            transition_self: None,
            effect: None,
            draws: Vec::new(),
            pose_clear: None,
            content_region: None,
            hint: String::new(),
            show_parent_hint: false,
            ignore_hint_sensing: false,
            ime_mode: 0,
            // Transparent white, the neutral/transparent colour initializer,
            // encoded `0xAARRGGBB`.
            neutral_color: 0x00ff_ffff,
            absolute_order_mode: false,
            call_on_paint: false,
            image_modified: false,
            font_id: None,
            is_primary: false,
            pending_paint: false,
            shutdown: false,
        }
    }

    /// Attach a layer allocated by [`Scene::add_detached_layer`] to `window`
    /// and `parent`, assigning its focus domain and primary slot. An unknown
    /// id is ignored.
    pub fn attach_layer(&mut self, id: u32, window: u32, parent: Option<u32>) {
        if self.layer(id).is_none() {
            return;
        }
        // A parent belongs to the same window; invalid/cross-window ids fall
        // back to a window-attached layer rather than creating an unreachable
        // subtree.
        let parent = parent.filter(|parent_id| {
            self.layer(*parent_id)
                .is_some_and(|layer| layer.window == window)
        });
        let primary = self.window(window).and_then(|w| w.primary_layer).is_none();
        // A parentless layer founds its own focus domain; a child inherits its
        // parent's. The domain id is the founding root's own layer id, so
        // `id == domain` identifies it.
        let domain = parent
            .and_then(|parent| self.layer(parent).map(|layer| layer.domain))
            .unwrap_or(id);
        if let Some(layer) = self.layer_mut(id) {
            layer.window = window;
            layer.parent = parent;
            layer.domain = domain;
        }
        // First layer of a window becomes its primary layer, which is forced
        // visible (a new layer otherwise defaults to hidden).
        if primary {
            if let Some(w) = self.window_mut(window) {
                w.primary_layer = Some(id);
            }
            if let Some(l) = self.layer_mut(id) {
                l.is_primary = true;
                l.visible = true;
                // The screen root takes every pixel: a zero threshold makes
                // the hit test accept the point without reading the image's
                // alpha, so a click that misses every layer above lands on
                // the root.
                l.hit_threshold = 0;
            }
        }
        // A new child is appended at the front-most slot.
        self.assign_front_order(id);
        match parent {
            Some(p) => {
                if let Some(l) = self.layer_mut(p) {
                    l.children.push(id);
                }
            }
            None => {
                if let Some(w) = self.window_mut(window) {
                    w.layers.push(id);
                    // Register the new manager at the end of the window's list.
                    w.focus_domains.push(domain);
                    w.sync_focused_layer();
                }
            }
        }
        self.touch_structure();
    }

    /// Give `id` the sort key of the front-most slot among its current
    /// siblings: one past the largest sibling key, or zero for the first
    /// child. Call it after the layer's parent/window is set but before the
    /// layer is pushed into the sibling list, so the layer itself does not
    /// contribute a stale key.
    pub fn assign_front_order(&mut self, id: u32) {
        let Some(layer) = self.layer(id) else {
            return;
        };
        let parent = layer.parent;
        let window = layer.window;
        let last = match parent {
            Some(parent) => self.layer(parent).and_then(|parent| {
                parent
                    .children
                    .iter()
                    .filter_map(|child| self.layer(*child).map(|child| child.z_order))
                    .max()
            }),
            None => self.window(window).and_then(|window| {
                window
                    .layers
                    .iter()
                    .filter_map(|child| self.layer(*child).map(|child| child.z_order))
                    .max()
            }),
        };
        if let Some(layer) = self.layer_mut(id) {
            layer.z_order = last.map_or(0, |last| last.saturating_add(1));
        }
    }

    /// The rectangle that clips `id`'s subtree.
    ///
    /// A primary layer is the screen-sized draw target. A first layer created
    /// by script starts with the default 32x32 rect (or 0x0 for a direct scene
    /// layer), but the window's primary layer must clip like the window
    /// client; only an explicitly resized primary keeps its own size.
    /// Every other layer clips to its own rect.
    pub fn clipping_rect(&self, id: u32) -> Option<Rect> {
        let layer = self.layer(id)?;
        let rect = layer.rect;
        if layer.is_primary && (rect.w == 0 || rect.h == 0 || (rect.w == 32 && rect.h == 32)) {
            let (width, height) = self.window(layer.window)?.inner_size;
            return Some(Rect::new(rect.x, rect.y, width, height));
        }
        Some(rect)
    }

    /// The sibling list that contains `id`: the parent's `children`, or the
    /// window's root list for a parentless layer.
    fn sibling_ids(&self, id: u32) -> Option<Vec<u32>> {
        let layer = self.layer(id)?;
        match layer.parent {
            Some(parent) => self.layer(parent).map(|parent| parent.children.clone()),
            None => self
                .window(layer.window)
                .map(|window| window.layers.clone()),
        }
    }

    /// The position of `id` in its sibling list.
    pub fn sibling_position(&self, id: u32) -> Option<usize> {
        self.sibling_ids(id)?
            .iter()
            .position(|&sibling| sibling == id)
    }

    /// The sibling position, or `0` for a parentless layer.
    pub fn order_index(&self, id: u32) -> Option<i32> {
        let layer = self.layer(id)?;
        if layer.parent.is_none() {
            return Some(0);
        }
        self.sibling_position(id)
            .map(|position| position.min(i32::MAX as usize) as i32)
    }

    /// The stored absolute index while the parent is in absolute order mode,
    /// otherwise the sibling position. A parentless layer reports `0`.
    pub fn absolute_order_index(&self, id: u32) -> Option<i32> {
        let layer = self.layer(id)?;
        let Some(parent) = layer.parent else {
            return Some(0);
        };
        if self.layer(parent)?.absolute_order_mode {
            Some(layer.z_order)
        } else {
            self.sibling_position(id)
                .map(|position| position.min(i32::MAX as usize) as i32)
        }
    }

    /// Switching the child list into absolute mode seeds every child's
    /// absolute index from its current sibling position. Switching out
    /// renumbers the children back to their positions so the relative order is
    /// explicit. Returns `true` when the mode changed.
    pub fn set_absolute_order_mode(&mut self, id: u32, enabled: bool) -> bool {
        let Some(layer) = self.layer(id) else {
            return false;
        };
        if layer.absolute_order_mode == enabled {
            return false;
        }
        if let Some(layer) = self.layer_mut(id) {
            layer.absolute_order_mode = enabled;
        }
        let children = self
            .layer(id)
            .map(|layer| layer.children.clone())
            .unwrap_or_default();
        for (position, child) in children.iter().enumerate() {
            if let Some(child) = self.layer_mut(*child) {
                child.z_order = position.min(i32::MAX as usize) as i32;
            }
        }
        self.touch_structure();
        true
    }

    /// Require a parent, turn the parent's absolute order mode on, insert the
    /// layer at the position selected by the requested absolute index, then
    /// store that index. The insertion point is the first sibling whose
    /// absolute index is not less than the requested value, compensating for
    /// the removed layer when it moves forward.
    ///
    /// The layer keeps its place in the tree; only its draw position changes.
    ///
    /// # Errors
    ///
    /// The message names the reason the move was refused: the layer no longer
    /// exists, it has no parent (the primary layer and a siblingless layer
    /// cannot be moved), or the sibling list no longer holds it. The scene is
    /// left unchanged when the move is refused.
    pub fn set_absolute_order_index(&mut self, id: u32, absolute: i32) -> Result<(), String> {
        let Some(layer) = self.layer(id) else {
            return Err("Layer: layer no longer exists".to_string());
        };
        let Some(parent) = layer.parent else {
            return Err(
                "Layer.absolute: cannot move the primary layer or a siblingless layer".to_string(),
            );
        };
        if !self
            .layer(parent)
            .is_some_and(|parent| parent.absolute_order_mode)
        {
            self.set_absolute_order_mode(parent, true);
        }
        let from = self
            .sibling_position(id)
            .ok_or_else(|| "Layer.absolute: the sibling no longer exists".to_string())?;
        let mut to = self
            .layer(parent)
            .map(|parent| {
                parent
                    .children
                    .iter()
                    .position(|&child| {
                        self.layer(child).map_or(0, |child| child.z_order) >= absolute
                    })
                    .unwrap_or(parent.children.len())
            })
            .ok_or_else(|| "Layer.absolute: this layer has no parent".to_string())?;
        if from < to {
            to = to.saturating_sub(1);
        }
        // The parent's own contribution does not move: what moved is the
        // child's position, and the child's contribution is what the
        // parent's signature holds. The parent's subtree content changes,
        // and the parent's cache is recomposited because of the child's
        // contribution.
        let Some(parent_layer) = self.layer_mut_untracked(parent) else {
            return Err("Layer.absolute: this layer has no parent".to_string());
        };
        parent_layer.children.retain(|&child| child != id);
        let to = to.min(parent_layer.children.len());
        parent_layer.children.insert(to, id);
        if let Some(layer) = self.layer_mut(id) {
            layer.z_order = absolute;
        }
        self.touch_structure();
        Ok(())
    }

    /// Require a parent, leave absolute order mode, clamp the requested
    /// position to the sibling range, move the layer there, and renumber the
    /// siblings so the relative order index equals the draw position.
    ///
    /// The requested position is clamped to the sibling range; it is never an
    /// error to ask for a position outside it.
    ///
    /// # Errors
    ///
    /// The message names the reason the move was refused: the layer no longer
    /// exists, it has no parent (the primary layer and a siblingless layer
    /// cannot be moved), or the parent no longer holds the layer. The scene is
    /// left unchanged when the move is refused.
    pub fn set_order_index(&mut self, id: u32, order: i32) -> Result<(), String> {
        let Some(layer) = self.layer(id) else {
            return Err("Layer: layer no longer exists".to_string());
        };
        let Some(parent) = layer.parent else {
            return Err(
                "Layer.order: cannot move the primary layer or a siblingless layer".to_string(),
            );
        };
        self.set_absolute_order_mode(parent, false);
        let count = self
            .layer(parent)
            .map(|parent| parent.children.len())
            .unwrap_or(0);
        let max = count.saturating_sub(1).min(i32::MAX as usize) as i32;
        let index = order.clamp(0, max);
        let index = index as usize;
        let Some(parent_layer) = self.layer_mut(parent) else {
            return Err("Layer.order: this layer has no parent".to_string());
        };
        parent_layer.children.retain(|&child| child != id);
        let index = index.min(parent_layer.children.len());
        parent_layer.children.insert(index, id);
        self.renumber_siblings(id);
        self.touch_structure();
        Ok(())
    }

    /// Renumber the sibling list that contains `id` to its current positions,
    /// so `z_order` is the relative draw order for every sibling.
    pub fn renumber_siblings(&mut self, id: u32) {
        let Some(ids) = self.sibling_ids(id) else {
            return;
        };
        for (position, sibling) in ids.iter().enumerate() {
            if let Some(layer) = self.layer_mut(*sibling) {
                layer.z_order = position.min(i32::MAX as usize) as i32;
            }
        }
        self.touch_structure();
    }

    /// Look up a layer by id. Uses the id→index map, falling back to a
    /// linear scan if callers edited [`Scene::layers`] directly.
    pub fn layer(&self, id: u32) -> Option<&LayerState> {
        let index = self.layer_position(id)?;
        self.layers.get(index)
    }

    /// The index of the layer `id` names, or `None` when there is none.
    ///
    /// The id→index map answers the common case; a caller that edited
    /// [`Scene::layers`] directly is answered by a linear scan.
    fn layer_position(&self, id: u32) -> Option<usize> {
        if let Some(index) = self.layer_index.get(&id).copied()
            && let Some(layer) = self.layers.get(index)
            && layer.id == id
        {
            return Some(index);
        }
        self.layers.iter().position(|l| l.id == id)
    }

    /// Whether `id` is the primary layer of its window (the root layer the
    /// script sees as `window.primaryLayer` and whose MainImage is the
    /// window's screen buffer).
    pub fn is_primary_layer(&self, id: u32) -> bool {
        let Some(layer) = self.layer(id) else {
            return false;
        };
        self.window(layer.window)
            .is_some_and(|window| window.primary_layer == Some(id))
    }

    /// Mark every layer of `window` as changed: a window mutation can change
    /// the root render order, so the layers it holds contribute differently
    /// to every composite that holds them.
    fn invalidate_window_cache(&mut self, window: u32) {
        let ids: Vec<u32> = self
            .layers
            .iter()
            .filter(|layer| layer.window == window)
            .map(|layer| layer.id)
            .collect();
        for id in ids {
            self.mark_layer_changed(id);
        }
    }

    /// Mark the layer's own contribution as changed: the whole rectangle the
    /// layer draws into has to be reconstructed.
    ///
    /// The layer's ancestors hold the layer's contribution in their own
    /// regions, so they are marked with it; they need no mark of their own.
    pub(crate) fn mark_layer_changed(&mut self, id: u32) {
        let Some(layer) = self.layer(id) else {
            return;
        };
        let area = Rect::new(0, 0, layer.rect.w, layer.rect.h);
        self.extend_layer_region(id, area, ChangeScope::Layer);
    }

    /// Mark the layer's own contribution as changed and record that the
    /// content changed.
    ///
    /// The marking alone says what has to be reconstructed; the revision
    /// says that the cached layers are to be revisited and the frame is to
    /// be drawn again. A caller that changes a layer through the accessors
    /// (`Scene::update_layer`, `Scene::layer_mut`) gets both.
    pub fn invalidate_layer_content(&mut self, id: u32) {
        self.mark_layer_changed(id);
        self.touch_content();
    }

    /// Extend the region of `id` — and of every ancestor above it — with
    /// `area`, the rectangle in `id`'s own coordinate space.
    ///
    /// The region of a layer is the part of its own composited content that
    /// is not current. A change to the layer marks its own region, and the
    /// ancestors hold the layer's contribution, so the same rectangle travels
    /// up the chain, converted into each ancestor's space on the way.
    ///
    /// A layer contributes nothing outside its own rectangle, so the
    /// rectangle is clipped to it as it travels. The ancestors are marked
    /// only while the layer is visible: a hidden layer contributes nothing
    /// to the composite of its ancestors.
    fn extend_layer_region(&mut self, id: u32, area: Rect, scope: ChangeScope) {
        let visible = self.layer(id).is_some_and(|layer| layer.visible);
        self.extend_region_chain(id, area, visible, scope);
    }

    /// Walk the chain from `id` up to the root, marking every layer on it
    /// with `area`.
    ///
    /// `area` is in `id`'s own coordinate space, and it is converted into
    /// each ancestor's space on the way. `visible` says whether the
    /// ancestors are marked at all.
    fn extend_region_chain(&mut self, id: u32, area: Rect, visible: bool, scope: ChangeScope) {
        // The chain from `id` up to the root, with the offset of every layer
        // inside its parent.
        let mut chain: Vec<(u32, i32, i32)> = Vec::new();
        let mut current = Some(id);
        let mut steps = 0usize;
        while let Some(cid) = current {
            let Some(layer) = self.layer(cid) else {
                break;
            };
            chain.push((cid, layer.rect.x, layer.rect.y));
            current = layer.parent;
            steps += 1;
            if steps > self.layers.len() {
                break;
            }
        }
        let mut area = area;
        for index in 0..chain.len() {
            if index > 0 {
                if !visible {
                    // The layer contributes nothing to the ancestors while it
                    // is hidden.
                    break;
                }
                // The rectangle is in the child's space; the parent's space
                // holds it at the child's offset.
                let (_, offset_x, offset_y) = chain[index - 1];
                area = area.offset(offset_x, offset_y);
            }
            let (cid, _, _) = chain[index];
            let Some(layer) = self.layer(cid) else {
                break;
            };
            // A layer keeps a region only while its caching is enabled. The
            // change travels to the ancestors whatever the layers in between
            // keep. A change to the pixels a layer draws is a change to the
            // content every layer above it holds, so those keep their region
            // whether they cache or not.
            // The region belongs to the layer's own cached content: it marks
            // the part of that content a change makes stale. A layer that
            // holds neither a composited content nor a cache has nothing to
            // reconstruct, so it keeps no region, and a region left from when
            // it had one is stale: the composite would reconstruct that part
            // alone and leave the rest of the content as it was.
            //
            // The cache count is the transition's consumer count: the
            // recalculation region is kept while the caching is enabled, and
            // the transition holds the count for as long as it runs. The
            // content is the other half of the test: a layer that never ran a
            // transition still holds a composited content, and clearing its
            // region left the composite reconstructing a part of it and
            // leaving the rest stale.
            let keeps_region = scope == ChangeScope::Content
                || layer.cache_content.is_some()
                || layer.cache_enabled_count != 0;
            let own = Rect::new(0, 0, layer.rect.w, layer.rect.h);
            let Some(clipped) = area.intersection(&own) else {
                // The rectangle left the layer's own area: the rest of the
                // chain holds nothing of it.
                break;
            };
            if let Some(layer) = self.layer_mut_untracked(cid) {
                if keeps_region {
                    layer.content_region = Some(match layer.content_region {
                        Some(current) => current.union(&clipped),
                        None => clipped,
                    });
                } else {
                    // A layer that does not cache keeps no region at all, so a
                    // region left from when it did cache is stale: the
                    // composite would reconstruct that part alone and leave
                    // the rest of the content as it was.
                    layer.content_region = None;
                }
            }
            area = clipped;
        }
    }

    /// The region of the layer's own composited content that must be
    /// reconstructed, in the layer's own coordinate space.
    pub fn layer_content_region(&self, id: u32) -> Option<Rect> {
        self.layer(id).and_then(|layer| layer.content_region)
    }

    /// Take the layer's content region: the composite consumed it, so the
    /// content it wrote is current.
    pub fn take_layer_content_region(&mut self, id: u32) -> Option<Rect> {
        self.layer_mut_untracked(id)
            .and_then(|layer| layer.content_region.take())
    }

    /// Mutably look up a layer by id, bumping [`Scene::structure_revision`].
    /// The layer's subtree cache and every caching ancestor's are marked stale.
    pub fn layer_mut(&mut self, id: u32) -> Option<&mut LayerState> {
        self.mark_layer_changed(id);
        self.touch_structure();
        self.layer_mut_untracked(id)
    }

    /// Arm or disarm the layer's pending-paint flag: the marker the frame's
    /// paint dispatch reads to fire the layer's `onPaint` handler.
    ///
    /// The flag is not what the layer draws, so it advances neither the
    /// layer's contribution to a composite nor the tree's shape. The drawing
    /// the handler does moves the images, and the images are what a
    /// composite sees.
    ///
    /// Returns `false` when the layer is gone.
    pub fn set_layer_pending_paint(&mut self, id: u32, pending: bool) -> bool {
        let Some(layer) = self.layer_mut_untracked(id) else {
            return false;
        };
        layer.pending_paint = pending;
        true
    }

    /// Set a layer's script-visible `imageModified` flag without
    /// invalidating its cached subtree or the structure revision.
    ///
    /// The layer's image content changed, not its tree shape; the bitmap's own
    /// dirty flag drives the texture upload, so a full reprojection would only
    /// repeat work the upload already covers.
    pub fn mark_layer_image_modified(&mut self, id: u32) {
        if let Some(layer) = self.layer_mut_untracked(id) {
            layer.image_modified = true;
        }
    }

    /// Set the offset a layer holds inside its parent: the layer moves, the
    /// content it draws does not.
    ///
    /// The parent holds the layer's contribution at the layer's offset, so
    /// the parent's region comes to cover both the place the layer leaves and
    /// the place it takes. The layer's own content is a rectangle of the
    /// layer's own size in the layer's own space, so the move leaves it
    /// current: a composite of the parent that finds it current draws it at
    /// its new offset instead of reconstructing it.
    ///
    /// Bumps [`Scene::structure_revision`] because the projection reads the
    /// offset. Returns `Some(false)` when the layer is already at that offset,
    /// so a move to the place the layer already holds is free, and `None` when
    /// the layer is absent.
    pub fn set_layer_offset(&mut self, id: u32, left: i32, top: i32) -> Option<bool> {
        let layer = self.layer(id)?;
        let before = layer.rect;
        if before.x == left && before.y == top {
            return Some(false);
        }
        let (parent, visible) = (layer.parent, layer.visible);
        if let Some(layer) = self.layer_mut_untracked(id) {
            layer.rect.x = left;
            layer.rect.y = top;
        }
        if let Some(parent) = parent {
            let old_at = Rect::new(0, 0, before.w, before.h).offset(before.x, before.y);
            let new_at = Rect::new(0, 0, before.w, before.h).offset(left, top);
            self.extend_region_chain(parent, old_at.union(&new_at), visible, ChangeScope::Layer);
        }
        self.touch_structure();
        Some(true)
    }

    /// Apply `f` to a layer and invalidate only when `f` reports a change.
    ///
    /// `f` returns true when it actually mutated the layer. Only then is the
    /// layer's content — and every caching ancestor's, which holds that
    /// content — marked stale and [`Scene::structure_revision`] bumped; an
    /// unchanged write touches neither, so a property setter that receives
    /// its current value is free. Returns `None` when the layer is absent,
    /// which lets a caller distinguish a missing layer from a no-op write.
    ///
    /// The property write is guarded by comparing the requested value with
    /// the stored one before it invalidates.
    ///
    /// The write is the content the layer draws, not the place it is drawn
    /// at: a layer that moves is placed through [`Scene::set_layer_offset`],
    /// which marks the parent and leaves the layer's own content alone.
    pub fn update_layer(
        &mut self,
        id: u32,
        f: impl FnOnce(&mut LayerState) -> bool,
    ) -> Option<bool> {
        let changed = f(self.layer_mut_untracked(id)?);
        if changed {
            self.mark_layer_changed(id);
            self.touch_structure();
        }
        Some(changed)
    }

    /// Mutably look up a layer by id without marking any subtree cache
    /// stale. Used for cache bookkeeping that is not a content change.
    pub(crate) fn layer_mut_untracked(&mut self, id: u32) -> Option<&mut LayerState> {
        let index = self
            .layer_index
            .get(&id)
            .copied()
            .filter(|&index| self.layers.get(index).is_some_and(|l| l.id == id));
        match index {
            Some(index) => self.layers.get_mut(index),
            None => self.layers.iter_mut().find(|l| l.id == id),
        }
    }

    // ------------------------------------------------------------------
    // Layer MainImage / ProvinceImage raw-pixel access
    //
    // The layer's MainImage and ProvinceImage scan-line pointers are exposed
    // as integer addresses. The buffers are heap allocations replaced
    // wholesale on a resize, so a returned address stays valid until the
    // next resize of the same image (or until the layer/bitmap is dropped).
    // The VM is single-threaded, so a raw pointer stays usable for that
    // time. All access goes through the safe slice closures below;
    // producing the address is the single boundary.
    // ------------------------------------------------------------------

    /// Bytes per row of the layer's MainImage (RGBA8 → `width * 4`), or 0
    /// when the layer has no image.
    pub fn main_image_pitch(&self, layer_id: u32) -> u32 {
        let Some(bitmap_id) = self.layer(layer_id).and_then(|l| l.bitmap) else {
            return 0;
        };
        self.bitmap(bitmap_id)
            .map_or(0, |b| b.width.saturating_mul(4))
    }

    /// Bytes per row of the layer's ProvinceImage (`width` bytes, 8bpp), or 0
    /// when absent.
    pub fn province_image_pitch(&self, layer_id: u32) -> u32 {
        let Some(layer) = self.layer(layer_id) else {
            return 0;
        };
        if layer.province.is_none() {
            return 0;
        }
        layer.province_width
    }

    /// Address of the layer's MainImage pixel buffer, or 0 when absent or
    /// when the bitmap declares pixels it does not hold.
    pub fn main_image_pixel_buffer(&self, layer_id: u32) -> usize {
        let Some(bitmap_id) = self.layer(layer_id).and_then(|l| l.bitmap) else {
            return 0;
        };
        self.bitmap(bitmap_id).map_or(0, |bitmap| {
            if bitmap_holds_pixels(bitmap) {
                bitmap.rgba.as_ptr() as usize
            } else {
                0
            }
        })
    }

    /// Address of the layer's MainImage pixel buffer for writing, marking the
    /// bitmap dirty (the layer's `imageModified` flag is set). 0 when absent
    /// or when the bitmap declares pixels it does not hold.
    pub fn main_image_pixel_buffer_for_write(&mut self, layer_id: u32) -> usize {
        let Some(bitmap_id) = self.layer(layer_id).and_then(|l| l.bitmap) else {
            return 0;
        };
        let Some(bitmap) = self.bitmap_mut(bitmap_id) else {
            return 0;
        };
        if !bitmap_holds_pixels(bitmap) {
            return 0;
        }
        bitmap.mark_dirty();
        bitmap.rgba.as_mut_ptr() as usize
    }

    /// Address of the layer's ProvinceImage pixel buffer, or 0 when absent.
    pub fn province_image_pixel_buffer(&self, layer_id: u32) -> usize {
        self.layer(layer_id)
            .and_then(|l| l.province.as_deref())
            .filter(|plane| !plane.is_empty())
            .map_or(0, |p| p.as_ptr() as usize)
    }

    /// Address of the layer's ProvinceImage pixel buffer for writing,
    /// allocating the plane first. Marks the image modified.
    pub fn province_image_pixel_buffer_for_write(&mut self, layer_id: u32) -> usize {
        self.allocate_province_image(layer_id);
        let Some(layer) = self.layer_mut(layer_id) else {
            return 0;
        };
        if layer.province.is_none() {
            return 0;
        }
        layer.image_modified = true;
        layer
            .province
            .as_deref_mut()
            .filter(|plane| !plane.is_empty())
            .map_or(0, |p| p.as_mut_ptr() as usize)
    }

    /// Safe read access to the layer's MainImage RGBA pixels. Returns `None`
    /// when the layer or its image is absent.
    pub fn with_main_image_pixels<R>(
        &self,
        layer_id: u32,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Option<R> {
        let bitmap_id = self.layer(layer_id)?.bitmap?;
        self.bitmap(bitmap_id).map(|b| f(&b.rgba))
    }

    /// Safe write access to the layer's MainImage RGBA pixels; marks the
    /// bitmap dirty. Returns `None` when the layer or its image is absent.
    pub fn with_main_image_pixels_mut<R>(
        &mut self,
        layer_id: u32,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Option<R> {
        let bitmap_id = self.layer(layer_id)?.bitmap?;
        let bitmap = self.bitmap_mut(bitmap_id)?;
        bitmap.mark_dirty();
        Some(f(&mut bitmap.rgba))
    }

    /// Safe read access to the layer's ProvinceImage plane. Returns `None`
    /// when the layer or its province plane is absent.
    pub fn with_province_pixels<R>(&self, layer_id: u32, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let layer = self.layer(layer_id)?;
        layer.province.as_deref().map(f)
    }

    /// Safe write access to the layer's ProvinceImage plane; marks the image
    /// modified. Returns `None` when the layer or its province plane is
    /// absent.
    pub fn with_province_pixels_mut<R>(
        &mut self,
        layer_id: u32,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Option<R> {
        let layer = self.layer_mut(layer_id)?;
        layer.image_modified = true;
        layer.province.as_deref_mut().map(f)
    }

    /// Size the province plane from the MainImage (or the layer rect when
    /// there is no MainImage) and fill the new area with 0.
    pub fn allocate_province_image(&mut self, layer_id: u32) {
        let (w, h) = {
            let Some(layer) = self.layer(layer_id) else {
                return;
            };
            match layer.bitmap.and_then(|id| self.bitmap(id)) {
                Some(bitmap) => (bitmap.width, bitmap.height),
                None => (layer.rect.w, layer.rect.h),
            }
        };
        self.resize_province_image(layer_id, w, h);
    }

    /// Resize the province plane, preserving the overlapping top-left region
    /// and filling the expansion with 0. A 0-sized province is clamped to 1x1.
    pub fn resize_province_image(&mut self, layer_id: u32, w: u32, h: u32) {
        let w = w.max(1);
        let h = h.max(1);
        let Some(layer) = self.layer_mut(layer_id) else {
            return;
        };
        if layer.province.is_some() && layer.province_width == w && layer.province_height == h {
            return;
        }
        let old_w = layer.province_width;
        let old_h = layer.province_height;
        let Some(bytes) = (w as usize).checked_mul(h as usize) else {
            return;
        };
        // A plane this large is structurally impossible to allocate; leave
        // the existing plane untouched rather than panicking.
        let mut raw = Vec::new();
        if raw.try_reserve_exact(bytes).is_err() {
            return;
        }
        raw.resize(bytes, 0);
        let mut buf = raw.into_boxed_slice();
        if let Some(old) = layer.province.take() {
            let copy_w = old_w.min(w) as usize;
            let copy_h = old_h.min(h) as usize;
            for y in 0..copy_h {
                let src = &old[y * old_w as usize..y * old_w as usize + copy_w];
                let dst = &mut buf[y * w as usize..y * w as usize + copy_w];
                dst.copy_from_slice(src);
            }
        }
        layer.province = Some(buf);
        layer.province_width = w;
        layer.province_height = h;
        layer.image_modified = true;
    }

    /// Drop the province plane.
    pub fn deallocate_province_image(&mut self, layer_id: u32) {
        if let Some(layer) = self.layer_mut(layer_id)
            && layer.province.take().is_some()
        {
            layer.province_width = 0;
            layer.province_height = 0;
            layer.image_modified = true;
        }
    }

    /// Give the layer a main image of its rectangle's size when it has none.
    ///
    /// The image is filled with the layer's neutral colour, the image
    /// offset is cleared and the clip rectangle is reset. A layer that
    /// already holds an image keeps it.
    ///
    /// Returns whether the layer holds an image afterwards.
    pub fn allocate_layer_image(&mut self, layer_id: u32) -> bool {
        let Some(layer) = self.layer(layer_id) else {
            return false;
        };
        if layer.bitmap.is_some() {
            return true;
        }
        let (w, h) = (layer.rect.w, layer.rect.h);
        let fill = argb_to_rgba(layer.neutral_color);
        if !self.allocate_layer_bitmap(layer_id, w, h, fill) {
            return false;
        }
        self.sync_layer_image(layer_id);
        true
    }

    /// Drop the main image, so the layer carries no pixels.
    ///
    /// The container layer types — the binder, the effect and the filter
    /// types — hold no image at all, and a layer whose image is gone reports
    /// an image size of zero and no clip rectangle. The province plane goes
    /// with it, because a plane without an image has nothing to mask.
    ///
    /// Returns whether the layer held an image to drop.
    pub fn deallocate_layer_image(&mut self, layer_id: u32) -> bool {
        let Some(layer) = self.layer_mut(layer_id) else {
            return false;
        };
        let Some(bitmap_id) = layer.bitmap.take() else {
            return false;
        };
        layer.image_left = 0;
        layer.image_top = 0;
        layer.image_width = 0;
        layer.image_height = 0;
        layer.clip = None;
        layer.image_modified = true;
        self.deallocate_province_image(layer_id);
        self.remove_bitmap(bitmap_id);
        true
    }

    /// 0 when the plane is absent or the coordinate is outside it.
    ///
    /// A plane shorter than the size it declares reads as 0 and reports the
    /// inconsistency.
    pub fn province_pixel(&self, layer_id: u32, x: i32, y: i32) -> i32 {
        let Some(layer) = self.layer(layer_id) else {
            return 0;
        };
        let Some(buf) = layer.province.as_deref() else {
            return 0;
        };
        let Ok(px) = u32::try_from(x) else {
            return 0;
        };
        let Ok(py) = u32::try_from(y) else {
            return 0;
        };
        if px >= layer.province_width || py >= layer.province_height {
            return 0;
        }
        match plane_offset(layer.province_width, px, py).and_then(|offset| buf.get(offset)) {
            Some(byte) => i32::from(*byte),
            None => {
                log::error!(
                    "engine.scene: the province pixel read of a {}x{} province plane found {} \
                     plane bytes",
                    layer.province_width,
                    layer.province_height,
                    buf.len()
                );
                0
            }
        }
    }

    /// Allocate the plane when absent, clip against the clip rect (and the
    /// plane bounds), store the low byte and mark the image modified.
    ///
    /// A plane shorter than the size it declares is a no-op that reports the
    /// inconsistency.
    pub fn set_province_pixel(&mut self, layer_id: u32, x: i32, y: i32, n: i32) {
        self.allocate_province_image(layer_id);
        let Some(layer) = self.layer_mut(layer_id) else {
            return;
        };
        let (w, h) = (layer.province_width, layer.province_height);
        let in_clip = match layer.clip {
            Some(c) => {
                x >= c.x
                    && y >= c.y
                    && x < c.x.saturating_add(dim_i32(c.w))
                    && y < c.y.saturating_add(dim_i32(c.h))
            }
            None => true,
        };
        if !in_clip {
            return;
        }
        let Ok(px) = u32::try_from(x) else {
            return;
        };
        let Ok(py) = u32::try_from(y) else {
            return;
        };
        if px >= w || py >= h {
            return;
        }
        let Some(offset) = plane_offset(w, px, py) else {
            log::error!(
                "engine.scene: the province pixel write of a {w}x{h} province plane has no address"
            );
            return;
        };
        let Some(plane) = layer.province.as_deref_mut() else {
            return;
        };
        match plane.get_mut(offset) {
            Some(slot) => {
                *slot = n as u8;
                layer.image_modified = true;
            }
            None => log::error!(
                "engine.scene: the province pixel write of a {w}x{h} province plane found {} \
                 plane bytes",
                plane.len()
            ),
        }
    }

    /// Detach one layer. The layer is severed from its parent (or the
    /// window root list) and removed from the scene. Direct children are
    /// detached too, but their records stay alive until their own script
    /// objects are finalized.
    ///
    /// This is *detachment*, not destruction: use [`Scene::destroy_layer`] to
    /// remove a native instance and its whole subtree.
    pub fn remove_layer(&mut self, id: u32) {
        let Some(layer) = self.layer(id) else {
            return;
        };
        let (
            win,
            parent,
            domain,
            font_id,
            bitmap,
            cache_bitmap,
            cache_content,
            transition_self,
            effect,
        ) = (
            layer.window,
            layer.parent,
            layer.domain,
            layer.font_id,
            layer.bitmap,
            layer.cache_bitmap,
            layer.cache_content,
            layer.transition_self,
            layer.effect.clone(),
        );
        let children = layer.children.clone();
        // `Part()`: sever this layer from its parent (or the window roots).
        if let Some(p) = parent {
            if let Some(pl) = self.layer_mut(p) {
                pl.children.retain(|&x| x != id);
            }
        } else if let Some(w) = self.window_mut(win) {
            w.layers.retain(|&x| x != id);
        }
        // Sever the direct children too: each of them is parted in the same
        // way, which is exactly `Parent->SeverChild(this); Parent = nullptr;`.
        //
        // They must **not** be promoted to window-level layers. The window
        // draws precisely the tree reachable from its primary layer, and
        // parting invalidates that reachability — so a parted layer stops
        // being drawn *and* hit-tested. A script that wants such a layer back
        // re-parents it explicitly, which restores it.
        for child in &children {
            if let Some(cl) = self.layer_mut(*child) {
                cl.parent = None;
            }
        }
        self.layers.retain(|l| l.id != id);
        // The removed layer releases its MainImage. A bitmap still held by a
        // surviving layer or a script `Bitmap` object is kept
        // (see [`Scene::release_bitmap`]).
        if let Some(bitmap) = bitmap {
            self.release_bitmap(bitmap);
        }
        // The subtree cache is layer-owned too; release it with the layer.
        if cache_bitmap != cache_content
            && let Some(cache) = cache_bitmap
        {
            self.release_bitmap(cache);
        }
        if let Some(content) = cache_content {
            self.release_bitmap(content);
        }
        // The transition self image is layer-owned too.
        if let Some(self_image) = transition_self {
            self.release_bitmap(self_image);
        }
        // The effect draw names the transition's sources; they are released
        // when nothing else still holds them.
        if let Some(effect) = &effect {
            for bitmap in effect.bitmaps() {
                self.release_bitmap(bitmap);
            }
        }
        // The removed layer owns its lazily-allocated font; drop it with the
        // layer (a surviving child keeps its own font).
        if let Some(font_id) = font_id {
            self.remove_font(font_id);
        }
        // Indices shifted: rebuild the id→index map.
        self.layer_index.clear();
        for (index, layer) in self.layers.iter().enumerate() {
            self.layer_index.insert(layer.id, index);
        }
        // Detaching the primary leaves the window without a primary, and
        // severing a child blurs a removed focus holder. A removed parentless
        // root also unregisters its focus domain, so the next root becomes the
        // window's input domain.
        if let Some(w) = self.window_mut(win) {
            if w.primary_layer == Some(id) {
                w.primary_layer = None;
            }
            if id == domain {
                w.focus_domains.retain(|registered| *registered != domain);
                w.domain_focus.remove(&domain);
            }
            w.domain_focus.retain(|_, focused| *focused != id);
            w.sync_focused_layer();
        }
        self.touch_structure();
    }

    /// The explicit native teardown the script triggers with `invalidate layer`.
    /// The invalidated layer is removed from the scene and its direct
    /// children are severed, but each child's record remains until that
    /// child's own script object is
    /// finalized. The compat layer finalizes the children before calling this
    /// so their finalizers still see a live layer.
    pub fn invalidate_layer(&mut self, id: u32) {
        if self.layer(id).is_none() {
            return;
        }
        if let Some(l) = self.layer_mut(id) {
            l.shutdown = true;
            l.pending_paint = false;
        }
        self.remove_layer(id);
    }

    /// Drop a font record and rebuild the id→index map.
    fn remove_font(&mut self, font_id: u32) {
        self.fonts.retain(|f| f.id != font_id);
        self.font_index.clear();
        for (index, font) in self.fonts.iter().enumerate() {
            self.font_index.insert(font.id, index);
        }
    }

    /// Destroy a layer and its **entire** child subtree. The teardown severs
    /// each direct child and releases the `Children` array; once the parent
    /// no longer holds the children the whole subtree is destroyed with it.
    /// This is the function `layer_destroy` must use. [`Scene::remove_layer`]
    /// remains the explicit detach that *keeps* the children.
    ///
    /// The subtree is collected through both the maintained `parent` links and
    /// the `children` vectors, so a stale link cannot leave an orphan behind.
    /// The removed layers' owned fonts, focus holders and primary-layer slot
    /// are cleaned up as well.
    pub fn destroy_layer(&mut self, id: u32) {
        if self.layer(id).is_none() {
            return;
        }
        // Merge the parent links and the maintained child lists into one
        // adjacency map; either source alone can be stale.
        let mut children_of: Map<u32, Vec<u32>> = map();
        for layer in &self.layers {
            if let Some(parent) = layer.parent {
                children_of.entry(parent).or_default().push(layer.id);
            }
            if !layer.children.is_empty() {
                children_of
                    .entry(layer.id)
                    .or_default()
                    .extend(layer.children.iter().copied());
            }
        }
        let mut doomed: Set<u32> = set();
        let mut stack = vec![id];
        while let Some(current) = stack.pop() {
            if !doomed.insert(current) {
                continue;
            }
            if let Some(children) = children_of.get(&current) {
                stack.extend(children.iter().copied());
            }
        }
        let window = self.layer(id).map(|layer| layer.window);
        let parent = self.layer(id).and_then(|layer| layer.parent);
        // Fonts are keyed by their own font id (layer.font_id), so collect the
        // doomed layers' font ids before the layers disappear.
        let doomed_fonts: Vec<u32> = self
            .layers
            .iter()
            .filter(|layer| doomed.contains(&layer.id))
            .filter_map(|layer| layer.font_id)
            .collect();
        // The doomed layers' MainImages are candidates for release; a bitmap
        // shared with a surviving layer or a script `Bitmap` stays. Collected
        // before the layers disappear.
        let doomed_bitmaps: Vec<u32> = self
            .layers
            .iter()
            .filter(|layer| doomed.contains(&layer.id))
            .flat_map(|layer| {
                layer
                    .bitmap
                    .into_iter()
                    .chain(layer.cache_bitmap)
                    .chain(layer.cache_content)
                    .chain(layer.transition_self)
            })
            .collect();
        // Drop the doomed ids from every surviving layer's child list and
        // focus search state.
        for layer in &mut self.layers {
            if doomed.contains(&layer.id) {
                continue;
            }
            layer.children.retain(|child| !doomed.contains(child));
            if layer
                .focus_work
                .is_some_and(|focus| doomed.contains(&focus))
            {
                layer.focus_work = None;
            }
        }
        self.layers.retain(|layer| !doomed.contains(&layer.id));
        // The surviving parent lost its doomed children: its subtree cache
        // and every caching ancestor's are now stale.
        if let Some(parent) = parent {
            self.mark_layer_changed(parent);
        }
        for bitmap in doomed_bitmaps {
            self.release_bitmap(bitmap);
        }
        self.fonts.retain(|font| !doomed_fonts.contains(&font.id));
        // Indices shifted: rebuild the id→index maps.
        self.layer_index.clear();
        for (index, layer) in self.layers.iter().enumerate() {
            self.layer_index.insert(layer.id, index);
        }
        self.font_index.clear();
        for (index, font) in self.fonts.iter().enumerate() {
            self.font_index.insert(font.id, index);
        }
        // Destroying the primary leaves the window without a primary,
        // and `SeverChild`/`BlurTree` clears a removed focus holder.
        if let Some(window) = window
            && let Some(w) = self.window_mut(window)
        {
            w.layers.retain(|layer| !doomed.contains(layer));
            if w.primary_layer.is_some_and(|p| doomed.contains(&p)) {
                w.primary_layer = None;
            }
            // A doomed parentless root unregisters its manager (a domain id
            // is its root's id); survivors lose only a doomed focus holder.
            w.focus_domains.retain(|domain| !doomed.contains(domain));
            w.domain_focus
                .retain(|domain, focused| !doomed.contains(domain) && !doomed.contains(focused));
            w.sync_focused_layer();
        }
        self.touch_structure();
    }

    /// Give keyboard focus to `id` in the window's **input domain** — the
    /// first-registered root's
    /// domain, the one `Window.focusedLayer` and all input bind to —
    /// clearing the previous holder. Returns `(previous, new)`. An invalid
    /// `id` returns `(None, None)` and leaves the current holder unchanged;
    /// use [`Scene::clear_focus`] to blur it.
    ///
    /// The layer's own domain is irrelevant: the window's first domain takes
    /// the focus regardless of the layer's membership. Use
    /// [`Scene::set_domain_focus`] to move focus in a specific domain.
    pub fn set_focus(&mut self, id: u32) -> (Option<u32>, Option<u32>) {
        let Some(layer) = self.layer(id) else {
            return (None, None);
        };
        let win = layer.window;
        let Some(domain) = self.window(win).and_then(|w| w.input_domain()) else {
            return (None, None);
        };
        let prev = self.focused_in(win, domain);
        if prev == Some(id) {
            return (prev, Some(id));
        }
        self.set_domain_focus(win, domain, Some(id));
        (prev, Some(id))
    }

    /// Clear the input-domain focus of `window`, returning the previous
    /// holder. This is the `Window.focusedLayer = null` shape.
    pub fn clear_focus(&mut self, window: u32) -> Option<u32> {
        let domain = self.window(window).and_then(|w| w.input_domain())?;
        let prev = self.focused_in(window, domain);
        if prev.is_some() {
            self.set_domain_focus(window, domain, None);
        }
        prev
    }

    /// The focused layer of `window`'s `domain`, or `None` when that domain
    /// holds no focus. A domain is one parentless root's focus manager;
    /// every focus read/write stays inside one domain.
    pub fn focused_in(&self, window: u32, domain: u32) -> Option<u32> {
        self.window(window)
            .and_then(|w| w.domain_focus.get(&domain).copied())
    }

    /// Move `window`'s `domain` focus to `target` (`None` clears it).
    /// Moving a domain other than the input domain leaves the window-level
    /// `focused_layer` untouched.
    pub fn set_domain_focus(&mut self, window: u32, domain: u32, target: Option<u32>) {
        if self.window(window).is_none() {
            return;
        }
        if self.focused_in(window, domain) == target {
            return;
        }
        if let Some(w) = self.window_mut(window) {
            match target {
                Some(id) => {
                    w.domain_focus.insert(domain, id);
                }
                None => {
                    w.domain_focus.remove(&domain);
                }
            }
            w.sync_focused_layer();
        }
    }

    /// The domain a window's input events and `focusedLayer` property bind
    /// to: the first-registered parentless root's domain, or `None` while
    /// the window has no such root: the first domain is the window's own and
    /// is never reassigned.
    pub fn window_input_root(&self, window: u32) -> Option<u32> {
        self.window(window).and_then(|w| w.input_domain())
    }

    /// `visible` and every ancestor visible.
    /// A [`LayerState::shutdown`] layer is inert and reports `false`.
    ///
    /// A missing id or a corrupted/cyclic parent chain is a typed miss
    /// (`false`), never a hang — the walk is bounded by the layer count, the
    /// same defensive contract [`Scene::window_layer_order`] documents.
    pub fn node_visible(&self, id: u32) -> bool {
        let mut cur = id;
        let mut steps = 0usize;
        loop {
            let Some(layer) = self.layer(cur) else {
                return false;
            };
            if layer.shutdown || !layer.visible {
                return false;
            }
            match layer.parent {
                Some(p) => {
                    steps += 1;
                    if steps > self.layers.len() {
                        return false;
                    }
                    cur = p;
                }
                None => return true,
            }
        }
    }

    /// `enabled` and every ancestor enabled.
    /// A [`LayerState::shutdown`] layer is inert and reports `false`.
    ///
    /// Bounded like [`Scene::node_visible`]: a corrupted parent chain reports
    /// "not enabled" instead of looping forever.
    pub fn node_enabled(&self, id: u32) -> bool {
        let mut cur = id;
        let mut steps = 0usize;
        loop {
            let Some(layer) = self.layer(cur) else {
                return false;
            };
            if layer.shutdown || !layer.enabled {
                return false;
            }
            match layer.parent {
                Some(p) => {
                    steps += 1;
                    if steps > self.layers.len() {
                        return false;
                    }
                    cur = p;
                }
                None => return true,
            }
        }
    }

    /// `focusable` plus node visible/enabled at every ancestor. Manager
    /// `Mode` layers are not modelled.
    pub fn node_focusable(&self, id: u32) -> bool {
        self.layer(id)
            .is_some_and(|l| self.node_visible(id) && self.node_enabled(id) && l.focusable)
    }

    /// The layer's direct children in maintained sibling order — the order
    /// the script's `children` array is built in.
    pub fn ordered_children(&self, layer_id: u32) -> Vec<u32> {
        let Some(layer) = self.layer(layer_id) else {
            return Vec::new();
        };
        let mut ids = layer.children.clone();
        let maintained = ids.clone();
        self.sort_siblings(&mut ids, &maintained);
        ids
    }

    /// The next `joinFocusChain` focusable layer in the window's paint
    /// order, wrapping, never returning `id` itself. Only layers of `id`'s own
    /// focus domain are considered: the search walks the receiver's domain
    /// node list, which reaches no other root.
    pub fn next_focusable(&self, id: u32) -> Option<u32> {
        self.focusable_neighbor(id, true)
    }

    /// The previous focusable layer, wrapping, scoped to `id`'s focus domain
    /// like [`Scene::next_focusable`].
    pub fn prev_focusable(&self, id: u32) -> Option<u32> {
        self.focusable_neighbor(id, false)
    }

    fn focusable_neighbor(&self, id: u32, forward: bool) -> Option<u32> {
        let layer = self.layer(id)?;
        // The manager chain holds exactly one root's tree, so the search is
        // restricted to `id`'s domain.
        let order: Vec<u32> = self
            .window_layer_order(layer.window)
            .into_iter()
            .filter(|&cand| self.layer(cand).is_some_and(|l| l.domain == layer.domain))
            .collect();
        let n = order.len();
        if n == 0 {
            return None;
        }
        let start = order.iter().position(|&x| x == id)?;
        for step in 1..n {
            let idx = if forward {
                (start + step) % n
            } else {
                (start + n - step) % n
            };
            let cand = order[idx];
            let Some(candidate) = self.layer(cand) else {
                continue;
            };
            if self.node_focusable(cand) && candidate.join_focus_chain {
                return Some(cand);
            }
        }
        None
    }

    /// The next layer whose geometry accepts the point, front to back.
    ///
    /// The point `(x, y)` is given in `layer_id`'s local coordinates; the
    /// search converts it to the window's and walks the window's layer tree
    /// from the front back, so the first candidate is the frontmost layer
    /// the point hits.
    ///
    /// `after` is the layer the caller tested last: the search continues
    /// behind it, so a candidate the caller rejected is skipped. `None`
    /// starts the search at the front.
    ///
    /// The candidate carries the point in the candidate's own coordinates,
    /// the coordinate space a hit test reports.
    ///
    /// The walk over the paint order derives each layer's ancestors once,
    /// from the entry its parent left behind, instead of walking them again
    /// for every candidate.
    pub fn layer_hit_next(
        &self,
        layer_id: u32,
        x: i32,
        y: i32,
        exclude_self: bool,
        after: Option<u32>,
    ) -> Option<HitCandidate> {
        let layer = self.layer(layer_id)?;
        let window = layer.window;
        // Layer-local to window coordinates: add this layer's rectangle and
        // every non-primary ancestor's. A parentless layer can be a
        // non-primary root, so the walk stops at the window's primary layer,
        // not at the first layer without a parent.
        let (mut px, mut py) = (x, y);
        let mut cur = Some(layer_id);
        // Bounded like [`Self::node_visible`]: a cyclic parent chain is a
        // typed miss, not a hang in the input path.
        let mut steps = 0usize;
        while let Some(c) = cur {
            let l = self.layer(c)?;
            if self.is_primary_layer(c) {
                break;
            }
            px = px.saturating_add(l.rect.x);
            py = py.saturating_add(l.rect.y);
            steps += 1;
            if steps > self.layers.len() {
                return None;
            }
            cur = l.parent;
        }
        // Borrow the scene's cached order for the whole search. The shared
        // cache borrow prevents invalidation while this cursor is alive.
        let order = self.cached_window_layer_order(window);
        let candidate_count = match after {
            Some(after) => order
                .iter()
                .position(|&id| id == after)
                .map_or(order.len(), |position| position),
            None => order.len(),
        };
        // Derive the prefix once. Parent links in the cursor replace the
        // per-search id map, and the borrowed order is never cloned.
        let entries = HitEntryCursor::new(self, &order[..candidate_count], px, py).into_entries();
        // A missing `after` leaves the whole order as the candidate prefix;
        // a present `after` leaves exactly the layers behind it.
        for item in entries.iter().rev() {
            let id = item.id;
            if exclude_self && id == layer_id {
                continue;
            }
            let entry = item.entry;
            if !entry.visible || !entry.inside_ancestors {
                continue;
            }
            let Some((ax, ay)) = entry.offset else {
                continue;
            };
            let Some(clip) = self.clipping_rect(id) else {
                continue;
            };
            let lx = px - ax;
            let ly = py - ay;
            if lx < 0 || ly < 0 || lx >= clip.w as i32 || ly >= clip.h as i32 {
                continue;
            }
            let Some(l) = self.layer(id) else {
                continue;
            };
            if self.hit_test_layer(l, lx, ly) {
                return Some(HitCandidate {
                    layer: id,
                    x: lx,
                    y: ly,
                });
            }
        }
        None
    }

    /// Derive what a hit test needs about one layer of the paint order.
    ///
    /// The parent's entry carries the ancestors' answers, so a layer that
    /// follows its parent in the order inherits them. A parent outside this
    /// window's tree has no entry, and its chain is walked instead.
    fn hit_entry(
        &self,
        id: u32,
        layer: &LayerState,
        px: i32,
        py: i32,
        parent_entry: Option<HitEntry>,
    ) -> HitEntry {
        let own_visible = layer.visible && !layer.shutdown;
        let Some(parent) = layer.parent else {
            // A window root: its own rectangle is the origin of the window's
            // coordinates, and it has no ancestor to test.
            return HitEntry {
                offset: Some((layer.rect.x, layer.rect.y)),
                visible: own_visible,
                inside_ancestors: true,
            };
        };
        let Some(parent_entry) = parent_entry else {
            // The parent is not part of this window's tree: the chain is
            // walked, and a chain that does not resolve is a miss.
            return HitEntry {
                offset: self.absolute_offset(id),
                visible: self.node_visible(id),
                inside_ancestors: self.ancestor_rect_contains(id, px, py),
            };
        };
        let offset = parent_entry.offset.map(|(x, y)| {
            (
                x.saturating_add(layer.rect.x),
                y.saturating_add(layer.rect.y),
            )
        });
        let visible = parent_entry.visible && own_visible;
        // The point must be inside the parent's clip rectangle as well as
        // inside every rectangle above it.
        let inside_ancestors = match (parent_entry.offset, self.clipping_rect(parent)) {
            (Some((ax, ay)), Some(clip)) => {
                let lx = px.saturating_sub(ax);
                let ly = py.saturating_sub(ay);
                parent_entry.inside_ancestors
                    && lx >= 0
                    && ly >= 0
                    && lx < clip.w as i32
                    && ly < clip.h as i32
            }
            _ => false,
        };
        HitEntry {
            offset,
            visible,
            inside_ancestors,
        }
    }

    /// The layer a hit test that accepted `id` reports.
    ///
    /// `None` when the layer is disabled and `get_disabled` is false: the
    /// search stops there and reports no layer.
    pub fn layer_hit_outcome(&self, id: u32, get_disabled: bool) -> Option<u32> {
        if !get_disabled && !self.node_enabled(id) {
            return None;
        }
        Some(id)
    }

    /// Set whether the layer accepts the hit test running on it.
    ///
    /// A layer that does not exist has no flag to set. The flag is neither
    /// the layer's geometry nor its content, so the write touches neither
    /// the structure revision nor the cached subtrees.
    pub fn set_hit_test_accepted(&mut self, id: u32, accepted: bool) {
        if let Some(layer) = self.layer_mut_untracked(id) {
            layer.hit_test_accepted = accepted;
        }
    }

    /// Whether `(x, y)`, in window coordinates, lies inside every ancestor
    /// layer's `Rect` of `id`. The check walks parent to root and is bounded
    /// like [`Self::node_visible`], so a descendant cannot be hit outside an
    /// ancestor's rectangle.
    fn ancestor_rect_contains(&self, id: u32, x: i32, y: i32) -> bool {
        let mut current = self.layer(id).and_then(|layer| layer.parent);
        let mut steps = 0usize;
        while let Some(ancestor) = current {
            let Some(layer) = self.layer(ancestor) else {
                return false;
            };
            let Some((ax, ay)) = self.absolute_offset(ancestor) else {
                return false;
            };
            let Some(clip) = self.clipping_rect(ancestor) else {
                return false;
            };
            let lx = x.saturating_sub(ax);
            let ly = y.saturating_sub(ay);
            if lx < 0 || ly < 0 || lx >= clip.w as i32 || ly >= clip.h as i32 {
                return false;
            }
            steps += 1;
            if steps > self.layers.len() {
                return false;
            }
            current = layer.parent;
        }
        true
    }

    /// Sum of this layer's and its ancestors' `rect` offsets (absolute
    /// window position). Bounded like [`Self::node_visible`]; a stale id or a
    /// corrupted parent chain is a typed miss (`None`).
    pub fn absolute_offset(&self, id: u32) -> Option<(i32, i32)> {
        let mut x = 0i32;
        let mut y = 0i32;
        let mut cur = Some(id);
        let mut steps = 0usize;
        while let Some(c) = cur {
            let l = self.layer(c)?;
            x = x.saturating_add(l.rect.x);
            y = y.saturating_add(l.rect.y);
            steps += 1;
            if steps > self.layers.len() {
                return None;
            }
            cur = l.parent;
        }
        Some((x, y))
    }

    /// `htMask` compares the main-image alpha against `hit_threshold`
    /// (&#8804;0 accepts any pixel; 256 rejects everything); `htProvince`
    /// treats a non-zero
    /// province byte as a hit. Whether the hit stands is the caller's
    /// decision; see [`Scene::layer_hit_next`].
    fn hit_test_layer(&self, layer: &LayerState, x: i32, y: i32) -> bool {
        match layer.hit_type {
            // htProvince = 1
            1 => {
                let Some(buf) = layer.province.as_deref() else {
                    return false;
                };
                let px = x.saturating_sub(layer.image_left);
                let py = y.saturating_sub(layer.image_top);
                let (Ok(px), Ok(py)) = (u32::try_from(px), u32::try_from(py)) else {
                    return false;
                };
                if px >= layer.province_width || py >= layer.province_height {
                    return false;
                }
                // The plane can be shorter than the size it declares, so the
                // byte is read only when the buffer carries it.
                let byte =
                    plane_offset(layer.province_width, px, py).and_then(|offset| buf.get(offset));
                let Some(byte) = byte else {
                    log::error!(
                        "engine.scene: the hit test of a {}x{} province plane found {} plane bytes",
                        layer.province_width,
                        layer.province_height,
                        buf.len()
                    );
                    return false;
                };
                *byte != 0
            }
            // htMask = 0
            0 => match layer.bitmap.and_then(|id| self.bitmap(id)) {
                Some(bmp) => {
                    let px = x.saturating_sub(layer.image_left);
                    let py = y.saturating_sub(layer.image_top);
                    if px < 0 || py < 0 || px >= bmp.width as i32 || py >= bmp.height as i32 {
                        return false;
                    }
                    if layer.hit_threshold <= 0 {
                        return true;
                    }
                    // A bitmap can declare a pixel and hold no bytes for it
                    // (a blank image whose allocation failed), so the alpha is
                    // read only when the buffer actually carries it.
                    let Some(offset) = bmp.pixel_offset(px as u32, py as u32) else {
                        return false;
                    };
                    let Some(alpha) = bmp.rgba.get(offset + 3) else {
                        log::error!(
                            "engine.scene: the hit test of a {}x{} image found no pixel buffer",
                            bmp.width,
                            bmp.height
                        );
                        return false;
                    };
                    *alpha as i32 >= layer.hit_threshold
                }
                None => layer.hit_threshold <= 0,
            },
            // Unknown hit types hit.
            _ => true,
        }
    }

    /// Move the layer to the front among its siblings (`bringToFront`): leave
    /// absolute order mode and place it at the last sibling slot. A parentless
    /// layer is a window root and moves to the end of the window's root list.
    pub fn layer_move_to_front(&mut self, id: u32) {
        let (window, parent) = match self.layer(id) {
            Some(l) => (l.window, l.parent),
            None => return,
        };
        if let Some(p) = parent {
            self.set_absolute_order_mode(p, false);
        }
        match parent {
            Some(p) => {
                if let Some(l) = self.layer_mut(p) {
                    l.children.retain(|&x| x != id);
                    l.children.push(id);
                }
            }
            None => {
                if let Some(w) = self.window_mut(window) {
                    w.layers.retain(|&x| x != id);
                    w.layers.push(id);
                }
            }
        }
        self.renumber_siblings(id);
        self.touch_structure();
    }

    /// Add a decoded bitmap and return its new id. The bitmap starts dirty;
    /// the caller supplies exactly `width * height * 4` RGBA bytes.
    pub fn add_bitmap(&mut self, width: u32, height: u32, rgba: Vec<u8>) -> u32 {
        let id = self.next_bitmap;
        self.next_bitmap += 1;
        self.bitmap_index.insert(id, self.bitmaps.len());
        self.bitmaps.push(BitmapState {
            id,
            width,
            height,
            rgba,
            name: None,
            dirty: true,
            dirty_region: None,
            script_owned: false,
            pending: None,
        });
        // The bitmap starts dirty, so the frame uploads it.
        self.dirty_bitmaps.insert(id);
        self.touch_structure();
        id
    }

    /// Adds a bitmap whose pixels are still being decoded and returns its new
    /// id.
    ///
    /// The bitmap starts with the probed `width` x `height` and no pixels:
    /// the decode result lands in it when [`Scene::resolve_bitmap`] runs.
    /// The bitmap is dirty, so the frame's upload sends the resolved pixels
    /// to the texture in the same frame.
    ///
    /// The pending image must come from a running decode: it is the future
    /// the result is published into, and a wait on it ends when that decode
    /// finishes or is cancelled.
    ///
    /// # Errors
    ///
    /// Returns [`ImageSizeError::TooLarge`] when the pixel count of the
    /// probed size is not representable. The caller then decodes
    /// synchronously and uses [`Scene::add_bitmap`].
    pub fn add_pending_bitmap(
        &mut self,
        width: u32,
        height: u32,
        pending: PendingImage,
    ) -> Result<u32, ImageSizeError> {
        if image_pixel_bytes(width, height).is_none() {
            return Err(ImageSizeError::TooLarge { width, height });
        }
        let id = self.next_bitmap;
        self.next_bitmap += 1;
        self.bitmap_index.insert(id, self.bitmaps.len());
        self.bitmaps.push(BitmapState {
            id,
            width,
            height,
            rgba: Vec::new(),
            name: None,
            dirty: true,
            dirty_region: None,
            script_owned: false,
            pending: Some(pending),
        });
        // The bitmap starts dirty, so the frame uploads it, and its pixels
        // are still decoding, so the frame waits for them.
        self.dirty_bitmaps.insert(id);
        self.pending_bitmaps.insert(id);
        self.touch_structure();
        Ok(id)
    }

    /// Returns the cached decoded image for `key`, or `None` when the cache
    /// is disabled or holds no entry for the key.
    ///
    /// The entry is marked most recently used, exactly as
    /// [`Scene::cached_decoded_image`] does on a hit, and the caller receives
    /// an owned copy. A caller that wants to decide *how* the image is
    /// produced — a decode it can defer, for instance — looks the entry up
    /// here and only decodes on a miss.
    pub fn lookup_decoded_image(&mut self, key: &DecodedImageKey) -> Option<DecodedImage> {
        if !self.image_cache.enabled() {
            return None;
        }
        self.image_cache.take_copy(key)
    }

    /// Marks the cached decoded image for `key` most recently used and
    /// reports whether the cache holds it.
    ///
    /// The pixels are not copied: a caller that only wants the entry's
    /// recency — a pre-load that touches the graphics it already holds —
    /// pays nothing for the touch.
    pub fn touch_decoded_image(&mut self, key: &DecodedImageKey) -> bool {
        if !self.image_cache.enabled() {
            return false;
        }
        self.image_cache.touch(key)
    }

    /// Registers a decode that fills the decoded-image cache entry `key`.
    ///
    /// The scene holds the decode until the frame boundary takes its pixels
    /// into the cache; the decode is never waited for here. The caller
    /// queues the decode and continues, and the pixels land when they land.
    ///
    /// A preload under a key the scene already holds is replaced: the two
    /// decodes would fill the same entry, and the newer one supersedes the
    /// older.
    pub fn add_preload_decode(
        &mut self,
        key: DecodedImageKey,
        width: u32,
        height: u32,
        pending: PendingImage,
    ) {
        self.preloads.retain(|preload| preload.key != key);
        self.preloads.push(PreloadDecode {
            key,
            width,
            height,
            pending,
        });
    }

    /// Takes the pixels of the preloads whose decode has landed into the
    /// decoded-image cache.
    ///
    /// The wait is on no decode: a preload that is still running stays
    /// registered and a later frame takes its pixels. A decode that failed
    /// or was cancelled is dropped and reported in the log; a decode that
    /// produced an image that does not match the probed size caches
    /// nothing.
    ///
    /// Returns the number of preloads that were taken into the cache.
    pub fn harvest_preload_decodes(&mut self) -> usize {
        let preloads = std::mem::take(&mut self.preloads);
        let mut harvested = 0;
        let mut running = Vec::new();
        for preload in preloads {
            let outcome = match preload.pending.state() {
                // The decode is still running: the preload waits for a
                // later frame.
                ImageState::Pending => {
                    running.push(preload);
                    continue;
                }
                ImageState::Done(outcome) => outcome,
            };
            harvested += 1;
            match outcome {
                ImageOutcome::Ready(image) => {
                    let decoded = match Arc::try_unwrap(image) {
                        Ok(decoded) => decoded,
                        Err(shared) => (*shared).clone(),
                    };
                    let expected = (preload.width as usize)
                        .checked_mul(preload.height as usize)
                        .and_then(|pixels| pixels.checked_mul(4));
                    if !decoded.is_consistent() || expected != Some(decoded.rgba.len()) {
                        log::warn!(
                            "engine.scene: the preloaded image {} does not match its probed size",
                            preload.key.name
                        );
                        continue;
                    }
                    self.cache_decoded_image(preload.key, decoded);
                }
                ImageOutcome::Failed(message) => {
                    log::warn!("engine.scene: a preloaded image failed to decode: {message}");
                }
                ImageOutcome::Cancelled => {
                    log::warn!("engine.scene: a preloaded image was cancelled before it decoded");
                }
            }
        }
        self.preloads = running;
        harvested
    }

    /// Puts a pending decode on an existing bitmap.
    ///
    /// The bitmap takes the probed `width` x `height` and no pixels: the
    /// decode result lands in it when [`Scene::resolve_bitmap`] runs. A
    /// pending decode the bitmap already carries is cancelled, because the
    /// new one supersedes it — unless it is the same decode, or another
    /// bitmap waits for it.
    ///
    /// Returns whether the bitmap was present.
    pub fn set_pending_image(
        &mut self,
        id: u32,
        width: u32,
        height: u32,
        pending: PendingImage,
    ) -> bool {
        // The decode the bitmap carries is superseded by the new one. The
        // same decode installed again is not a new one, and a decode another
        // bitmap waits for is not this bitmap's to cancel.
        let previous = self.bitmap(id).and_then(|bitmap| bitmap.pending.clone());
        let cancel_previous = previous.as_ref().is_some_and(|previous| {
            !pending.same_decode(previous) && !self.another_bitmap_waits_for(previous, id)
        });
        let Some(bitmap) = self.bitmap_mut_untracked(id) else {
            return false;
        };
        if let Some(previous) = bitmap.pending.take()
            && cancel_previous
        {
            previous.cancel();
        }
        bitmap.width = width;
        bitmap.height = height;
        bitmap.rgba = Vec::new();
        bitmap.pending = Some(pending);
        bitmap.mark_dirty();
        // The bitmap waits for a decode again, and its pixels changed.
        self.mark_bitmap_layers_changed(id);
        self.pending_bitmaps.insert(id);
        self.dirty_bitmaps.insert(id);
        self.touch_structure();
        true
    }

    /// Marks a bitmap as owned by a script `Bitmap` object.
    ///
    /// The flag is set without resolving a pending image, so a script object
    /// can take ownership of a bitmap whose decode is still running. Returns
    /// whether the bitmap was present.
    pub fn set_bitmap_script_owned(&mut self, id: u32) -> bool {
        let Some(bitmap) = self.bitmap_mut_untracked(id) else {
            return false;
        };
        bitmap.script_owned = true;
        true
    }

    /// The pending image of a bitmap, or `None` when it holds its pixels.
    pub fn pending_image(&self, id: u32) -> Option<&PendingImage> {
        self.bitmap(id).and_then(|bitmap| bitmap.pending.as_ref())
    }

    /// The decode already running for `key`, when the scene holds one.
    ///
    /// The lookup covers every bitmap that still carries a pending decode
    /// and every preload the scene holds, so a load of an image whose decode
    /// has not finished shares that decode instead of reading and decoding
    /// the same bytes a second time. The size is the probed size of the
    /// image and the pending image is a clone of the shared future: every
    /// holder waits for the same decode and sees the same pixels.
    pub fn pending_decode_for(&self, key: &DecodedImageKey) -> Option<(u32, u32, PendingImage)> {
        if let Some(found) = self.pending_bitmaps.iter().find_map(|id| {
            let bitmap = self.bitmap(*id)?;
            let pending = bitmap.pending.as_ref()?;
            if !pending.fills_cache_entry(key) {
                return None;
            }
            Some((bitmap.width, bitmap.height, pending.clone()))
        }) {
            return Some(found);
        }
        // A preload holds a decode for the cache entry as well: a load of an
        // image whose preload is still running shares that decode.
        self.preloads.iter().find_map(|preload| {
            if preload.key != *key {
                return None;
            }
            Some((preload.width, preload.height, preload.pending.clone()))
        })
    }

    /// Whether a bitmap other than `except` waits for the same decode.
    ///
    /// A decode can be shared: several bitmaps carry a clone of the same
    /// future and the pixels land in all of them. Cancelling it while
    /// another bitmap waits would leave that bitmap without pixels.
    fn another_bitmap_waits_for(&self, pending: &PendingImage, except: u32) -> bool {
        self.pending_bitmaps.iter().any(|id| {
            *id != except
                && self
                    .bitmap(*id)
                    .and_then(|bitmap| bitmap.pending.as_ref())
                    .is_some_and(|other| other.same_decode(pending))
        })
    }

    /// Waits for one bitmap's pending image and installs its pixels.
    ///
    /// The wait is on that image alone. A decode that failed installs a blank
    /// transparent image of the probed size and reports the failure in the
    /// log; a cancelled decode installs the same blank. A bitmap without a
    /// pending image is left alone.
    ///
    /// A decode that produced pixels of the probed size also enters the
    /// decoded-image cache, under the key the load named — the same entry the
    /// synchronous load path stores, so a later load of the same image is a
    /// cache hit. A failed, cancelled or malformed decode caches nothing.
    ///
    /// Returns whether the bitmap exists.
    pub fn resolve_bitmap(&mut self, id: u32) -> bool {
        let Some(pending) = self.bitmap(id).and_then(|bitmap| bitmap.pending.clone()) else {
            return self.bitmap(id).is_some();
        };
        // The caller waits, so the job is demanded and a worker prefers it
        // over the normal jobs in the queue.
        pending.demand();
        let outcome = pending.await_ready();
        let Some(bitmap) = self.bitmap_mut_untracked(id) else {
            return false;
        };
        if bitmap.pending.take().is_none() {
            // Another caller resolved the same image first.
            return true;
        }
        let width = bitmap.width;
        let height = bitmap.height;
        // The entry the decoded pixels take in the cache, once the decode has
        // produced them and they match the probed size.
        let mut cache_entry: Option<(DecodedImageKey, DecodedImage)> = None;
        match outcome {
            ImageOutcome::Ready(image) => {
                let expected = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|pixels| pixels.checked_mul(4));
                match expected {
                    Some(expected) if expected == image.rgba.len() => {
                        let decoded = match Arc::try_unwrap(image) {
                            Ok(decoded) => decoded,
                            Err(shared) => (*shared).clone(),
                        };
                        // The cache takes the image only when it is
                        // consistent; the synchronous path refuses a
                        // malformed image too.
                        if let Some(key) = pending.cache_key()
                            && decoded.is_consistent()
                        {
                            cache_entry = Some((key, decoded.clone()));
                        }
                        bitmap.rgba = decoded.rgba;
                    }
                    _ => {
                        log::error!(
                            "engine.scene: the decoded image of a {width}x{height} bitmap does not \
                             match the probed size; the bitmap stays blank"
                        );
                        install_blank(bitmap);
                    }
                }
            }
            ImageOutcome::Failed(message) => {
                log::error!("engine.scene: an image decode failed: {message}");
                install_blank(bitmap);
            }
            ImageOutcome::Cancelled => {
                log::warn!("engine.scene: an image decode was cancelled before it produced pixels");
                install_blank(bitmap);
            }
        }
        bitmap.mark_dirty();
        // The bitmap holds its pixels now; it waits for no decode.
        self.pending_bitmaps.remove(&id);
        // The pixels landed, so the layers that draw the bitmap have to be
        // redrawn where they draw it.
        self.mark_bitmap_layers_changed(id);
        // The pixels landed, so the bitmap's content changed; the structure
        // revision moves with it because the projection's texture table may
        // have skipped the bitmap while it had no pixels.
        self.touch_content();
        self.touch_structure();
        if let Some((key, image)) = cache_entry {
            self.cache_decoded_image(key, image);
        }
        true
    }

    /// Waits for every pending image and installs the pixels.
    ///
    /// The decodes run concurrently, so the wait is the time the last one
    /// needs rather than the sum of them. The preloads take their pixels
    /// into the decoded-image cache here: the frame boundary is where the
    /// loaded images reach the cache, and a preload that is still decoding
    /// waits for a later frame. Returns the number of images that were
    /// resolved.
    ///
    /// The wait covers the bitmaps the scene knows to be decoding; the frame
    /// never walks the bitmap table to find them.
    pub fn resolve_pending_images(&mut self) -> usize {
        let ids: Vec<u32> = self.pending_bitmaps.iter().copied().collect();
        let mut resolved = 0;
        for id in ids {
            if self.resolve_bitmap(id) {
                resolved += 1;
            }
        }
        self.harvest_preload_decodes();
        resolved
    }

    /// Resize a bitmap in place, preserving the overlapping top-left region
    /// and filling any expansion with `fill` (RGBA). Dimensions are
    /// clamped to at least 1. Only the rows the source buffer
    /// actually holds are preserved: a bitmap that declares a size without
    /// holding its pixels keeps the fill, and the missing rows are reported
    /// in the log rather than read out of bounds. Marks the bitmap dirty and
    /// bumps [`Scene::structure_revision`]. Returns true when the bitmap was
    /// present and resized.
    pub fn resize_bitmap(&mut self, id: u32, width: u32, height: u32, fill: [u8; 4]) -> bool {
        let width = width.max(1);
        let height = height.max(1);
        let Some((old_w, old_h)) = self.bitmap(id).map(|bitmap| (bitmap.width, bitmap.height))
        else {
            return false;
        };
        if old_w == width && old_h == height {
            return true;
        }
        // The image may still be decoding: the decoded pixels are the ones
        // the size change preserves.
        if !self.resolve_bitmap(id) {
            return false;
        }
        let (Ok(old_w), Ok(old_h), Ok(new_w), Ok(new_h)) = (
            usize::try_from(old_w),
            usize::try_from(old_h),
            usize::try_from(width),
            usize::try_from(height),
        ) else {
            return false;
        };
        let Some(pixels) = image_pixel_bytes(width, height) else {
            return false;
        };
        let (Some(old_pitch), Some(new_pitch)) = (old_w.checked_mul(4), new_w.checked_mul(4))
        else {
            return false;
        };
        let copy_w = old_w.min(new_w);
        let copy_h = old_h.min(new_h);
        let Some(copy_bytes) = copy_w.checked_mul(4) else {
            return false;
        };
        // The old pixels are reused in place: growing only has to extend the
        // buffer, and the preserved rows move within it. The uncovered part
        // alone takes the fill, so a resize never rewrites the preserved
        // pixels.
        let Some(bitmap) = self.bitmap_mut_untracked(id) else {
            return false;
        };
        let mut rgba = std::mem::take(&mut bitmap.rgba);
        let available = rgba.len();
        // The source rows are contiguous from the first, so the first row the
        // buffer does not hold ends the preserved region.
        let mut preserved = 0usize;
        for y in 0..copy_h {
            let Some(src_end) = y
                .checked_mul(old_pitch)
                .and_then(|start| start.checked_add(copy_bytes))
            else {
                break;
            };
            if src_end > available {
                break;
            }
            preserved += 1;
        }
        if rgba.len() < pixels {
            if rgba.try_reserve_exact(pixels - rgba.len()).is_err() {
                if let Some(bitmap) = self.bitmap_mut_untracked(id) {
                    bitmap.rgba = rgba;
                }
                return false;
            }
            rgba.resize(pixels, 0);
        }
        // Move the preserved rows within the buffer when the row pitch
        // changes. A wider pitch moves a row forward past rows that are still
        // to be read, so those move from the last row to the first; a narrower
        // pitch moves the other way. An unchanged pitch keeps every row where
        // it is.
        if new_pitch > old_pitch {
            for y in (0..preserved).rev() {
                let Some(src_start) = y.checked_mul(old_pitch) else {
                    break;
                };
                let Some(dst_start) = y.checked_mul(new_pitch) else {
                    break;
                };
                let (Some(src_end), Some(dst_end)) = (
                    src_start.checked_add(copy_bytes),
                    dst_start.checked_add(copy_bytes),
                ) else {
                    break;
                };
                if src_end <= available && dst_end <= pixels {
                    rgba.copy_within(src_start..src_end, dst_start);
                }
            }
        } else if new_pitch < old_pitch {
            for y in 0..preserved {
                let Some(src_start) = y.checked_mul(old_pitch) else {
                    break;
                };
                let Some(dst_start) = y.checked_mul(new_pitch) else {
                    break;
                };
                let (Some(src_end), Some(dst_end)) = (
                    src_start.checked_add(copy_bytes),
                    dst_start.checked_add(copy_bytes),
                ) else {
                    break;
                };
                if src_end <= available && dst_end <= pixels {
                    rgba.copy_within(src_start..src_end, dst_start);
                }
            }
        }
        let fill_span = |span: &mut [u8]| {
            if fill == [0, 0, 0, 0] {
                span.fill(0);
            } else {
                for chunk in span.as_chunks_mut::<4>().0 {
                    chunk.copy_from_slice(&fill);
                }
            }
        };
        if copy_bytes < new_pitch {
            for y in 0..preserved {
                let Some(start) = y
                    .checked_mul(new_pitch)
                    .and_then(|start| start.checked_add(copy_bytes))
                else {
                    break;
                };
                let Some(end) = y.checked_add(1).and_then(|row| row.checked_mul(new_pitch)) else {
                    break;
                };
                if let Some(span) = rgba.get_mut(start..end) {
                    fill_span(span);
                }
            }
        }
        for y in preserved..new_h {
            let Some(start) = y.checked_mul(new_pitch) else {
                break;
            };
            let Some(end) = start.checked_add(new_pitch) else {
                break;
            };
            // A row entirely inside the grown tail was zeroed by the resize
            // above, so a transparent fill has nothing to do.
            if fill == [0, 0, 0, 0] && start >= available {
                continue;
            }
            if let Some(span) = rgba.get_mut(start..end) {
                fill_span(span);
            }
        }
        // The source rows were read from the whole old buffer, so the
        // truncation to the new size happens after the copies and fills.
        rgba.truncate(pixels);
        if preserved < copy_h {
            let missing_rows = copy_h - preserved;
            log::error!(
                "engine.scene: bitmap id={id} declares {old_w}x{old_h} but holds {available} pixel \
                 bytes; a resize to {new_w}x{new_h} keeps the fill for {missing_rows} of {copy_h} \
                 preserved rows"
            );
        }
        let Some(bitmap) = self.bitmap_mut(id) else {
            return false;
        };
        bitmap.width = width;
        bitmap.height = height;
        bitmap.rgba = rgba;
        bitmap.mark_dirty();
        self.touch_structure();
        true
    }

    /// Give a layer a MainImage of at least `min_w` x `min_h` pixels,
    /// allocating one when absent and growing it when smaller. Existing
    /// pixels are preserved and new pixels are filled with the layer's
    /// neutral color. When the image is created or resized, the tracked image
    /// size is refreshed and the clip rectangle reset to the whole image, and
    /// a province plane is resized to match. Returns false when the layer is
    /// missing or the size cannot be represented.
    pub fn ensure_layer_image(&mut self, layer_id: u32, min_w: u32, min_h: u32) -> bool {
        let min_w = min_w.max(1);
        let min_h = min_h.max(1);
        let (bitmap, fill) = match self.layer(layer_id) {
            Some(layer) => (layer.bitmap, argb_to_rgba(layer.neutral_color)),
            None => return false,
        };
        let changed = match bitmap {
            Some(bitmap_id) => {
                let Some((w, h)) = self.bitmap(bitmap_id).map(|b| (b.width, b.height)) else {
                    return false;
                };
                if w < min_w || h < min_h {
                    if !self.resize_bitmap(bitmap_id, w.max(min_w), h.max(min_h), fill) {
                        return false;
                    }
                    true
                } else {
                    false
                }
            }
            None => {
                if !self.allocate_layer_bitmap(layer_id, min_w, min_h, fill) {
                    return false;
                }
                true
            }
        };
        if changed {
            self.sync_layer_image(layer_id);
        }
        true
    }

    /// Resize a layer's MainImage to exactly `width` x `height`, allocating
    /// it when absent. Existing pixels are preserved and the difference
    /// filled with the neutral color. The tracked image size is refreshed and
    /// the clip reset to the whole image, and a province plane is resized to
    /// match. Returns false when the layer is missing or the size cannot be
    /// represented.
    pub fn set_layer_image_size(&mut self, layer_id: u32, width: u32, height: u32) -> bool {
        let width = width.max(1);
        let height = height.max(1);
        let (bitmap, fill) = match self.layer(layer_id) {
            Some(layer) => (layer.bitmap, argb_to_rgba(layer.neutral_color)),
            None => return false,
        };
        match bitmap {
            Some(bitmap_id) => {
                if !self.resize_bitmap(bitmap_id, width, height, fill) {
                    return false;
                }
            }
            None => {
                if !self.allocate_layer_bitmap(layer_id, width, height, fill) {
                    return false;
                }
            }
        }
        self.sync_layer_image(layer_id);
        true
    }

    /// Set a layer's MainImage to `width` x `height` and adjust the layer
    /// rectangle and image offsets around it: a width or height smaller than
    /// the rectangle shrinks the rectangle and clears the matching offset, a
    /// rectangle the image no longer covers shifts the offset, then the image
    /// takes the new size. Because the rectangle only shrinks when the image
    /// is smaller, the image is guaranteed to cover it afterwards. Returns
    /// false when the layer is missing or the image cannot be resized.
    pub fn internal_set_image_size(&mut self, layer_id: u32, width: u32, height: u32) -> bool {
        let Some(layer) = self.layer_mut(layer_id) else {
            return false;
        };
        if i64::from(width) < i64::from(layer.rect.w) {
            layer.image_left = 0;
            layer.rect.w = width;
        }
        if i64::from(width) + i64::from(layer.image_left) < i64::from(layer.rect.w) {
            let left = i64::from(layer.rect.w) - i64::from(width);
            layer.image_left = left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        }
        if i64::from(height) < i64::from(layer.rect.h) {
            layer.image_top = 0;
            layer.rect.h = height;
        }
        if i64::from(height) + i64::from(layer.image_top) < i64::from(layer.rect.h) {
            let top = i64::from(layer.rect.h) - i64::from(height);
            layer.image_top = top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        }
        self.set_layer_image_size(layer_id, width, height)
    }

    /// Grow a layer's MainImage so it covers the layer rectangle and clamp
    /// `imageLeft`/`imageTop`. A layer with no MainImage is left untouched.
    pub fn layer_size_changed(&mut self, layer_id: u32) {
        let (rect_w, rect_h) = match self.layer(layer_id) {
            Some(layer) if layer.bitmap.is_some() => (layer.rect.w, layer.rect.h),
            _ => return,
        };
        self.ensure_layer_image(layer_id, rect_w, rect_h);
        let Some((bmp_w, bmp_h)) = self
            .layer(layer_id)
            .and_then(|layer| layer.bitmap)
            .and_then(|id| self.bitmap(id))
            .map(|bitmap| (bitmap.width, bitmap.height))
        else {
            return;
        };
        if let Some(layer) = self.layer_mut(layer_id) {
            if i64::from(bmp_w) + i64::from(layer.image_left) < i64::from(layer.rect.w) {
                let left = i64::from(layer.rect.w) - i64::from(bmp_w);
                layer.image_left = left.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            }
            if i64::from(bmp_h) + i64::from(layer.image_top) < i64::from(layer.rect.h) {
                let top = i64::from(layer.rect.h) - i64::from(bmp_h);
                layer.image_top = top.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            }
        }
    }

    /// Attach a freshly allocated `w` x `h` MainImage filled with `fill` to
    /// the layer, resetting the image offset. Returns false when the size is
    /// structurally impossible to allocate or the layer is missing.
    fn allocate_layer_bitmap(&mut self, layer_id: u32, w: u32, h: u32, fill: [u8; 4]) -> bool {
        let Some(bytes) = (w as usize)
            .checked_mul(h as usize)
            .and_then(|count| count.checked_mul(4))
        else {
            return false;
        };
        let mut rgba = Vec::new();
        if rgba.try_reserve_exact(bytes).is_err() {
            return false;
        }
        rgba.resize(bytes, 0);
        for chunk in rgba.as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&fill);
        }
        let bitmap_id = self.add_bitmap(w, h, rgba);
        let Some(layer) = self.layer_mut(layer_id) else {
            return false;
        };
        layer.bitmap = Some(bitmap_id);
        layer.image_left = 0;
        layer.image_top = 0;
        true
    }

    /// Refresh a layer's tracked image size and clip after its MainImage
    /// changed, and resize its province plane to match.
    fn sync_layer_image(&mut self, layer_id: u32) {
        let Some((w, h)) = self
            .layer(layer_id)
            .and_then(|layer| layer.bitmap)
            .and_then(|id| self.bitmap(id))
            .map(|bitmap| (bitmap.width, bitmap.height))
        else {
            return;
        };
        if let Some(layer) = self.layer_mut(layer_id) {
            layer.image_width = w;
            layer.image_height = h;
            layer.clip = None;
            layer.image_modified = true;
        }
        if self
            .layer(layer_id)
            .is_some_and(|layer| layer.province.is_some())
        {
            self.resize_province_image(layer_id, w, h);
        }
    }

    /// Remove a bitmap unconditionally (the low-level primitive behind
    /// [`Scene::release_bitmap`]). Keeps the id→index map consistent and
    /// bumps [`Scene::structure_revision`]. A pending decode is cancelled, so
    /// a waiter on it does not wait for pixels nobody will read. Returns true
    /// when the bitmap was present.
    pub fn remove_bitmap(&mut self, id: u32) -> bool {
        let before = self.bitmaps.len();
        let mut pending: Option<PendingImage> = None;
        self.bitmaps.retain_mut(|bitmap| {
            if bitmap.id == id {
                pending = bitmap.pending.take();
                false
            } else {
                true
            }
        });
        if self.bitmaps.len() == before {
            return false;
        }
        // The bitmap is gone: it has nothing left to upload, and the
        // texture the engine holds for it is stale.
        self.dirty_bitmaps.remove(&id);
        self.pending_bitmaps.remove(&id);
        self.removed_bitmaps.insert(id);
        if let Some(pending) = pending {
            // Another bitmap may wait for the same decode: the pixels land
            // in it too, so the decode stays alive.
            if !self.another_bitmap_waits_for(&pending, id) {
                pending.cancel();
            }
        }
        self.bitmap_index.clear();
        for (index, bitmap) in self.bitmaps.iter().enumerate() {
            self.bitmap_index.insert(bitmap.id, index);
        }
        self.touch_structure();
        true
    }

    /// Whether any live layer still references `id` as its MainImage, its
    /// subtree cache, its transition self image or a source of its effect draw.
    pub fn bitmap_referenced_by_layer(&self, id: u32) -> bool {
        self.layers
            .iter()
            .any(|layer| layer.held_bitmaps().any(|held| held == id))
    }

    /// The bitmaps the live layers hold.
    ///
    /// The engine keeps a copy of these bitmaps on the device and gives the
    /// copies of the others back, so the copies follow the layers and not
    /// the assets the game has shown. The set is the scene's own answer to
    /// "which bitmaps does the picture need".
    pub(crate) fn held_bitmaps(&self) -> Set<u32> {
        let mut held = set();
        for layer in &self.layers {
            held.extend(layer.held_bitmaps());
        }
        held
    }

    /// Register one consumer that needs this layer's subtree rendered into
    /// its cache. The composited content and the
    /// transition frame are allocated by
    /// [`crate::layer_ops::render_layer_subtree`] on the first render and by
    /// [`crate::layer_ops::ensure_transition_display`]. Returns the new count
    /// (`0` for an unknown layer).
    ///
    /// Enabling the cache does not change the layer's content, so it marks
    /// no cache stale: the content behind the cache is the one the layer
    /// already had, and it is composited when it is first needed. A content
    /// that is allocated then is composited from scratch.
    pub fn inc_cache_enabled_count(&mut self, id: u32) -> u32 {
        let Some(layer) = self.layer_mut_untracked(id) else {
            return 0;
        };
        layer.cache_enabled_count = layer.cache_enabled_count.saturating_add(1);
        let count = layer.cache_enabled_count;
        self.touch_structure();
        count
    }

    /// Release one cache consumer. The composited content and the transition
    /// frame are freed with the last one. Returns
    /// the new count (`0` for an unknown layer).
    pub fn dec_cache_enabled_count(&mut self, id: u32) -> u32 {
        self.touch_structure();
        let count = match self.layer_mut_untracked(id) {
            Some(layer) => {
                layer.cache_enabled_count = layer.cache_enabled_count.saturating_sub(1);
                layer.cache_enabled_count
            }
            None => return 0,
        };
        if count == 0 {
            let (display, content) = match self.layer_mut_untracked(id) {
                Some(layer) => {
                    // A layer keeps a recalculation region only while its
                    // caching is enabled, so the region goes with the cache:
                    // a region left behind would have the composite
                    // reconstruct that part alone and leave the rest of the
                    // content as it was.
                    layer.content_region = None;
                    (layer.cache_bitmap.take(), layer.cache_content.take())
                }
                None => (None, None),
            };
            if display != content
                && let Some(display) = display
            {
                self.release_bitmap(display);
            }
            if let Some(content) = content {
                self.release_bitmap(content);
            }
        }
        count
    }

    /// Release a bitmap when the last holder is gone.
    ///
    /// A layer's MainImage is a **refcounted** bitmap; destroying the layer
    /// drops only its own count. A bitmap id can be held by more than one
    /// owner, so freeing is conservative — the bitmap is removed
    /// only when
    /// * no live layer references it (MainImage, subtree cache or transition
    ///   self image), and
    /// * it is not owned by a script `Bitmap` object
    ///   ([`BitmapState::script_owned`]).
    ///
    /// Returns true when the bitmap was removed.
    pub fn release_bitmap(&mut self, id: u32) -> bool {
        let Some(bitmap) = self.bitmap(id) else {
            return false;
        };
        if bitmap.script_owned {
            return false;
        }
        if self.bitmap_referenced_by_layer(id) {
            return false;
        }
        if self.remove_bitmap(id) {
            log::trace!("engine.scene: released scene bitmap id={id}");
            return true;
        }
        false
    }

    /// Release a script object's claim on `id` and free the image when no
    /// layer still references it. Returns true when the bitmap was removed.
    pub fn release_script_bitmap(&mut self, id: u32) -> bool {
        if let Some(bitmap) = self.bitmaps.iter_mut().find(|bitmap| bitmap.id == id) {
            bitmap.script_owned = false;
        }
        self.release_bitmap(id)
    }

    /// Release every bitmap whose last holder has gone away. Returns the
    /// number freed. Per-layer release in [`Scene::remove_layer`] /
    /// [`Scene::destroy_layer`] is the normal path; this sweep is for a
    /// caller that tore a scene down through direct vec edits.
    pub fn collect_unused_bitmaps(&mut self) -> usize {
        let ids: Vec<u32> = self.bitmaps.iter().map(|bitmap| bitmap.id).collect();
        let mut freed = 0;
        for id in ids {
            if self.release_bitmap(id) {
                freed += 1;
            }
        }
        freed
    }

    /// The decoded-image cache byte limit (`0` when the cache is disabled or
    /// unlimited). The script-visible property uses a numeric encoding;
    /// [`Self::decoded_image_cache_limit`] exposes the typed value.
    pub fn graphic_cache_limit(&self) -> u64 {
        self.image_cache.limit.option().unwrap_or(0)
    }

    /// The typed decoded-image cache bound.
    pub fn decoded_image_cache_limit(&self) -> CacheLimit {
        self.image_cache.limit
    }

    /// Set the decoded-image cache bound. `None` disables caching, `Some(0)`
    /// keeps every entry, and `Some(n)` caps the cached bytes at `n`.
    pub fn set_decoded_image_cache_limit(&mut self, limit: impl Into<CacheLimit>) {
        self.image_cache.limit = limit.into();
        if self.image_cache.enabled() {
            self.image_cache.evict_to_limit();
        } else {
            self.clear_decoded_image_cache();
        }
    }

    /// Set the decoded-image cache byte limit: `0` disables the cache;
    /// `-1` selects the system limit; every other value — including a
    /// negative one below `-1`, which the script's unsigned parameter
    /// converts to a huge unsigned quantity — is clamped to the system limit.
    /// Entries are then evicted down to the new limit.
    ///
    /// The system limit is a fixed 512 MiB: there is no physical-memory
    /// probe, so the cap is the whole limit.
    pub fn set_graphic_cache_limit(&mut self, limit: i64) {
        const SYSTEM_LIMIT: u64 = 512 * 1024 * 1024;
        self.set_decoded_image_cache_limit(match limit {
            0 => CacheLimit::Disabled,
            -1 => CacheLimit::bytes(SYSTEM_LIMIT),
            _ => CacheLimit::bytes((limit as u64).min(SYSTEM_LIMIT)),
        });
    }

    /// Drop every decoded-image cache entry.
    pub fn clear_decoded_image_cache(&mut self) {
        self.image_cache.entries.clear();
        self.image_cache.order.clear();
        self.image_cache.total_bytes = 0;
    }

    /// Return the cached decoded image for `key`, or run `decode`, cache the
    /// result and return it.
    ///
    /// A caller receives an owned copy, so mutating the returned pixels
    /// cannot corrupt a later cache hit: the cache's shared entry is copied on
    /// write, which is observably the same. When the cache is disabled the
    /// decode
    /// always runs and nothing is stored.
    ///
    /// # Errors
    ///
    /// Returns `decode`'s error unchanged when the key is missing and the
    /// decode fails.
    pub fn cached_decoded_image<F, E>(
        &mut self,
        key: DecodedImageKey,
        decode: F,
    ) -> Result<DecodedImage, E>
    where
        F: FnOnce() -> Result<DecodedImage, E>,
    {
        if !self.image_cache.enabled() {
            return decode();
        }
        if let Some(image) = self.image_cache.take_copy(&key) {
            return Ok(image);
        }
        let image = decode()?;
        self.cache_decoded_image(key, image.clone());
        Ok(image)
    }

    /// Store `image` in the decoded-image cache under `key`.
    ///
    /// Nothing is stored while the cache is disabled. The entry replaces a
    /// previous one under the same key, and the least-recently-used entries
    /// are evicted down to the limit first — the accounting the synchronous
    /// load path uses.
    fn cache_decoded_image(&mut self, key: DecodedImageKey, image: DecodedImage) {
        if !self.image_cache.enabled() {
            return;
        }
        self.image_cache.insert(key, image);
    }

    /// The pool index of a bitmap id. Uses the id→index map, falling back to
    /// a linear scan if callers edited [`Scene::bitmaps`] directly.
    fn bitmap_position(&self, id: u32) -> Option<usize> {
        if let Some(index) = self.bitmap_index.get(&id).copied()
            && self.bitmaps.get(index).is_some_and(|b| b.id == id)
        {
            return Some(index);
        }
        self.bitmaps.iter().position(|b| b.id == id)
    }

    /// Look up a bitmap by id.
    pub fn bitmap(&self, id: u32) -> Option<&BitmapState> {
        self.bitmap_position(id)
            .and_then(|index| self.bitmaps.get(index))
    }

    /// Mutably look up a bitmap by id, bumping [`Scene::content_revision`]
    /// (every mutable access is a possible content change). The layers that
    /// draw the bitmap are marked with the area they draw from it, so their
    /// composited content is no longer current there.
    ///
    /// A dimension change is a structural change: write it through
    /// [`Scene::resize_bitmap`] or [`Scene::replace_bitmap_image`], which
    /// bump [`Scene::structure_revision`].
    pub fn bitmap_mut(&mut self, id: u32) -> Option<&mut BitmapState> {
        self.touch_content();
        self.mark_bitmap_layers_changed(id);
        self.bitmap_mut_untracked(id)
    }

    /// Mark the layers that draw the bitmap as changed: the area they draw
    /// from the bitmap is no longer current.
    ///
    /// The area is the image's placement inside the layer, clipped to the
    /// layer's own rectangle: the layer contributes nothing outside it.
    fn mark_bitmap_layers_changed(&mut self, id: u32) {
        // The layers that draw the bitmap, with the image they draw from it
        // and the placement they draw it at.
        let drawers: Vec<(u32, Option<u32>, Option<Rect>)> = self
            .layers
            .iter()
            .filter(|layer| layer.bitmap == Some(id) || layer.transition_self == Some(id))
            .map(|layer| {
                let source = if layer.transition_self.is_some() {
                    layer.transition_self
                } else {
                    layer.bitmap
                };
                (
                    layer.id,
                    source,
                    Some(Rect::new(
                        layer.image_left,
                        layer.image_top,
                        layer.image_width,
                        layer.image_height,
                    )),
                )
            })
            .collect();
        for (id, source, placed) in drawers {
            let area = match placed {
                Some(placed) => {
                    let (bitmap_w, bitmap_h) = match source {
                        Some(bitmap) => match self.bitmap(bitmap) {
                            Some(bitmap) => (bitmap.width, bitmap.height),
                            None => (0, 0),
                        },
                        None => (0, 0),
                    };
                    let width = if placed.w > 0 { placed.w } else { bitmap_w };
                    let height = if placed.h > 0 { placed.h } else { bitmap_h };
                    let placed = Rect::new(placed.x, placed.y, width, height);
                    let own = Rect::new(
                        0,
                        0,
                        self.layer(id).map_or(0, |layer| layer.rect.w),
                        self.layer(id).map_or(0, |layer| layer.rect.h),
                    );
                    placed.intersection(&own)
                }
                None => None,
            };
            if let Some(area) = area {
                self.extend_layer_region(id, area, ChangeScope::Content);
            }
        }
    }

    /// Replace a bitmap's image with `width` x `height` RGBA pixels, marking
    /// it dirty. A changed size is structural (the projection reads the
    /// bitmap dimensions through the layer's image size), so it bumps
    /// [`Scene::structure_revision`]; every replace bumps
    /// [`Scene::content_revision`]. Script ownership is left alone. Returns
    /// `false` when the bitmap is gone.
    ///
    /// A pending decode is cancelled: the replaced image supersedes it, and
    /// a waiter on it sees the cancellation instead of the stale pixels. A
    /// decode another bitmap waits for is left alone.
    pub fn replace_bitmap_image(
        &mut self,
        id: u32,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> bool {
        let current = self
            .bitmap(id)
            .map(|bitmap| ((bitmap.width, bitmap.height), bitmap.pending.clone()));
        let Some((previous, pending)) = current else {
            return false;
        };
        // The decode the bitmap carries is superseded by the replaced image,
        // unless another bitmap waits for the same decode.
        let cancel_pending = pending
            .as_ref()
            .is_some_and(|pending| !self.another_bitmap_waits_for(pending, id));
        let Some(bitmap) = self.bitmap_mut(id) else {
            return false;
        };
        if let Some(pending) = bitmap.pending.take()
            && cancel_pending
        {
            pending.cancel();
        }
        bitmap.width = width;
        bitmap.height = height;
        bitmap.rgba = rgba;
        bitmap.mark_dirty();
        // The replaced image supersedes the decode: the bitmap waits for no
        // decode now.
        self.pending_bitmaps.remove(&id);
        if previous != (width, height) {
            self.touch_structure();
        }
        true
    }

    /// Mutably look up a bitmap by id without bumping either revision or the
    /// content generation. Used by a pass that writes one bitmap many times
    /// and reports the change once.
    ///
    /// A mutable access is a possible content change, so the bitmap joins
    /// [`Scene::dirty_bitmaps`]: the upload pass walks that set instead of
    /// the bitmap table. The set is the only record of the bitmaps the
    /// upload pass has to look at.
    pub(crate) fn bitmap_mut_untracked(&mut self, id: u32) -> Option<&mut BitmapState> {
        let index = self.bitmap_position(id)?;
        self.dirty_bitmaps.insert(id);
        self.bitmaps.get_mut(index)
    }

    /// Borrow the composite target `dst` mutably and one source `src`
    /// immutably at the same time. Unlike [`Scene::bitmap_mut`] this bumps
    /// neither revision nor a content generation: a composite takes one
    /// mutable borrow per pass and samples many sources. It does mark the
    /// scene changed, because the composite writes the target's pixels.
    /// Returns `None` when an id is missing or `dst` and `src` are the
    /// same bitmap, because a composite never samples the bitmap it writes.
    pub fn bitmap_mut_with_source(
        &mut self,
        dst: u32,
        src: u32,
    ) -> Option<(&mut BitmapState, &BitmapState)> {
        self.mark_dirty();
        let di = self.bitmap_position(dst)?;
        let si = self.bitmap_position(src)?;
        if di == si {
            return None;
        }
        self.dirty_bitmaps.insert(dst);
        let (left, right) = self.bitmaps.split_at_mut(di);
        let (dst_slice, right) = right.split_at_mut(1);
        let source = if si < di {
            &left[si]
        } else {
            &right[si - di - 1]
        };
        Some((&mut dst_slice[0], source))
    }

    /// Borrow `dst` mutably and `src1`/`src2` immutably at the same time. The
    /// two sources may alias each other. Returns `None` when an id is missing
    /// or `dst` aliases a source; callers then take a copying path. Unlike
    /// [`Scene::bitmap_mut`] this does not bump [`Scene::content_revision`]: a
    /// whole-subtree transition rewrites the same frame bitmap every tick
    /// without changing the scene graph. It does mark the scene changed,
    /// because the transition rewrites the frame's pixels.
    pub fn bitmap_mut_with_refs(
        &mut self,
        dst: u32,
        src1: u32,
        src2: u32,
    ) -> Option<(&mut BitmapState, &BitmapState, &BitmapState)> {
        self.mark_dirty();
        let di = self.bitmaps.iter().position(|b| b.id == dst)?;
        let a = self.bitmaps.iter().position(|b| b.id == src1)?;
        let b = self.bitmaps.iter().position(|b| b.id == src2)?;
        if di == a || di == b {
            return None;
        }
        self.dirty_bitmaps.insert(dst);
        let (left, right) = self.bitmaps.split_at_mut(di);
        let (dst_slice, right) = right.split_at_mut(1);
        let a_ref: &BitmapState = if a < di { &left[a] } else { &right[a - di - 1] };
        let b_ref: &BitmapState = if b < di { &left[b] } else { &right[b - di - 1] };
        Some((&mut dst_slice[0], a_ref, b_ref))
    }

    /// Set the frame bitmap a whole-subtree transition draws, without
    /// touching the composited content. Bumps [`Scene::structure_revision`]
    /// only when the id actually changes. The replaced bitmap is released
    /// once nothing else references it.
    pub fn set_cache_bitmap(&mut self, id: u32, bitmap: Option<u32>) {
        let mut replaced = None;
        let changed = match self.layer_mut_untracked(id) {
            Some(layer) if layer.cache_bitmap != bitmap => {
                replaced = layer.cache_bitmap;
                layer.cache_bitmap = bitmap;
                true
            }
            _ => false,
        };
        if changed {
            self.touch_structure();
            if let Some(old) = replaced {
                self.release_bitmap(old);
            }
        }
    }

    /// Set the image drawn in place of this layer's own image, without
    /// touching its subtree. Bumps [`Scene::structure_revision`] and marks
    /// the layer's cache and every caching ancestor's stale when the id
    /// actually changes; a cache that already composited the previous source
    /// must not keep showing it. The replaced bitmap is released once nothing
    /// else references it.
    pub fn set_transition_self_image(&mut self, id: u32, bitmap: Option<u32>) {
        let mut replaced = None;
        let changed = match self.layer_mut_untracked(id) {
            Some(layer) if layer.transition_self != bitmap => {
                replaced = layer.transition_self;
                layer.transition_self = bitmap;
                true
            }
            _ => false,
        };
        if changed {
            self.mark_layer_changed(id);
            self.touch_structure();
            if let Some(old) = replaced {
                self.release_bitmap(old);
            }
        }
    }

    /// Set (or clear) the custom-shader draw a running transition composites
    /// on `id`.
    ///
    /// A changed draw bumps [`Scene::structure_revision`], so the projection
    /// redraws it. The draw is a display of the layer's content, not the
    /// content itself: the layer's composited subtree and every caching
    /// ancestor's stay reusable instead of being recomposited every tick. A
    /// source the outgoing draw named and the new one does not is released
    /// once nothing else holds it; the transition's own sources keep their
    /// owners' references.
    pub fn set_effect(&mut self, id: u32, effect: Option<EffectDraw>) {
        let cleared = effect.is_none();
        let kept: Vec<u32> = effect
            .as_ref()
            .map(|effect| effect.bitmaps().collect())
            .unwrap_or_default();
        let unchanged = match self.layer(id) {
            Some(layer) => layer.effect.as_ref() == effect.as_ref(),
            None => true,
        };
        let mut replaced = None;
        let changed = if unchanged {
            false
        } else if let Some(layer) = self.layer_mut_untracked(id) {
            replaced = layer.effect.take();
            layer.effect = effect;
            true
        } else {
            false
        };
        if changed {
            if cleared {
                // The layer returns to drawing its own subtree: a cache kept
                // from before the transition (or the one its transition ran
                // through) is stale now, so resume from a fresh composite.
                self.mark_layer_changed(id);
            }
            self.touch_structure();
            if let Some(replaced) = replaced {
                for bitmap in replaced.bitmaps() {
                    if kept.contains(&bitmap) {
                        continue;
                    }
                    self.release_bitmap(bitmap);
                }
            }
        }
    }

    /// Registers a source a draw list reads and returns its id.
    ///
    /// The scene owns the source: a list that names it keeps its pixels
    /// alive, and a backend that draws the list has them to draw from. The
    /// source is not a layer image, so the frame does not upload it; a
    /// backend that draws a list uploads the sources it draws from.
    ///
    /// The pixels are taken at the scene's current content revision, and
    /// that revision is what tells the upload whether the source's texture
    /// holds them.
    pub fn add_draw_source(&mut self, pixels: std::sync::Arc<BitmapState>) -> u32 {
        let id = self.next_draw_source;
        self.next_draw_source += 1;
        self.draw_sources.insert(id, pixels);
        self.draw_source_revisions.insert(
            id,
            DrawSourceRevision {
                content: self.content_revision,
                filled: None,
            },
        );
        id
    }

    /// Releases a source no draw list reads any more.
    ///
    /// The source's texture goes with it: the copy of the pixels of a source
    /// nobody draws any more is not needed, and the descriptor set it holds
    /// is the device's scarcest resource.
    ///
    /// Returns whether the source was there.
    pub fn release_draw_source(&mut self, id: u32) -> bool {
        let released = self.draw_sources.remove(&id).is_some();
        self.draw_source_revisions.remove(&id);
        if let Some(texture) = self.draw_textures.remove(&id) {
            self.released_draw_textures.push(texture);
        }
        released
    }

    /// Releases every source the `keep` list does not name.
    ///
    /// The sources a pose registers are the tinted icons a cache holds and
    /// the surfaces the pose composited. The caller passes the ids that are
    /// still live, and the rest of the table goes.
    ///
    /// The textures of the released sources go with them: a copy of pixels
    /// no draw list reads any more is not needed, and the descriptor set it
    /// holds is the device's scarcest resource. The scene cannot free a
    /// texture — the engine owns the device — so the released ones are
    /// handed over with [`Self::take_released_draw_textures`].
    pub fn prune_draw_sources(&mut self, keep: &[u32]) {
        self.draw_sources.retain(|id, _| keep.contains(id));
        self.draw_source_revisions.retain(|id, _| keep.contains(id));
        let released: Vec<u32> = self
            .draw_textures
            .keys()
            .copied()
            .filter(|id| !keep.contains(id))
            .collect();
        for id in released {
            if let Some(texture) = self.draw_textures.remove(&id) {
                self.released_draw_textures.push(texture);
            }
        }
    }

    /// The textures of the draw sources that were released.
    ///
    /// The engine takes them and drops them: the scene holds no device, so
    /// it cannot free a texture itself.
    pub fn take_released_draw_textures(&mut self) -> Vec<Texture> {
        std::mem::take(&mut self.released_draw_textures)
    }

    /// Replaces the draw list the layer's image is composed from.
    ///
    /// The list is per-frame content: the pose that was composed replaces
    /// the one before it, and the renderer draws the list once.
    pub fn set_layer_draws(&mut self, layer_id: u32, draws: Vec<crate::layer_ops::DrawOp>) {
        if let Some(layer) = self.layer_mut_untracked(layer_id) {
            layer.draws = draws;
        }
    }

    /// States the colour the layer's pose surface is cleared with.
    ///
    /// The pose lives on the surface, and the surface is what the pose is
    /// composited onto, so the clear belongs to the surface: the layer's own
    /// image keeps the content the pose is drawn over. `None` clears nothing,
    /// and the pose accumulates on the surface the way the earlier frames
    /// left it.
    ///
    /// The caller states the clear whenever it states a pose, so the surface
    /// never carries the clear of an earlier pose.
    pub fn set_layer_pose_clear(&mut self, layer_id: u32, clear: Option<[u8; 4]>) {
        if let Some(layer) = self.layer_mut_untracked(layer_id) {
            layer.pose_clear = clear;
        }
    }

    /// The draw list the layer's image is composed from.
    pub fn layer_draws(&self, layer_id: u32) -> &[crate::layer_ops::DrawOp] {
        match self.layer_position(layer_id) {
            Some(index) => &self.layers[index].draws,
            None => &[],
        }
    }

    /// Draws a list of draw operations onto `dst`.
    ///
    /// The destination is the caller's own bitmap and the sources are the
    /// scene's, so the two are borrowed at once.
    pub fn draw_ops_into(&self, dst: &mut BitmapState, ops: &[crate::layer_ops::DrawOp]) {
        crate::layer_ops::draw_ops(dst, ops, &self.draw_sources);
    }

    /// Draws the layer's draw list on the backend and brings the result back
    /// into the layer's own image.
    ///
    /// The list is the pose the layer shows. The backend draws it into an
    /// offscreen surface that holds the layer's own pixels, so the draws
    /// composite onto the pixels the layer already shows — the accumulation
    /// the earlier frames left there — exactly as the CPU pass composites
    /// them onto the layer's image. The surface is read back and the region
    /// it covers replaces the layer's image there, so the image keeps holding
    /// the pose and a script that reads a pixel reads the pose's pixels.
    ///
    /// The surface holds the layer's pixels in the premultiplied form the
    /// backend's composite works in, and the pixels read back are
    /// un-premultiplied, so the image holds the same straight-alpha pixels
    /// the CPU pass leaves there.
    ///
    /// Returns whether the list was drawn. A backend that cannot draw the
    /// list reports the failure; the caller draws the list on the CPU
    /// instead.
    pub fn draw_layer_draws_gpu(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        layer_id: u32,
    ) -> Result<bool, RenderError> {
        let Some(bitmap_id) = self.layer(layer_id).and_then(|layer| layer.bitmap) else {
            return Ok(false);
        };
        let Some(layer_index) = self.layer_position(layer_id) else {
            return Ok(false);
        };
        // The list is taken out for the call, because the call writes the
        // scene's own fields while the list is read.
        let ops = std::mem::take(&mut self.layers[layer_index].draws);
        let clear = self.layers[layer_index].pose_clear;
        let drawn = self.draw_ops_gpu(pipeline, state, &ops, bitmap_id, clear);
        self.layers[layer_index].draws = ops;
        drawn
    }

    /// The layers that carry a draw list, in layer order.
    pub fn layers_with_draws(&self) -> Vec<u32> {
        self.layers
            .iter()
            .filter(|layer| !layer.draws.is_empty())
            .map(|layer| layer.id)
            .collect()
    }

    /// Draws a list on the backend and leaves the pose on the layer's
    /// surface.
    ///
    /// The steps are the backend's own: the sources are uploaded, the
    /// surface the pose is drawn into is created, the list is drawn into
    /// it, and the surface's pixels are copied into the texture the layer's
    /// render tree samples.
    ///
    /// The surface holds the pose the earlier frames left there, so the pose
    /// accumulates on it exactly as it accumulates on the CPU. A clear fills
    /// the surface with its colour before the pose is drawn, so the pose
    /// does not accumulate on what the earlier frames left there. The
    /// layer's own image is not written: the render tree draws the pose over
    /// the image, and a script that reads the pixels brings the two
    /// together on demand.
    fn draw_ops_gpu(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        ops: &[crate::layer_ops::DrawOp],
        bitmap_id: u32,
        clear: Option<[u8; 4]>,
    ) -> Result<bool, RenderError> {
        if ops.is_empty() {
            return Ok(false);
        }
        let Some(bitmap) = self.bitmap(bitmap_id) else {
            return Ok(false);
        };
        let (bitmap_width, bitmap_height) = (bitmap.width, bitmap.height);
        if bitmap_width == 0 || bitmap_height == 0 {
            return Ok(false);
        }
        // The sources the list reads are uploaded into textures the backend
        // samples. A source that has no texture is not drawn.
        let textures = self.draw_source_textures(pipeline, state, ops)?;
        // The surface the pose is drawn into: it holds the pose the earlier
        // frames left there.
        let (target, texture) =
            self.pose_surface(pipeline, state, bitmap_id, bitmap_width, bitmap_height)?;
        // The tree the backend draws: the pose's own draws, in the layer's
        // own coordinates, over the pose the earlier frames left there.
        let mut tree = crate::layer_ops::draw_ops_scene(ops, &textures);
        // The clear: the surface is filled with the colour before the pose
        // is drawn, so the pose does not accumulate on the pixels the
        // earlier frames left there. A surface that was never drawn into
        // holds undefined pixels, so the first draw starts it transparent:
        // the surface then holds the pose and nothing else.
        let fill = match clear {
            Some(colour) => Some(colour),
            None if !self.surface_drawn(bitmap_id) => Some([0, 0, 0, 0]),
            None => None,
        };
        if let Some(colour) = fill {
            let colour = premultiplied(colour);
            let start = RenderNode {
                content: RenderContent::Solid([
                    f32::from(colour[0]) / 255.0,
                    f32::from(colour[1]) / 255.0,
                    f32::from(colour[2]) / 255.0,
                    f32::from(colour[3]) / 255.0,
                ]),
                dst: RectF::new(0.0, 0.0, bitmap_width as f32, bitmap_height as f32),
                blend: BlendMode::Replace,
                ..RenderNode::default()
            };
            let start_id = tree.push(start);
            let root = tree.root;
            if let Some(root) = tree.node_mut(root) {
                root.children.insert(0, start_id);
            }
            self.mark_surface_drawn(bitmap_id);
        }
        render_to_target(pipeline, state, &target, &tree)?;
        // The copy: the surface's pixels into the texture the layer's render
        // tree samples. The pose never travels back to the host.
        copy_render_target_to_texture(pipeline, state, &target, &texture)?;
        // The pose is new: the pixels a reader holds are the pose's only
        // until it is drawn again.
        let revision = self.pose_revisions.entry(bitmap_id).or_insert(0);
        *revision = revision.wrapping_add(1);
        Ok(true)
    }

    /// The textures the draw sources are sampled from.
    ///
    /// A source that already has a texture of its own size keeps it; a
    /// source whose texture is missing or has another size gets a new one.
    ///
    /// The pixels are sent when the source's content revision moved past
    /// the revision its texture was filled at. A source whose pixels did not
    /// change keeps the texture it has, so the picture the backend draws is
    /// the same and the pixels are not sent again.
    fn draw_source_textures(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        ops: &[crate::layer_ops::DrawOp],
    ) -> Result<Map<u32, Texture>, RenderError> {
        let mut textures: Map<u32, Texture> = map();
        for op in ops {
            let Some(id) = op.source() else {
                continue;
            };
            if textures.contains_key(&id) {
                continue;
            }
            // The source is cloned out of the table, because the table is
            // written below and the borrow would outlive it.
            let Some(source) = self.draw_sources.get(&id).cloned() else {
                continue;
            };
            if source.width == 0 || source.height == 0 {
                continue;
            }
            let existing = self.draw_textures.get(&id).cloned();
            let (texture, created) = match existing {
                Some(texture)
                    if texture.width() == source.width && texture.height() == source.height =>
                {
                    (texture, false)
                }
                _ => {
                    let texture =
                        create_texture(pipeline, TextureDesc::new(source.width, source.height))?;
                    self.draw_textures.insert(id, texture.clone());
                    (texture, true)
                }
            };
            // A texture that was just created holds none of the source's
            // pixels, so it is filled whatever the revisions say. The
            // revision is cleared before the upload, so a failed upload is
            // sent again.
            if created && let Some(revision) = self.draw_source_revisions.get_mut(&id) {
                revision.filled = None;
            }
            let revision = self.draw_source_revisions.get(&id).copied();
            let stale = match revision {
                Some(revision) => revision.filled != Some(revision.content),
                // A source the revisions do not name was never registered,
                // and its pixels are sent: that is the safe direction.
                None => true,
            };
            if stale {
                upload_texture(
                    pipeline,
                    state,
                    &texture,
                    PixelRegion::new(0, 0, source.width, source.height),
                    source.rgba.as_slice(),
                )?;
                if let Some(mut revision) = revision {
                    revision.filled = Some(revision.content);
                    self.draw_source_revisions.insert(id, revision);
                }
            }
            textures.insert(id, texture);
        }
        Ok(textures)
    }

    /// The surface a layer's pose is drawn into.
    ///
    /// The surface is the size of the layer's image, which covers every
    /// pixel the pose can reach, and it is created once: the pose animates,
    /// so the region the draws cover changes every frame, and a surface
    /// that followed the region would be created and destroyed every frame.
    fn pose_surface(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        bitmap_id: u32,
        width: u32,
        height: u32,
    ) -> Result<(RenderTarget, Texture), RenderError> {
        let fits = self
            .pose_surfaces
            .get(&bitmap_id)
            .is_some_and(|surface| surface.width >= width && surface.height >= height);
        if !fits {
            if let Some(surface) = self.pose_surfaces.remove(&bitmap_id) {
                destroy_render_target(pipeline, state, surface.target);
                drop_texture(pipeline, state, surface.texture);
            }
            let target = create_render_target(pipeline, RenderTargetDesc::new(width, height))?;
            let texture = create_texture(pipeline, TextureDesc::new(width, height))?;
            self.pose_surfaces.insert(
                bitmap_id,
                PoseSurface {
                    target,
                    texture,
                    width,
                    height,
                    drawn: false,
                },
            );
        }
        let Some(surface) = self.pose_surfaces.get(&bitmap_id) else {
            return Err(RenderError::InvalidArgument {
                message: "the pose surface of a layer disappeared".to_owned(),
            });
        };
        Ok((surface.target.clone(), surface.texture.clone()))
    }

    /// Whether the pose was drawn onto the surface.
    fn surface_drawn(&self, bitmap_id: u32) -> bool {
        self.pose_surfaces
            .get(&bitmap_id)
            .is_some_and(|surface| surface.drawn)
    }

    /// Records that the pose was drawn onto the surface.
    fn mark_surface_drawn(&mut self, bitmap_id: u32) {
        if let Some(surface) = self.pose_surfaces.get_mut(&bitmap_id) {
            surface.drawn = true;
        }
    }

    /// Whether the bitmap shows a pose on the backend.
    pub fn has_pose(&self, bitmap_id: u32) -> bool {
        self.pose_surfaces.contains_key(&bitmap_id)
    }

    /// Copies the pose of `source` into the pose of `dest`, on the device.
    ///
    /// The pose lives on the backend, so the copy stays there: the pixels
    /// never reach the host. The destination's pose surface is created when
    /// it has none, and the source's pose is copied into it, so the
    /// destination shows the same picture the source shows.
    ///
    /// Returns whether the destination shows the source's pose: a source
    /// with no pose leaves the destination with none, and a copy that the
    /// backend refuses leaves the destination's own pose alone.
    pub fn copy_pose_on_device(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        source: u32,
        dest: u32,
    ) -> Result<bool, RenderError> {
        let Some(source_surface) = self.pose_surfaces.get(&source).cloned() else {
            // The source shows no pose: the destination shows none either.
            self.drop_pose_surface(pipeline, state, dest);
            return Ok(true);
        };
        let (width, height) = (source_surface.width, source_surface.height);
        // The destination's surface is the source's size: the copy fills it
        // whole, and a surface of another size would hold the pose at the
        // wrong scale.
        let (target, texture) = self.pose_surface(pipeline, state, dest, width, height)?;
        // The copy: the source's surface into the destination's surface, and
        // that surface into the texture the destination's render tree samples.
        copy_render_target_to_render_target(pipeline, state, &source_surface.target, &target)?;
        copy_render_target_to_texture(pipeline, state, &target, &texture)?;
        self.mark_surface_drawn(dest);
        // The pose is new: the pixels a reader holds are the pose's only
        // until it is drawn again.
        let revision = self.pose_revisions.entry(dest).or_insert(0);
        *revision = revision.wrapping_add(1);
        Ok(true)
    }

    /// The texture the layer's pose is sampled from, and the rectangle it
    /// covers in the layer's own pixels.
    ///
    /// The pose lives on the backend, so the layer's render tree draws it
    /// over the layer's own image.
    pub fn layer_pose(&self, layer_id: u32) -> Option<(Texture, RectF)> {
        let bitmap_id = self.layer(layer_id).and_then(|layer| layer.bitmap)?;
        let surface = self.pose_surfaces.get(&bitmap_id)?;
        Some((
            surface.texture.clone(),
            RectF::new(0.0, 0.0, surface.width as f32, surface.height as f32),
        ))
    }

    /// Reads the pose surface back, and un-premultiplies what it holds.
    ///
    /// The pose lives on the backend, so the pixels are read back when a
    /// script asks for them. A layer that shows no pose reads nothing.
    pub fn read_pose_pixels(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        bitmap_id: u32,
    ) -> Result<Option<Vec<u8>>, RenderError> {
        self.read_pose_pixels_inner(pipeline, state, bitmap_id)
    }

    fn read_pose_pixels_inner(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        bitmap_id: u32,
    ) -> Result<Option<Vec<u8>>, RenderError> {
        let Some(surface) = self.pose_surfaces.get(&bitmap_id) else {
            return Ok(None);
        };
        let target = surface.target.clone();
        let (width, height) = (surface.width, surface.height);
        // The read-back: the surface's pixels are premultiplied, and the
        // image holds straight-alpha pixels.
        let mut pose = vec![0u8; width as usize * height as usize * 4];
        read_render_target(
            pipeline,
            state,
            &target,
            PixelRegion::new(0, 0, width, height),
            &mut pose,
        )?;
        unpremultiply_region(&mut pose);
        Ok(Some(pose))
    }

    /// The image's pixels with the pose composited over them.
    ///
    /// The image is not written: the pose is composited over the image's own
    /// pixels, so a second read brings the same pixels and the pose is not
    /// composited twice.
    pub fn compose_pose_pixels(
        &mut self,
        bitmap_id: u32,
        pose: &[u8],
    ) -> Result<Option<Vec<u8>>, RenderError> {
        self.compose_pose_pixels_inner(bitmap_id, pose)
    }

    fn compose_pose_pixels_inner(
        &mut self,
        bitmap_id: u32,
        pose: &[u8],
    ) -> Result<Option<Vec<u8>>, RenderError> {
        let Some(surface) = self.pose_surfaces.get(&bitmap_id) else {
            return Ok(None);
        };
        let (pose_width, pose_height) = (surface.width, surface.height);
        let Some(image) = self.bitmap(bitmap_id) else {
            return Ok(None);
        };
        let width = image.width;
        if pose_width > width || pose_height > image.height {
            return Ok(None);
        }
        let expected = pose_width as usize * pose_height as usize * 4;
        if pose.len() != expected {
            return Ok(None);
        }
        let mut pixels = image.rgba.clone();
        composite_pose_over(&mut pixels, width, pose, pose_width, pose_height);
        Ok(Some(pixels))
    }

    /// Drops the pose surface of a bitmap, so the layer's image carries
    /// the pose alone.
    ///
    /// A host that cannot draw the pose on the backend draws it on the CPU,
    /// and the image is then the whole picture: the pose surface would
    /// double it. The structure changes, so the layer's render tree is
    /// projected again without the pose.
    pub fn drop_pose_surface(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        bitmap_id: u32,
    ) -> bool {
        let Some(surface) = self.pose_surfaces.remove(&bitmap_id) else {
            return false;
        };
        destroy_render_target(pipeline, state, surface.target);
        drop_texture(pipeline, state, surface.texture);
        self.touch_structure();
        true
    }

    /// Installs the backend that reads a pose surface back.
    pub fn set_pose_sync(&mut self, sync: PoseSync) {
        self.pose_sync = Some(sync);
    }

    /// Asks the engine to composite `root`'s subtree on the device.
    ///
    /// The request is served by the engine, which owns the device: the scene
    /// never holds it, so the scene stays `Send`. The engine runs the
    /// request on the frame thread, after the upward hook and before the
    /// frame is drawn, so the composite reaches the picture the frame
    /// presents.
    pub fn request_device_composite(&mut self, root: u32) {
        let request = DeviceRequest::Composite(root);
        if self.device_requests.contains(&request) {
            // The request is already pending: the engine runs it once.
            return;
        }
        self.device_requests.push(request);
    }

    /// Asks the engine to release the surface `layer`'s composite was drawn
    /// into.
    ///
    /// The transition's teardown asks for it for its two endpoints, so the
    /// surfaces a transition needed do not outlive it.
    pub fn request_device_surface_release(&mut self, layer: u32) {
        let request = DeviceRequest::ReleaseSurface(layer);
        if self.device_requests.contains(&request) {
            // The request is already pending: the engine runs it once.
            return;
        }
        self.device_requests.push(request);
    }

    /// The device work the compatibility layer asked for.
    ///
    /// The engine takes the requests and runs them with its device.
    pub fn take_device_requests(&mut self) -> Vec<DeviceRequest> {
        std::mem::take(&mut self.device_requests)
    }

    /// Asks the device to copy the source bitmap's pose into the
    /// destination bitmap's.
    ///
    /// The pose lives on the backend, so the copy is the device's work: the
    /// scene holds the request and the engine runs it with the device. The
    /// request is served before the frame is projected, so the destination's
    /// render tree samples the pose the copy put there.
    pub fn request_pose_copy(&mut self, source: u32, dest: u32) {
        self.device_requests
            .push(DeviceRequest::CopyPose { source, dest });
    }

    /// The bitmap a layer's subtree composites into.
    ///
    /// The trivial subtree's content is the layer's own image: nothing is
    /// composited, and the image is the content. Every other subtree
    /// composites into the layer's content bitmap, which is allocated when it
    /// is not there yet.
    ///
    /// The content's identity is settled without touching a pixel: the
    /// device path needs the bitmap the composite writes into, and it draws
    /// the tree on the device rather than on the CPU.
    pub fn subtree_content_id(&mut self, root: u32) -> Option<u32> {
        crate::layer_ops::subtree_content_id(self, root)
    }

    /// The pixels a script reads for a bitmap: the layer's image with the
    /// pose composited over it.
    ///
    /// The pose lives on the backend, so the pixels are read back when a
    /// script asks for them. A host that draws no pose has nothing to add,
    /// and the image's own pixels are the answer.
    ///
    /// A layer that shows no pose reads nothing: the check is the first
    /// thing that happens, and the seam is not called.
    ///
    /// The pixels are a copy of the cached ones, so a second read copies the
    /// cache and not the device.
    pub fn read_pixels(&mut self, bitmap_id: u32) -> Result<Option<Vec<u8>>, String> {
        if !self.sync_pose_pixels(bitmap_id)? {
            return Ok(None);
        }
        Ok(self
            .pose_pixels
            .get(&bitmap_id)
            .map(|(_, pixels)| pixels.clone()))
    }

    /// One pixel a script reads for a bitmap: the layer's image with the pose
    /// composited over it.
    ///
    /// The pixel is borrowed out of the cached pixels, so a single-pixel read
    /// copies nothing.
    pub fn read_pixel(
        &mut self,
        bitmap_id: u32,
        x: i32,
        y: i32,
    ) -> Result<Option<[u8; 4]>, String> {
        if !self.sync_pose_pixels(bitmap_id)? {
            return Ok(None);
        }
        // The image's own size: the cached pixels have its layout.
        let Some((width, height)) = self
            .bitmap(bitmap_id)
            .map(|image| (image.width, image.height))
        else {
            return Ok(None);
        };
        let (Ok(column), Ok(row)) = (u32::try_from(x), u32::try_from(y)) else {
            return Ok(None);
        };
        if column >= width || row >= height {
            return Ok(None);
        }
        let index = (row as usize * width as usize + column as usize) * 4;
        let Some(pixel) = self
            .pose_pixels
            .get(&bitmap_id)
            .and_then(|(_, pixels)| pixels.get(index..index + 4))
        else {
            return Ok(None);
        };
        Ok(Some([pixel[0], pixel[1], pixel[2], pixel[3]]))
    }

    /// Brings the cached pixels up to date, and says whether there are any.
    ///
    /// A layer that shows no pose reads nothing: the check is the first
    /// thing that happens, and the seam is not called. A cache that is
    /// current answers from it, and the seam is not called either. Only a
    /// stale cache reads the pose surface back.
    ///
    /// The answer is whether the cache holds pixels: a bitmap that shows no
    /// pose has none.
    fn sync_pose_pixels(&mut self, bitmap_id: u32) -> Result<bool, String> {
        if !self.pose_surfaces.contains_key(&bitmap_id) {
            return Ok(false);
        }
        let revision = self.pose_revisions.get(&bitmap_id).copied().unwrap_or(0);
        if let Some((cached, _)) = self.pose_pixels.get(&bitmap_id)
            && *cached == revision
        {
            return Ok(true);
        }
        // The seam: the engine reads the surface back and composites the
        // pose over the image's pixels.
        let Some(mut sync) = self.pose_sync.take() else {
            return Ok(false);
        };
        let result = sync(bitmap_id);
        self.pose_sync = Some(sync);
        let Some(pixels) = result? else {
            self.pose_pixels.remove(&bitmap_id);
            return Ok(false);
        };
        self.pose_pixels.insert(bitmap_id, (revision, pixels));
        Ok(true)
    }

    /// Draws the layer's draw list into the layer's own image.
    ///
    /// The list is the pose the layer shows, and the image is what the pose
    /// is composited onto: the image keeps the pixels the earlier frames
    /// left there, so the pose accumulates frame to frame. A list that names
    /// a clear fills the image with that colour first, so the pose does not
    /// accumulate on the pixels the earlier frames left there. Returns
    /// whether the list was drawn.
    pub fn draw_layer_draws(&mut self, layer_id: u32) -> bool {
        let Some(bitmap) = self.layer(layer_id).and_then(|layer| layer.bitmap) else {
            return false;
        };
        let Some(index) = self.bitmap_position(bitmap) else {
            return false;
        };
        let Some(layer_index) = self.layer_position(layer_id) else {
            return false;
        };
        self.mark_bitmap_layers_changed(bitmap);
        self.dirty_bitmaps.insert(bitmap);
        // The destination, the list and the sources are three different
        // fields of the scene, so all three are borrowed at once.
        let destination = &mut self.bitmaps[index];
        let ops = &self.layers[layer_index].draws;
        let sources = &self.draw_sources;
        // The clear: the image is what the pose is composited onto, so the
        // colour fills it before the pose is drawn.
        if let Some(colour) = self.layers[layer_index].pose_clear {
            let (width, height) = (destination.width, destination.height);
            crate::raster::fill_rect_replace(destination, 0, 0, width, height, colour);
        }
        crate::layer_ops::draw_ops(destination, ops, sources);
        true
    }

    /// The custom-shader draw a transition composites at its current phase,
    /// or `None` when this build cannot draw it.
    ///
    /// `None` means the transition blends on the CPU: the kind has no program,
    /// or the scene has no pipeline for the program's blend.
    pub fn transition_effect_draw(
        &self,
        trans: &Trans,
        src1: u32,
        src2: u32,
        size: (u32, u32),
        covers_layer: bool,
    ) -> Option<EffectDraw> {
        let draw = trans.effect_draw(src1, src2, size, covers_layer)?;
        // Every pass must name a program the scene can draw; a draw that
        // names one it cannot is not drawn at all, and the transition falls
        // back to the CPU blend.
        if draw
            .passes
            .iter()
            .all(|pass| self.effect_pipelines.contains(pass.program))
        {
            Some(draw)
        } else {
            None
        }
    }

    /// Clear a bitmap's [`BitmapState::dirty`] flag and its
    /// [`BitmapState::dirty_region`] without bumping either revision. Called
    /// by the projection after a texture upload; the flag is backend
    /// bookkeeping, not a scene change.
    ///
    /// The bitmap also leaves [`Scene::dirty_bitmaps`]: its pixels are on the
    /// texture, so the next upload pass has nothing to do for it.
    pub fn set_bitmap_clean(&mut self, id: u32) -> bool {
        let Some(bitmap) = self.bitmap_record_mut(id) else {
            return false;
        };
        bitmap.dirty = false;
        bitmap.dirty_region = None;
        self.dirty_bitmaps.remove(&id);
        true
    }

    /// Marks a bitmap's dirty region as the whole bitmap.
    ///
    /// The frame's upload sends every pixel of a bitmap whose texture was
    /// just created, because the rest of a new texture is undefined until
    /// its first copy. Marking the bitmap wholly keeps a retry of that
    /// upload whole as well.
    ///
    /// The bitmap is dirty afterwards, whether it was before or not: the
    /// copy it has on the device holds nothing yet, and a bitmap that is not
    /// dirty is not uploaded again.
    pub fn mark_bitmap_whole(&mut self, id: u32) -> bool {
        let Some(bitmap) = self.bitmap_record_mut(id) else {
            return false;
        };
        bitmap.dirty = true;
        bitmap.dirty_region = None;
        self.dirty_bitmaps.insert(id);
        true
    }

    /// The bitmaps whose pixels changed since the last upload, in id order.
    ///
    /// The scene keeps every bitmap it handed out for mutation, because a
    /// mutable access is a possible content change. The ones whose pixels
    /// did not change are not dirty and leave the set here, so the set holds
    /// the bitmaps the upload pass has to look at and nothing else.
    pub fn dirty_bitmaps_for_upload(&mut self) -> Vec<u32> {
        let candidates: Vec<u32> = self.dirty_bitmaps.iter().copied().collect();
        let mut dirty = Vec::with_capacity(candidates.len());
        for id in candidates {
            let changed = self.bitmap(id).is_some_and(|bitmap| bitmap.dirty);
            if changed {
                dirty.push(id);
            } else {
                self.dirty_bitmaps.remove(&id);
            }
        }
        dirty
    }

    /// Whether any bitmap waits for a decode.
    ///
    /// The frame resolves the bitmaps the scene knows to be decoding; the
    /// bitmap table is not walked to find them.
    pub fn has_pending_images(&self) -> bool {
        !self.pending_bitmaps.is_empty()
    }

    /// The bitmaps removed since the last prune, in id order.
    ///
    /// The engine drops the texture of every bitmap named here; the set is
    /// empty afterwards.
    pub fn take_removed_bitmaps(&mut self) -> Vec<u32> {
        let removed: Vec<u32> = self.removed_bitmaps.iter().copied().collect();
        self.removed_bitmaps.clear();
        removed
    }

    /// Runs `f` on the destination and the source bitmap of an operation.
    ///
    /// The destination is borrowed mutably and the source immutably; the two
    /// may be the same bitmap, in which case the source is snapshotted so
    /// the operation reads stable pixels. The operation writes the
    /// destination's pixels, so the destination joins
    /// [`Scene::dirty_bitmaps`] and the frame uploads it.
    ///
    /// Returns `None` when a bitmap is missing.
    pub fn with_two_bitmaps<R>(
        &mut self,
        dst: u32,
        src: u32,
        f: impl FnOnce(&mut BitmapState, &BitmapState) -> R,
    ) -> Option<R> {
        let di = self.bitmap_position(dst)?;
        let si = self.bitmap_position(src)?;
        let value = if di == si {
            let source = self.bitmaps[si].clone();
            f(&mut self.bitmaps[di], &source)
        } else if di < si {
            let (left, right) = self.bitmaps.split_at_mut(si);
            f(&mut left[di], &right[0])
        } else {
            let (left, right) = self.bitmaps.split_at_mut(di);
            f(&mut right[0], &left[si])
        };
        self.dirty_bitmaps.insert(dst);
        Some(value)
    }

    /// Runs `f` on the destination and the source rectangle of an operation.
    ///
    /// The destination is borrowed mutably and the source immutably; the two
    /// may be the same bitmap. A self-copy reads a **snapshot of the
    /// rectangle** — the pixels of that rectangle alone — instead of a copy
    /// of the whole image, so a self-copy does not duplicate the bitmap.
    /// The snapshot's origin is the rectangle's origin, so the operation
    /// places the rectangle where the caller asked for it, and the
    /// rectangle handed to the operation is the rectangle in the snapshot's
    /// own coordinates.
    ///
    /// A rectangle that reaches past the source's bounds is read from a copy
    /// of the whole image, the way it was read before: the pixels the source
    /// does not reach are the transparent miss value, and only the copy of
    /// the whole image carries the source's own bounds. The rectangle handed
    /// to the operation is then the caller's own.
    ///
    /// The operation writes the destination's pixels, so the destination
    /// joins [`Scene::dirty_bitmaps`] and the frame uploads it.
    ///
    /// Returns `None` when a bitmap is missing.
    pub fn with_source_rect<R>(
        &mut self,
        dst: u32,
        src: u32,
        src_rect: RectI,
        f: impl FnOnce(&mut BitmapState, &BitmapState, RectI) -> R,
    ) -> Option<R> {
        let di = self.bitmap_position(dst)?;
        let si = self.bitmap_position(src)?;
        if di != si {
            let value = if di < si {
                let (left, right) = self.bitmaps.split_at_mut(si);
                f(&mut left[di], &right[0], src_rect)
            } else {
                let (left, right) = self.bitmaps.split_at_mut(di);
                f(&mut right[0], &left[si], src_rect)
            };
            self.dirty_bitmaps.insert(dst);
            return Some(value);
        }
        // The source and the destination are the same bitmap: the operation
        // reads the source's rectangle and writes the destination, so the
        // rectangle's pixels are snapshotted — the rectangle alone, not the
        // whole image — and the operation writes into the bitmap's own
        // pixels.
        if let Some((snapshot, rect)) = self.source_rect_snapshot(si, src_rect) {
            let value = f(&mut self.bitmaps[di], &snapshot, rect);
            self.dirty_bitmaps.insert(dst);
            return Some(value);
        }
        // The rectangle reaches past the source: the whole image is copied,
        // the way the operation read it before.
        let source = self.bitmaps[si].clone();
        let value = f(&mut self.bitmaps[di], &source, src_rect);
        self.dirty_bitmaps.insert(dst);
        Some(value)
    }

    /// A copy of the rectangle's pixels, in the rectangle's own coordinates.
    ///
    /// The snapshot holds the pixels the source holds inside the rectangle.
    /// The rectangle must lie inside the source's bounds: the pixels the
    /// source does not reach are the transparent miss value, and only a copy
    /// of the whole image carries the source's own bounds.
    ///
    /// Returns `None` when the rectangle reaches past the source.
    fn source_rect_snapshot(&self, index: usize, rect: RectI) -> Option<(BitmapState, RectI)> {
        let source = self.bitmaps.get(index)?;
        let width = i64::from(rect.2) - i64::from(rect.0);
        let height = i64::from(rect.3) - i64::from(rect.1);
        if width < 0 || height < 0 {
            return None;
        }
        let source_width = i64::from(source.width);
        let source_height = i64::from(source.height);
        if rect.0 < 0
            || rect.1 < 0
            || i64::from(rect.2) > source_width
            || i64::from(rect.3) > source_height
        {
            return None;
        }
        let (Ok(pixel_width), Ok(pixel_height)) = (u32::try_from(width), u32::try_from(height))
        else {
            return None;
        };
        let bytes = (pixel_width as usize)
            .checked_mul(pixel_height as usize)
            .and_then(|pixels| pixels.checked_mul(4))?;
        let mut rgba = Vec::new();
        if rgba.try_reserve_exact(bytes).is_err() {
            return None;
        }
        rgba.resize(bytes, 0);
        // The rectangle's rows, copied out of the source. The rectangle lies
        // inside the source, so every row of it is a row the source holds.
        let (Some(pitch), Some(row_pitch), Some(count), Some(left)) = (
            usize::try_from(source_width)
                .ok()
                .and_then(|width| width.checked_mul(4)),
            usize::try_from(pixel_width)
                .ok()
                .and_then(|width| width.checked_mul(4)),
            usize::try_from(width)
                .ok()
                .and_then(|width| width.checked_mul(4)),
            usize::try_from(rect.0).ok(),
        ) else {
            return None;
        };
        for row in 0..height {
            let (Ok(source_row), Ok(target_row)) = (
                usize::try_from(i64::from(rect.1) + row),
                usize::try_from(row),
            ) else {
                continue;
            };
            let Some(source_start) = source_row
                .checked_mul(pitch)
                .and_then(|start| start.checked_add(left.checked_mul(4)?))
            else {
                continue;
            };
            let Some(target_start) = target_row.checked_mul(row_pitch) else {
                continue;
            };
            let Some(source_pixels) = source
                .rgba
                .get(source_start..source_start.saturating_add(count))
            else {
                continue;
            };
            let Some(target) = rgba.get_mut(target_start..target_start.saturating_add(count))
            else {
                continue;
            };
            target.copy_from_slice(source_pixels);
        }
        Some((
            BitmapState::new(pixel_width, pixel_height, rgba),
            (0, 0, rect.2 - rect.0, rect.3 - rect.1),
        ))
    }

    /// The bitmap record with the given id, for mutation.
    ///
    /// The id-indexed lookup is the fast path; the scan covers a bitmap whose
    /// index entry is missing.
    fn bitmap_record_mut(&mut self, id: u32) -> Option<&mut BitmapState> {
        let index = self.bitmap_index.get(&id).copied();
        if let Some(index) = index
            && self
                .bitmaps
                .get(index)
                .is_some_and(|bitmap| bitmap.id == id)
        {
            return self.bitmaps.get_mut(index);
        }
        self.bitmaps.iter_mut().find(|b| b.id == id)
    }

    /// Add a font record (`face`, pixel `height`, RGBA `color`) and return
    /// its new id. Style flags default off and `angle` to 0.
    pub fn add_font(&mut self, face: String, height: i32, color: [u8; 4]) -> u32 {
        let id = self.next_font;
        self.next_font += 1;
        self.font_index.insert(id, self.fonts.len());
        self.fonts.push(FontState {
            id,
            face,
            height,
            color,
            bold: false,
            italic: false,
            strikeout: false,
            underline: false,
            angle: 0.0,
        });
        self.touch_structure();
        id
    }

    /// Reset a scene font in place to the default style with the given face,
    /// height and color: the style fields reset rather than preserving an
    /// earlier write. Returns `false` when the font is gone.
    pub fn reset_font(&mut self, id: u32, face: String, height: i32, color: [u8; 4]) -> bool {
        let Some(font) = self.fonts.iter_mut().find(|font| font.id == id) else {
            return false;
        };
        font.face = face;
        font.height = height;
        font.color = color;
        font.bold = false;
        font.italic = false;
        font.strikeout = false;
        font.underline = false;
        font.angle = 0.0;
        self.touch_structure();
        true
    }

    /// Look up a font by id. Uses the id→index map, falling back to a
    /// linear scan if callers edited [`Scene::fonts`] directly.
    pub fn font(&self, id: u32) -> Option<&FontState> {
        if let Some(index) = self.font_index.get(&id).copied()
            && let Some(font) = self.fonts.get(index)
            && font.id == id
        {
            return Some(font);
        }
        self.fonts.iter().find(|f| f.id == id)
    }

    /// Borrow the window's cached paint order, building it on a miss.
    ///
    /// The returned shared borrow keeps the cache stable for the borrower's
    /// whole search. Scene mutations invalidate it through the structure
    /// revision before the next borrow.
    fn cached_window_layer_order(&self, window: u32) -> Ref<'_, [u32]> {
        let revision = self.structure_revision;
        {
            let mut orders = self.layer_order.borrow_mut();
            if orders.get(window, revision).is_none() {
                let order = self.build_window_layer_order(window);
                orders.set(window, revision, order);
            }
        }
        let orders = self.layer_order.borrow();
        Ref::map(orders, |orders| {
            orders
                .get(window, revision)
                .expect("the paint order was cached above")
        })
    }

    /// All layers of a window flattened back -> front.
    ///
    /// A parent's complete subtree is emitted before the next sibling. This
    /// is important for the layer tree: a parent is a backdrop/container,
    /// while its children are composited in front of it. Sibling `z_order`
    /// remains the primary key and the maintained sibling vectors provide the
    /// stable tie-breaker (including `bringToFront`). Invalid or cyclic links
    /// are handled defensively and cannot make a layer disappear or recurse
    /// forever.
    ///
    /// The order lives in the scene's paint-order index: the first read
    /// after a change builds it, and every later read reuses it until the
    /// scene's structure moves again.
    pub fn window_layer_order(&self, window: u32) -> Vec<u32> {
        self.cached_window_layer_order(window).to_vec()
    }

    /// Build the paint order of one window: the layers the window owns,
    /// flattened back to front.
    ///
    /// This is the index's builder; [`Scene::window_layer_order`] calls it
    /// when the cached order no longer matches the scene.
    pub(crate) fn build_window_layer_order(&self, window: u32) -> Vec<u32> {
        let Some(window_state) = self.window(window) else {
            return Vec::new();
        };

        // One pass over this window's layers builds the `parent → all
        // children` index (shutdown layers excluded, so they can never be
        // discovered during the walk below). The old implementation re-scanned
        // the entire layer table for every layer, which made this O(n²); the
        // index makes it a single O(n) pass plus the sibling sorts below.
        let mut all_children: Map<Option<u32>, Vec<u32>> = map();
        for layer in self
            .layers
            .iter()
            .filter(|l| l.window == window && !l.shutdown)
        {
            all_children.entry(layer.parent).or_default().push(layer.id);
        }

        // Root list: only the layers the window actually owns. A layer whose
        // parent was severed is deliberately **not** adopted here: the draw
        // order is the tree reachable from the window's `Primary` layer, so a
        // `Part()`ed layer stops being drawn and hit-tested. Adopting every
        // `parent == None` layer would put detached, invalidated subtrees back
        // into the draw order as top-level window layers.
        let mut roots: Vec<u32> = window_state
            .layers
            .iter()
            .copied()
            .filter(|id| self.layer(*id).is_some_and(|l| !l.shutdown))
            .collect();
        let root_order = roots.clone();
        self.sort_siblings(&mut roots, &root_order);

        let mut order = Vec::new();
        let mut visited = set();
        for id in roots {
            self.append_layer_subtree(window, id, &all_children, &mut order, &mut visited);
        }
        // Only layers reachable from the window's roots are emitted. A layer
        // the root walk does not visit is detached — a `Part()`ed layer or one
        // whose parent link is stale — so it stays out of both the draw order
        // and hit-testing. A child genuinely missing from its parent's
        // `children` list is still found: `all_children` is indexed by the
        // layer's own `parent` field and `append_layer_subtree` merges it into
        // the maintained list.
        order
    }

    /// How many paint orders the index has built.
    ///
    /// A test reads the counter to see that a repeated walk reuses the index
    /// instead of rebuilding the order.
    #[cfg(test)]
    pub(crate) fn layer_order_builds(&self) -> usize {
        self.layer_order.borrow().builds()
    }

    /// Stable sibling sort keyed by `(z_order, maintained position, id)`.
    ///
    /// `maintained` is the scene's insertion/maintained sibling order; ids
    /// not present in it (children discovered only through the parent index)
    /// sort after it by id, exactly like the previous `Vec::position`-based
    /// comparator. A position map replaces that O(n) `position` scan.
    fn sort_siblings(&self, ids: &mut [u32], maintained: &[u32]) {
        if ids.len() <= 1 {
            return;
        }
        if ids == maintained {
            // Common case: the group is already in maintained insertion
            // order, so the position tie-breaker is the current index. A
            // *stable* sort by z-order reproduces the exact
            // `(z, position, id)` order without allocating a position map.
            ids.sort_by_key(|&id| self.layer(id).map_or(0, |l| l.z_order));
            return;
        }
        let mut position: Map<u32, usize> = map();
        for (index, &id) in maintained.iter().enumerate() {
            position.insert(id, index);
        }
        // Resolve each id's sort key once (an O(1) layer lookup) instead of
        // re-resolving it on every comparison. The key includes `id`, so all
        // keys are unique and an unstable sort is deterministic.
        let mut keyed: Vec<(i32, usize, u32)> = ids
            .iter()
            .map(|&id| {
                let z_order = self.layer(id).map_or(0, |l| l.z_order);
                let pos = position.get(&id).copied().unwrap_or(usize::MAX);
                (z_order, pos, id)
            })
            .collect();
        keyed.sort_unstable();
        for (slot, &(_, _, id)) in ids.iter_mut().zip(keyed.iter()) {
            *slot = id;
        }
    }

    fn append_layer_subtree(
        &self,
        window: u32,
        id: u32,
        all_children: &Map<Option<u32>, Vec<u32>>,
        order: &mut Vec<u32>,
        visited: &mut Set<u32>,
    ) {
        let Some(layer) = self.layer(id) else { return };
        if layer.window != window || layer.shutdown || !visited.insert(id) {
            return;
        }
        order.push(id);

        let mut children = layer.children.clone();
        if let Some(children_of) = all_children.get(&Some(id))
            && children != *children_of
        {
            // A child exists in the parent index but is missing from the
            // maintained `children` list: merge it in. The common case (both
            // lists agree) skips the set allocation entirely.
            let mut seen: Set<u32> = set();
            for &child in children.iter() {
                seen.insert(child);
            }
            for &child in children_of {
                if seen.insert(child) {
                    children.push(child);
                }
            }
        }
        self.sort_siblings(&mut children, &layer.children);
        for child in children {
            self.append_layer_subtree(window, child, all_children, order, visited);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// The layer owns its cache bitmap and must free the replaced one: the
    /// reference deletes `CacheBitmap` in `DeallocateCache` and never drops
    /// the pointer without deleting the old object
    /// (`reference/cpp/core/visual/LayerIntf.cpp:3975-3979`).
    #[test]
    fn set_cache_bitmap_releases_the_replaced_bitmap() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (2, 2));
        let layer = scene.add_layer(win, None);
        let old = scene.add_bitmap(2, 2, vec![1u8; 16]);
        let new = scene.add_bitmap(2, 2, vec![2u8; 16]);

        scene.set_cache_bitmap(layer, Some(old));
        assert!(scene.bitmap(old).is_some());
        scene.set_cache_bitmap(layer, Some(new));

        assert!(scene.bitmap(new).is_some(), "the new cache survives");
        assert!(
            scene.bitmap(old).is_none(),
            "the replaced cache is released"
        );
    }

    /// A synthetic RGBA image whose buffer is exactly `bytes` long (a
    /// multiple of four), so the cache's byte accounting can be asserted
    /// without decoding a real file.
    fn cache_image(bytes: usize) -> DecodedImage {
        DecodedImage::new((bytes / 4) as u32, 1, vec![0x5a; bytes])
    }

    /// The load key of a full-colour, unkeyed, unscaled load of `name`.
    fn cache_key(name: &str) -> DecodedImageKey {
        DecodedImageKey::new(name, 0, DecodedImageMode::Full, 0, 0)
    }

    /// Load `name` through the scene's decoded-image cache, counting how
    /// often the decode closure actually runs; a `bytes`-sized image would
    /// be produced on every miss.
    fn load_cached(scene: &mut Scene, decodes: &Cell<usize>, name: &str, bytes: usize) {
        scene
            .cached_decoded_image::<_, ()>(cache_key(name), || {
                decodes.set(decodes.get() + 1);
                Ok(cache_image(bytes))
            })
            .expect("the synthetic decode cannot fail");
    }

    /// Whether `name` currently sits in the cache.
    fn cached(scene: &Scene, name: &str) -> bool {
        scene.image_cache.entries.contains_key(&cache_key(name))
    }

    /// Inserting past the byte limit chops the least-recently-used entry
    /// first and the byte total tracks the survivors. The check runs on the
    /// old total before the new image is pushed
    /// (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1951-1960`), so
    /// right after an insert the total may sit above the limit by the new
    /// entry's size; the chop loop (`:1441-1454`) then runs at the next
    /// insert.
    #[test]
    fn cache_insert_past_the_limit_evicts_the_lru_entry_first() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        scene.set_graphic_cache_limit(768); // room for three 256-byte images

        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "b", 256);
        load_cached(&mut scene, &decodes, "c", 256);
        // reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1955-1958 and
        // :1447-1448: the total is the sum of the cached images' sizes.
        assert_eq!(decodes.get(), 3);
        assert_eq!(scene.image_cache.total_bytes, 768);

        // The fourth image pushes the total over the limit, but nothing is
        // chopped at its own insert.
        load_cached(&mut scene, &decodes, "d", 256);
        // reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1952-1960: the
        // check sees the old total, then the new image is added.
        assert_eq!(scene.image_cache.total_bytes, 1024);
        assert!(cached(&scene, "a"));

        // The fifth insert first chops the least-recently-used entry ("a"),
        // then pushes the new one.
        load_cached(&mut scene, &decodes, "e", 256);
        // reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1441-1454: while
        // the total is above the limit the last (least recently used) entry
        // is chopped.
        assert!(!cached(&scene, "a"), "the LRU entry is evicted first");
        assert!(cached(&scene, "b"));
        assert!(cached(&scene, "c"));
        assert!(cached(&scene, "d"));
        assert!(cached(&scene, "e"), "the new entry is stored");
        assert_eq!(scene.image_cache.total_bytes, 1024);

        // The survivors still hit; the evicted entry decodes again.
        load_cached(&mut scene, &decodes, "b", 256);
        load_cached(&mut scene, &decodes, "c", 256);
        load_cached(&mut scene, &decodes, "d", 256);
        load_cached(&mut scene, &decodes, "e", 256);
        assert_eq!(decodes.get(), 5, "the survivors hit the cache");
        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 6, "the evicted entry decodes again");
    }

    /// A cache hit promotes the entry out of the least-recently-used slot,
    /// so it is not the one the next eviction chops
    /// (`reference/cpp/core/tjs2/tjsHashSearch.h:358-364`: find-and-touch
    /// updates the additional order, whose most-recent end is where adds and
    /// touches land and whose least-recent end is what eviction chops,
    /// `:507-527`).
    #[test]
    fn cache_hit_promotes_the_entry_against_eviction() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        scene.set_graphic_cache_limit(768);

        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "b", 256);
        load_cached(&mut scene, &decodes, "c", 256);

        // The hit on "a" promotes it; it does not decode again.
        // reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1895-1897: a
        // found entry is returned without loading the image again.
        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 3, "the hit does not decode");

        // The next two inserts chop "b" — now the LRU entry — while the
        // touched "a" survives.
        // reference/cpp/core/tjs2/tjsHashSearch.h:542-554: the touch moves
        // the entry to the most-recent end.
        load_cached(&mut scene, &decodes, "d", 256);
        load_cached(&mut scene, &decodes, "e", 256);
        assert!(!cached(&scene, "b"), "the untouched entry is evicted");
        assert!(cached(&scene, "a"), "the touched entry survives");
        assert!(cached(&scene, "c"));
        assert!(cached(&scene, "d"));
        assert!(cached(&scene, "e"));

        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 5, "the promoted entry still hits");
        load_cached(&mut scene, &decodes, "b", 256);
        assert_eq!(decodes.get(), 6, "the un-promoted entry decodes again");
    }

    /// Eviction runs at the start of an insert, so an image bigger than the
    /// whole limit is admitted alone — the check sees the old total and the
    /// size guard is commented out
    /// (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1951-1960`,
    /// `:1956-1957`) — but it is chopped at the very next insert
    /// (`:1441-1454`) and never survives alongside another cached image.
    #[test]
    fn oversized_image_is_chopped_at_the_next_insert() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        scene.set_graphic_cache_limit(512);

        // Bigger than the whole limit: admitted on its own, over the limit.
        load_cached(&mut scene, &decodes, "huge", 1024);
        assert_eq!(scene.image_cache.total_bytes, 1024);
        load_cached(&mut scene, &decodes, "huge", 1024);
        assert_eq!(decodes.get(), 1, "it is temporarily a cache hit");

        // The next insert chops it first: the loop sees 1024 > 512 before
        // the new image is pushed.
        load_cached(&mut scene, &decodes, "small", 256);
        assert!(!cached(&scene, "huge"), "the oversized entry is chopped");
        assert!(cached(&scene, "small"));
        assert_eq!(scene.image_cache.total_bytes, 256);

        load_cached(&mut scene, &decodes, "huge", 1024);
        assert_eq!(decodes.get(), 3, "the oversized entry decodes again");
    }

    /// The typed limit distinguishes no cache, unlimited caching and a byte
    /// cap. `Option` follows the same encoding: `None` disables, `Some(0)` is
    /// unlimited, `Some(n)` is a byte cap.
    #[test]
    fn cache_limit_option_distinguishes_disabled_unlimited_and_bytes() {
        assert_eq!(CacheLimit::from(None), CacheLimit::Disabled);
        assert_eq!(CacheLimit::from(Some(0)), CacheLimit::Unlimited);
        assert_eq!(CacheLimit::from(Some(256)), CacheLimit::bytes(256));
        assert!(!CacheLimit::Disabled.is_enabled());
        assert!(CacheLimit::Unlimited.is_enabled());
        assert_eq!(CacheLimit::Unlimited.option(), Some(0));
        assert_eq!(CacheLimit::bytes(256).option(), Some(256));
        assert_eq!(CacheLimit::bytes(0), CacheLimit::Unlimited);
    }

    /// An unlimited cache keeps every entry until it is replaced by a finite
    /// cap or disabled. Disabling clears the entries immediately.
    #[test]
    fn unlimited_cache_keeps_entries_until_disabled() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        scene.set_decoded_image_cache_limit(CacheLimit::Unlimited);
        assert_eq!(scene.decoded_image_cache_limit(), CacheLimit::Unlimited);

        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "b", 256);
        load_cached(&mut scene, &decodes, "c", 256);
        assert_eq!(scene.image_cache.total_bytes, 768);
        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 3, "the unlimited cache hits");

        scene.set_decoded_image_cache_limit(Some(256));
        assert_eq!(scene.decoded_image_cache_limit(), CacheLimit::bytes(256));
        assert_eq!(scene.image_cache.total_bytes, 256);
        assert!(cached(&scene, "a"), "the most recent entry survives");

        scene.set_decoded_image_cache_limit(None);
        assert_eq!(scene.decoded_image_cache_limit(), CacheLimit::Disabled);
        assert!(scene.image_cache.entries.is_empty());
        assert_eq!(scene.image_cache.total_bytes, 0);
        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 5, "the disabled cache never hits");
    }

    /// A limit of zero disables the cache: existing entries are evicted by
    /// the setter's own check
    /// (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:2441`) and every
    /// later load decodes and stores nothing (`:2425-2427`, `:1886`).
    #[test]
    fn cache_limit_zero_disables_future_caching() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        scene.set_graphic_cache_limit(768);
        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "b", 256);
        assert_eq!(scene.image_cache.total_bytes, 512);

        scene.set_graphic_cache_limit(0);
        assert_eq!(scene.graphic_cache_limit(), 0);
        assert_eq!(scene.image_cache.total_bytes, 0);
        assert!(scene.image_cache.entries.is_empty());

        // Every call decodes and stores nothing.
        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "b", 256);
        assert_eq!(decodes.get(), 5, "the disabled cache never hits");
        assert_eq!(scene.image_cache.total_bytes, 0);
        assert!(scene.image_cache.entries.is_empty());

        // Re-enabling restores caching, so the decodes above were the
        // disabled path.
        scene.set_graphic_cache_limit(768);
        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 6, "the re-enabled cache hits again");
    }

    /// Nonzero limits are clamped to the 512 MiB system cap. A negative
    /// value below -1 reaches the reference's `tjs_uint64` parameter as a
    /// huge unsigned quantity and clamps the same way
    /// (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:2423-2441`), and
    /// a value within the cap is kept as-is.
    #[test]
    fn cache_limit_clamps_to_the_system_cap() {
        const SYSTEM_LIMIT: u64 = 512 * 1024 * 1024;
        let mut scene = Scene::default();

        // reference/cpp/core/visual/GraphicsLoaderIntf.cpp:2428-2430: -1
        // selects the system limit; :2438-2439 caps it at 512 MiB.
        scene.set_graphic_cache_limit(-1);
        assert_eq!(scene.graphic_cache_limit(), SYSTEM_LIMIT);

        // reference/cpp/core/visual/GraphicsLoaderIntf.cpp:2432-2433: a
        // value above the system limit clamps to it.
        scene.set_graphic_cache_limit(1 << 40);
        assert_eq!(scene.graphic_cache_limit(), SYSTEM_LIMIT);
        scene.set_graphic_cache_limit(i64::MAX);
        assert_eq!(scene.graphic_cache_limit(), SYSTEM_LIMIT);

        // A negative value below -1 converts to a huge tjs_uint64
        // (reference/cpp/core/visual/GraphicsLoaderIntf.cpp:2423) and
        // clamps the same way.
        scene.set_graphic_cache_limit(-2);
        assert_eq!(scene.graphic_cache_limit(), SYSTEM_LIMIT);

        scene.set_graphic_cache_limit(1 << 20);
        assert_eq!(scene.graphic_cache_limit(), 1 << 20);
    }

    /// Lowering the limit evicts down to it, keeping the most recently used
    /// entries (the chop loop at the end of the setter,
    /// `reference/cpp/core/visual/GraphicsLoaderIntf.cpp:2441` + `:1441-1454`).
    #[test]
    fn lowering_the_cache_limit_evicts_down_to_it() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        scene.set_graphic_cache_limit(768);
        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "b", 256);
        load_cached(&mut scene, &decodes, "c", 256);

        scene.set_graphic_cache_limit(256);
        assert!(!cached(&scene, "a"));
        assert!(!cached(&scene, "b"));
        assert!(cached(&scene, "c"));
        assert_eq!(scene.image_cache.total_bytes, 256);
    }

    /// Clearing the cache drops every entry and zeroes the byte total while
    /// the limit is kept
    /// (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1456-1459`).
    #[test]
    fn clear_cache_empties_entries_and_zeroes_total_bytes() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        scene.set_graphic_cache_limit(768);
        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "b", 256);
        load_cached(&mut scene, &decodes, "c", 256);
        assert_eq!(scene.image_cache.total_bytes, 768);

        scene.clear_decoded_image_cache();
        assert_eq!(scene.image_cache.total_bytes, 0);
        assert!(scene.image_cache.entries.is_empty());
        assert!(scene.image_cache.order.is_empty());
        assert_eq!(scene.graphic_cache_limit(), 768, "the limit is kept");

        // The next load of a cleared image decodes again.
        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 4);
    }

    /// Out of the box the cache is disabled: the reference starts with
    /// `TVPGraphicCacheEnabled = false` and a zero limit
    /// (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1433-1434`) and
    /// skips the lookup entirely while disabled (`:1886-1896`), so every
    /// call decodes and nothing is stored.
    #[test]
    fn cache_is_disabled_by_default() {
        let decodes = Cell::new(0);
        let mut scene = Scene::default();
        assert_eq!(scene.graphic_cache_limit(), 0);

        load_cached(&mut scene, &decodes, "a", 256);
        load_cached(&mut scene, &decodes, "a", 256);
        assert_eq!(decodes.get(), 2, "the default cache never hits");
        assert_eq!(scene.image_cache.total_bytes, 0);
        assert!(scene.image_cache.entries.is_empty());
        assert!(scene.image_cache.order.is_empty());
    }

    /// Every parentless layer founds its own focus domain (the reference
    /// creates one `tTVPLayerManager` per parentless layer,
    /// `reference/cpp/core/visual/LayerIntf.cpp:461-473`), and a child
    /// inherits its parent's (`:449-455`). The domain id is the founding
    /// root's layer id.
    #[test]
    fn parentless_layers_found_domains_and_children_inherit_them() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (1, 1));
        let a = scene.add_layer(win, None);
        let a_child = scene.add_layer(win, Some(a));
        let b = scene.add_layer(win, None);

        assert_eq!(scene.layer(a).unwrap().domain, a);
        assert_eq!(scene.layer(a_child).unwrap().domain, a);
        assert_eq!(scene.layer(b).unwrap().domain, b);
        assert_ne!(a, b, "the siblings are separate domains");
        assert_eq!(scene.layer(a_child).unwrap().parent, Some(a));
    }

    /// Focus is per domain: moving one domain's focus leaves the other
    /// domain untouched, and the window keeps reporting the input domain
    /// (domain 0) — `reference/cpp/core/visual/LayerManager.h:483-490`,
    /// `reference/cpp/core/visual/LayerTreeOwnerImpl.h:21`.
    #[test]
    fn focus_is_isolated_between_domains() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (1, 1));
        let a = scene.add_layer(win, None);
        let b = scene.add_layer(win, None);
        let a_domain = scene.layer(a).unwrap().domain;
        let b_domain = scene.layer(b).unwrap().domain;

        assert_eq!(scene.window_input_root(win), Some(a_domain));
        scene.set_domain_focus(win, a_domain, Some(a));
        scene.set_domain_focus(win, b_domain, Some(b));

        assert_eq!(scene.focused_in(win, a_domain), Some(a));
        assert_eq!(scene.focused_in(win, b_domain), Some(b));
        assert_eq!(
            scene.window(win).unwrap().focused_layer,
            Some(a),
            "the window-level focus stays on the input domain"
        );
        scene.set_domain_focus(win, b_domain, None);
        assert_eq!(scene.focused_in(win, a_domain), Some(a));
        assert_eq!(scene.focused_in(win, b_domain), None);
    }

    /// The focus search wraps only inside the receiver's domain; a sibling
    /// parentless root is invisible to it
    /// (`reference/cpp/core/visual/LayerIntf.cpp:1260-1283`).
    #[test]
    fn focus_search_stays_inside_the_domain() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (1, 1));
        let a = scene.add_layer(win, None);
        let a2 = scene.add_layer(win, Some(a));
        let b = scene.add_layer(win, None);
        for id in [a, a2, b] {
            let layer = scene.layer_mut(id).unwrap();
            layer.visible = true;
            layer.focusable = true;
        }

        assert_eq!(scene.next_focusable(a), Some(a2));
        assert_eq!(scene.prev_focusable(a), Some(a2));
        assert_eq!(scene.next_focusable(a2), Some(a));
        assert_eq!(
            scene.next_focusable(b),
            None,
            "b's domain has no other layer"
        );
    }

    /// `set_focus`/`clear_focus` are the window-level (input-domain) shape:
    /// a layer of another domain is still moved into domain 0, matching the
    /// reference setter
    /// (`reference/cpp/core/visual/LayerTreeOwnerImpl.cpp:385-389`).
    #[test]
    fn set_focus_moves_the_input_domain_regardless_of_the_layer_domain() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (1, 1));
        let a = scene.add_layer(win, None);
        let b = scene.add_layer(win, None);
        let a_domain = scene.layer(a).unwrap().domain;
        let b_domain = scene.layer(b).unwrap().domain;

        assert_eq!(scene.set_focus(b), (None, Some(b)));
        assert_eq!(scene.focused_in(win, a_domain), Some(b));
        assert_eq!(scene.focused_in(win, b_domain), None);
        assert_eq!(scene.window(win).unwrap().focused_layer, Some(b));
        assert_eq!(scene.clear_focus(win), Some(b));
        assert_eq!(scene.focused_in(win, a_domain), None);
    }

    /// Removing a parentless root unregisters its manager
    /// (`reference/cpp/core/visual/LayerIntf.cpp:533-535`;
    /// `reference/cpp/core/visual/LayerTreeOwnerImpl.cpp:99-108`), clears
    /// its focus and promotes the next root to the input domain.
    #[test]
    fn removing_a_root_unregisters_its_domain_and_promotes_the_next() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (1, 1));
        let a = scene.add_layer(win, None);
        let a_child = scene.add_layer(win, Some(a));
        let b = scene.add_layer(win, None);
        let a_domain = scene.layer(a).unwrap().domain;
        let b_domain = scene.layer(b).unwrap().domain;
        scene.set_domain_focus(win, a_domain, Some(a_child));

        scene.remove_layer(a);

        assert_eq!(
            scene.window_input_root(win),
            Some(b_domain),
            "b's manager is promoted once a's is unregistered"
        );
        assert_eq!(scene.focused_in(win, a_domain), None);
        assert_eq!(scene.window(win).unwrap().focused_layer, None);
        // The detached child survives and keeps the assigned domain, which
        // the reference fixes for the layer's whole life.
        assert_eq!(scene.layer(a_child).unwrap().domain, a_domain);
        assert!(scene.layer(a).is_none());
    }

    /// Destroying a whole subtree unregisters any parentless root inside it
    /// and drops focus holders anywhere in the scene.
    #[test]
    fn destroying_a_root_subtree_unregisters_its_domain() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (1, 1));
        let a = scene.add_layer(win, None);
        let a_child = scene.add_layer(win, Some(a));
        let b = scene.add_layer(win, None);
        let a_domain = scene.layer(a).unwrap().domain;
        let b_domain = scene.layer(b).unwrap().domain;
        scene.set_domain_focus(win, b_domain, Some(b));

        scene.destroy_layer(a);

        assert!(scene.layer(a).is_none());
        assert!(scene.layer(a_child).is_none());
        assert_eq!(scene.focused_in(win, a_domain), None);
        assert_eq!(scene.window_input_root(win), Some(b_domain));
        assert_eq!(scene.focused_in(win, b_domain), Some(b));
    }

    /// The Vulkan pipeline and its render state, or `None` when the host has
    /// no device.
    ///
    /// The pose is drawn on the backend, so the comparison runs on the
    /// Vulkan backend. A host without a device skips the comparison: the
    /// null backend is the CPU fallback, and it is not what the pose is
    /// drawn on.
    fn vulkan_device() -> Option<(RenderPipeline, RenderState)> {
        let pipeline = render::create_render_pipeline(render::PipelineConfig::vulkan()).ok()?;
        let state = render::begin_offscreen_render_state(&pipeline).ok()?;
        Some((pipeline, state))
    }

    /// A source of `size` pixels in one colour.
    fn uniform_source(size: u32, colour: [u8; 4]) -> BitmapState {
        let mut rgba = Vec::with_capacity((size * size * 4) as usize);
        for _ in 0..size * size {
            rgba.extend_from_slice(&colour);
        }
        BitmapState::new(size, size, rgba)
    }

    /// A scene with a layer whose image is the target, and the layer's and
    /// the bitmap's ids.
    fn scene_with_target(size: (u32, u32)) -> (Scene, u32, u32) {
        let mut scene = Scene::default();
        let window = scene.add_window("pose", size);
        let layer = scene.add_layer(window, None);
        let bitmap = scene.add_bitmap(size.0, size.1, vec![0u8; (size.0 * size.1 * 4) as usize]);
        if let Some(layer) = scene.layer_mut(layer) {
            layer.bitmap = Some(bitmap);
        }
        (scene, layer, bitmap)
    }

    /// The pixel of a pixel buffer at `(x, y)`.
    fn pixel_at(pixels: &[u8], width: usize, x: usize, y: usize) -> [u8; 4] {
        let offset = (y * width + x) * 4;
        pixels[offset..offset + 4].try_into().expect("one pixel")
    }

    /// A clipped draw is confined to its rectangle on the backend too.
    ///
    /// The pose is drawn on the backend, and the pixels a script reads are
    /// the image's pixels with the pose composited over them, so the read
    /// is the way a script sees the pose. The rectangle is the one the
    /// item's paint box and the viewport of the shape that encloses it meet
    /// at (`reference/cpp/plugins/motionplayer/PlayerRenderExecute.cpp:48-80`).
    #[test]
    fn a_clipped_draw_is_confined_to_its_rectangle_on_the_backend() {
        let (mut scene, layer, bitmap) = scene_with_target((64, 48));
        let source = scene.add_draw_source(Arc::new(uniform_source(64, [255, 255, 255, 255])));
        let ops = vec![crate::layer_ops::DrawOp::Clipped {
            clip: (8, 8, 40, 32),
            draw: Box::new(crate::layer_ops::DrawOp::Image(
                crate::layer_ops::ImageDraw {
                    source,
                    rect: (0, 0, 64, 64),
                    corners: [(0.0, 0.0), (64.0, 0.0), (0.0, 64.0)],
                    opacity: 255,
                    mode: 2,
                    source_over: true,
                },
            )),
        }];

        // The CPU path: the oracle.
        let mut cpu = scene.bitmap(bitmap).expect("the target bitmap").clone();
        scene.draw_ops_into(&mut cpu, &ops);

        let Some((pipeline, mut state)) = vulkan_device() else {
            eprintln!("the host has no Vulkan device: the backend path is not checked");
            return;
        };
        scene.set_layer_draws(layer, ops);
        scene
            .draw_layer_draws_gpu(&pipeline, &mut state, layer)
            .expect("the list is drawn");
        let pose = scene
            .read_pose_pixels(&pipeline, &mut state, bitmap)
            .expect("the pose is read back")
            .expect("the layer shows a pose");
        let gpu = scene
            .compose_pose_pixels(bitmap, &pose)
            .expect("the pose is composited")
            .expect("the layer shows a pose");

        for y in 0..48usize {
            for x in 0..64usize {
                let inside = (8..40).contains(&x) && (8..32).contains(&y);
                let expected = if inside {
                    [255, 255, 255, 255]
                } else {
                    [0, 0, 0, 0]
                };
                assert_eq!(
                    pixel_at(&cpu.rgba, 64, x, y),
                    expected,
                    "the CPU path draws the pixel ({x},{y})"
                );
                assert_eq!(
                    pixel_at(&gpu, 64, x, y),
                    expected,
                    "the backend draws the pixel ({x},{y})"
                );
            }
        }
    }

    /// The clear fills the pose surface and leaves the layer's image alone.
    ///
    /// The adaptor owns its render target and clears it before every pose
    /// (`reference/cpp/plugins/motionplayer/D3DAdaptor.cpp:135-152`), so the
    /// surface the pose is drawn into carries the clear colour where the
    /// pose does not reach. The layer's own image is not where the pose
    /// lives, so the clear does not write it: a written image is uploaded
    /// again, and the upload of a whole canvas is the frame's largest cost.
    #[test]
    fn the_pose_clear_fills_the_surface_and_leaves_the_image_alone() {
        let (mut scene, layer, bitmap) = scene_with_target((64, 48));
        let source = scene.add_draw_source(Arc::new(uniform_source(16, [0, 0, 255, 255])));
        let ops = vec![crate::layer_ops::DrawOp::Image(
            crate::layer_ops::ImageDraw {
                source,
                rect: (0, 0, 16, 16),
                corners: [(8.0, 8.0), (24.0, 8.0), (8.0, 24.0)],
                opacity: 255,
                mode: 2,
                source_over: true,
            },
        )];

        let Some((pipeline, mut state)) = vulkan_device() else {
            eprintln!("the host has no Vulkan device: the backend path is not checked");
            return;
        };
        // The image is uploaded once, when it is created. The clear must not
        // make it dirty again.
        scene.bitmap_mut(bitmap).expect("the target bitmap").dirty = false;
        let revision = scene.content_revision();
        scene.set_layer_pose_clear(layer, Some([255, 0, 0, 255]));
        scene.set_layer_draws(layer, ops);
        scene
            .draw_layer_draws_gpu(&pipeline, &mut state, layer)
            .expect("the list is drawn");

        // The image is not written: the clear belongs to the surface.
        assert_eq!(
            scene.content_revision(),
            revision,
            "the layer's image is not changed by the clear"
        );
        let image = scene.bitmap(bitmap).expect("the target bitmap");
        assert!(
            image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [0, 0, 0, 0]),
            "the layer's image keeps its own pixels"
        );
        assert!(!image.dirty, "the layer's image is not uploaded again");

        // The surface holds the clear colour where the pose does not reach.
        let pose = scene
            .read_pose_pixels(&pipeline, &mut state, bitmap)
            .expect("the pose is read back")
            .expect("the layer shows a pose");
        assert_eq!(
            pixel_at(&pose, 64, 0, 0),
            [255, 0, 0, 255],
            "the surface is cleared with the clear colour"
        );
        assert_eq!(
            pixel_at(&pose, 64, 10, 10),
            [0, 0, 255, 255],
            "the pose is drawn over the clear colour"
        );

        // The pixels a script reads carry the pose and the clear.
        let read = scene
            .compose_pose_pixels(bitmap, &pose)
            .expect("the pose is composited")
            .expect("the layer shows a pose");
        assert_eq!(
            pixel_at(&read, 64, 0, 0),
            [255, 0, 0, 255],
            "a script reads the clear colour"
        );
        assert_eq!(
            pixel_at(&read, 64, 10, 10),
            [0, 0, 255, 255],
            "a script reads the pose"
        );
    }

    /// The clear fills the layer's image on the CPU path.
    ///
    /// The CPU path composites the pose onto the image itself, so the image
    /// is what the clear fills
    /// (`reference/cpp/plugins/motionplayer/D3DAdaptor.cpp:135-152`).
    #[test]
    fn the_pose_clear_fills_the_image_on_the_cpu_path() {
        let (mut scene, layer, bitmap) = scene_with_target((64, 48));
        let source = scene.add_draw_source(Arc::new(uniform_source(16, [0, 0, 255, 255])));
        let ops = vec![crate::layer_ops::DrawOp::Image(
            crate::layer_ops::ImageDraw {
                source,
                rect: (0, 0, 16, 16),
                corners: [(8.0, 8.0), (24.0, 8.0), (8.0, 24.0)],
                opacity: 255,
                mode: 2,
                source_over: true,
            },
        )];
        scene.set_layer_pose_clear(layer, Some([255, 0, 0, 255]));
        scene.set_layer_draws(layer, ops);
        assert!(scene.draw_layer_draws(layer), "the list is drawn");

        let image = scene.bitmap(bitmap).expect("the target bitmap");
        assert_eq!(
            pixel_at(&image.rgba, 64, 0, 0),
            [255, 0, 0, 255],
            "the image is cleared with the clear colour"
        );
        assert_eq!(
            pixel_at(&image.rgba, 64, 10, 10),
            [0, 0, 255, 255],
            "the pose is drawn over the clear colour"
        );
    }

    /// The cached hit walk keeps the front-to-back answers for overlapping
    /// layers, hidden layers and both transparent hit types.
    ///
    /// The reference tries children from the front and stops at the first layer
    /// that accepts the point (`reference/krkr2/cpp/core/visual/LayerIntf.cpp:3312-3345`);
    /// `PrimaryMouseMove` uses that answer for enter/leave and capture
    /// (`reference/krkr2/cpp/core/visual/LayerManager.cpp:424-510`).
    #[test]
    fn cached_hit_walk_preserves_overlaps_visibility_and_transparency() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (64, 64));
        let primary = scene.add_layer(win, None);
        let back = scene.add_layer(win, Some(primary));
        let front = scene.add_layer(win, Some(primary));
        let transparent = scene.add_bitmap(2, 2, vec![0; 16]);
        for id in [back, front] {
            let layer = scene.layer_mut(id).expect("the new layer");
            layer.rect = Rect::new(0, 0, 32, 32);
            layer.visible = true;
            layer.hit_threshold = 0;
        }
        scene.layer_mut(front).expect("front").bitmap = Some(transparent);
        scene.layer_mut(front).expect("front").hit_threshold = 16;

        // Warm the order before the first hit test.
        assert_eq!(scene.window_layer_order(win), vec![primary, back, front]);
        assert_eq!(scene.layer_order_builds(), 1);
        assert_eq!(
            scene.layer_hit_next(primary, 1, 1, false, None),
            Some(HitCandidate {
                layer: back,
                x: 1,
                y: 1,
            }),
            "the transparent front pixel falls through to the overlapping back layer"
        );
        assert_eq!(
            scene.layer_order_builds(),
            1,
            "the hit borrows the warm order"
        );

        scene.layer_mut(front).expect("front").visible = false;
        assert_eq!(
            scene
                .layer_hit_next(primary, 1, 1, false, None)
                .map(|hit| hit.layer),
            Some(back),
            "a hidden front layer is not offered"
        );
        scene.layer_mut(back).expect("back").visible = false;
        assert_eq!(
            scene
                .layer_hit_next(primary, 1, 1, false, None)
                .map(|hit| hit.layer),
            Some(primary),
            "the visible screen root remains behind hidden children"
        );

        scene.layer_mut(front).expect("front").visible = true;
        {
            let layer = scene.layer_mut(front).expect("front");
            layer.hit_type = 1;
            layer.province_width = 2;
            layer.province_height = 2;
            layer.province = Some(vec![0; 4].into_boxed_slice());
        }
        assert_eq!(
            scene
                .layer_hit_next(primary, 1, 1, false, None)
                .map(|hit| hit.layer),
            Some(primary),
            "a zero province byte is transparent even when the mask bitmap would accept"
        );
        scene
            .layer_mut(front)
            .expect("front")
            .province
            .as_deref_mut()
            .expect("province")[3] = 1;
        assert_eq!(
            scene.layer_hit_next(primary, 1, 1, false, None),
            Some(HitCandidate {
                layer: front,
                x: 1,
                y: 1,
            }),
            "a non-zero province byte makes the front layer hit"
        );
    }

    /// A non-primary root is a normal parent-first boundary in the borrowed
    /// order, and its child keeps its own hit coordinates.
    ///
    /// The reference converts coordinates through the non-primary ancestors
    /// (`reference/krkr2/cpp/core/visual/LayerIntf.cpp:2282-2300`) and then takes
    /// the frontmost accepting child
    /// (`reference/krkr2/cpp/core/visual/LayerIntf.cpp:3312-3345`).
    #[test]
    fn cached_hit_walk_crosses_a_non_primary_root() {
        let mut scene = Scene::default();
        let win = scene.add_window("t", (64, 64));
        let primary = scene.add_layer(win, None);
        let root = scene.add_layer(win, None);
        let child = scene.add_layer(win, Some(root));
        let root_state = scene.layer_mut(root).expect("root");
        root_state.rect = Rect::new(10, 20, 40, 30);
        root_state.visible = true;
        let layer = scene.layer_mut(child).expect("child");
        layer.rect = Rect::new(5, 6, 10, 10);
        layer.visible = true;
        layer.hit_threshold = 0;

        assert_eq!(scene.window_layer_order(win), vec![primary, root, child]);
        assert_eq!(
            scene.layer_hit_next(root, 8, 9, false, None),
            Some(HitCandidate {
                layer: child,
                x: 3,
                y: 3,
            }),
            "the child under the non-primary root is still the frontmost hit"
        );
    }

    /// An order change made through an engine-owned scene invalidates the cached
    /// order before the next hit test, including the `after` continuation.
    ///
    /// The reference's hit answer controls enter/leave and capture
    /// (`reference/krkr2/cpp/core/visual/LayerManager.cpp:424-510`), and the
    /// front-to-back child walk is
    /// `reference/krkr2/cpp/core/visual/LayerIntf.cpp:3312-3345`.
    #[test]
    fn order_change_is_visible_to_the_next_engine_hit_test() {
        use crate::{Engine, EngineParts, FrameTarget};
        use render::{PipelineConfig, begin_render_state, create_render_pipeline};
        use testkit::headless_window;

        let pipeline = create_render_pipeline(PipelineConfig::null()).expect("null pipeline");
        let handle = headless_window();
        let (surface, render_state) = begin_render_state(&pipeline, &handle).expect("surface");
        let mut engine = Engine::new(EngineParts {
            pipeline,
            target: FrameTarget::Surface(surface),
            render_state,
            surface_size: (64, 64),
            headless: true,
            overlay: None,
        })
        .expect("engine");
        let win = engine.scene_mut().add_window("t", (64, 64));
        let primary = engine.scene_mut().add_layer(win, None);
        let back = engine.scene_mut().add_layer(win, Some(primary));
        let front = engine.scene_mut().add_layer(win, Some(primary));
        for id in [back, front] {
            let layer = engine.scene_mut().layer_mut(id).expect("layer");
            layer.rect = Rect::new(0, 0, 32, 32);
            layer.visible = true;
            layer.hit_threshold = 0;
        }

        assert_eq!(
            engine.scene().window_layer_order(win),
            vec![primary, back, front]
        );
        assert_eq!(engine.scene().layer_order_builds(), 1);
        assert_eq!(
            engine
                .scene()
                .layer_hit_next(primary, 1, 1, false, None)
                .map(|hit| hit.layer),
            Some(front),
            "the warm cache starts with the front layer"
        );
        assert_eq!(engine.scene().layer_order_builds(), 1);
        engine
            .scene_mut()
            .set_order_index(back, 1)
            .expect("move back");
        assert_eq!(
            engine.scene().window_layer_order(win),
            vec![primary, front, back]
        );
        assert_eq!(engine.scene().layer_order_builds(), 2);
        assert_eq!(
            engine
                .scene()
                .layer_hit_next(primary, 1, 1, false, None)
                .map(|hit| hit.layer),
            Some(back),
            "the next hit observes the reordered front layer"
        );
        assert_eq!(
            engine
                .scene()
                .layer_hit_next(primary, 1, 1, false, Some(back))
                .map(|hit| hit.layer),
            Some(front),
            "after follows the new order rather than the cached old one"
        );
        assert_eq!(
            engine
                .scene()
                .layer_hit_next(primary, 1, 1, false, Some(front))
                .map(|hit| hit.layer),
            Some(primary),
            "the layer behind the new front candidate is the screen root"
        );
        assert_eq!(
            engine
                .scene()
                .layer_hit_next(primary, 1, 1, false, Some(u32::MAX))
                .map(|hit| hit.layer),
            Some(back),
            "an after layer outside the order restarts at the front"
        );
        assert_eq!(engine.scene().layer_order_builds(), 2);
    }
}
