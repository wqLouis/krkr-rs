//! Stateless glyph rasterization: the L1 half of the font contract.
//!
//! [`FontSystem`] is the stateless service object, [`Font`] is immutable
//! parsed face data, and [`rasterize_glyph`], [`glyph_advance`] and
//! [`font_metrics`] are pure functions over them. The glyph atlas, layout and
//! every cache are middle-layer state and deliberately absent here.
//!
//! The rasterization core: [`px_scale_for_height`] keeps the height-to-scale
//! convention, and the rasterizer provides the synthetic bold (a 1 px right
//! dilation of the drawn coverage plus the same pixel in the drawn and the
//! measured advance) and the synthetic oblique slant. This API returns
//! per-glyph coverage positioned by its bearings instead of packing pixels
//! into a shared RGBA cell.
//!
//! A face that does not map a character has no glyph for it: [`has_glyph`]
//! reports that, and [`rasterize_glyph`] and [`glyph_advance`] raise
//! [`GlyphError::MissingGlyph`] instead of substituting another character.
//! Choosing the face that does map the character is the middle layer's job
//! (the per-character fallback), not the rasterizer's.
//!
//! The face's own default glyph is the one exception: [`rasterize_default_glyph`]
//! draws it on request, so a middle layer that resolved no face for a
//! character can still draw the face's default shape in its place.

use std::fmt;

use ab_glyph::{Font as _, FontVec, GlyphId, PxScale, ScaleFont};

use api::error::GlyphError;
use api::glyph::{FontMetrics, GlyphBitmap, GlyphStyle};

/// Synthetic oblique slant applied when [`GlyphStyle::italic`] is set.
///
/// `0.25` is the conventional ~14° oblique the middle layer applies at paint
/// time.
const ITALIC_SLANT: f32 = 0.25;

/// The pixel the synthetic bold adds to a glyph.
///
/// The coverage is dilated one pixel to the right and the advance grows by the
/// same pixel, so the drawn pen advance and the measured advance agree. A face
/// that emboldens a glyph for real grows the advance by about a twenty-fourth of
/// the em; one pixel is this backend's stand-in for that amount, and
/// `docs/code/platform/render.md` records the gap.
const BOLD_ADVANCE: f32 = 1.0;

/// Stateless font service.
///
/// Created by [`create_font_system`]. It owns no mutable state and may be
/// shared between callers; the [`FontSystem`] argument is threaded through every
/// function so a future rasterizer backend can carry immutable configuration
/// here without changing the API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FontSystem;

/// Creates the stateless font service.
pub fn create_font_system() -> FontSystem {
    FontSystem
}

/// An immutable parsed font face.
///
/// The source bytes are owned by the contained `ab_glyph` face, so a `Font`
/// can be moved and shared across threads. [`Font::collection_index`] records
/// which face was selected from a TTC/OTC collection (always `0` for a plain
/// TrueType/OpenType font).
pub struct Font {
    face: FontVec,
    collection_index: u32,
    os2: Option<Os2Metrics>,
    names: Vec<String>,
    units_per_em: f32,
    scale_factor: f32,
}

/// The OS/2 metrics the outline-text-metric interface reads, in design units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Os2Metrics {
    /// `usWinAscent`.
    win_ascent: u16,
    /// `usWinDescent`, taken as its magnitude the way the platform does.
    win_descent: u16,
    /// `sTypoAscender`.
    typo_ascent: i16,
    /// `sTypoDescender`.
    typo_descent: i16,
}

impl Font {
    /// Returns the index of this face inside its source collection.
    ///
    /// This is `0` for a plain TTF/OTF and the selected face index for a
    /// TTC/OTC collection.
    pub fn collection_index(&self) -> u32 {
        self.collection_index
    }

    /// Borrows the underlying `ab_glyph` face.
    fn face(&self) -> &FontVec {
        &self.face
    }

    /// Returns the family names the face's name table carries.
    ///
    /// The names are the family records of the name table (the typographic
    /// family first, then the plain family), decoded and deduplicated. A face
    /// without a name table carries no name.
    pub fn names(&self) -> &[String] {
        &self.names
    }
}

impl fmt::Debug for Font {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Font")
            .field("collection_index", &self.collection_index)
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

/// Parses a face from `bytes`, selecting `index` inside a TTC/OTC collection
/// (`0` for a plain font).
///
/// The bytes are copied into the returned [`Font`], which owns them.
///
/// # Errors
///
/// Returns [`GlyphError::InvalidFont`] when `bytes` is not a valid font or
/// `index` is out of range.
pub fn load_font(fs: &FontSystem, bytes: &[u8], index: u32) -> Result<Font, GlyphError> {
    let _ = fs;
    let parsed =
        ttf_parser::Face::parse(bytes, index).map_err(|error| GlyphError::InvalidFont {
            message: error.to_string(),
        })?;
    let os2 = parsed.tables().os2.map(|table| Os2Metrics {
        win_ascent: table.windows_ascender() as u16,
        win_descent: table.windows_descender().unsigned_abs(),
        typo_ascent: table.typographic_ascender(),
        typo_descent: table.typographic_descender(),
    });
    let names = family_names(&parsed);
    let face = FontVec::try_from_vec_and_index(bytes.to_vec(), index).map_err(|error| {
        GlyphError::InvalidFont {
            message: error.to_string(),
        }
    })?;
    let units_per_em = face.units_per_em().unwrap_or(1000.0);
    let extent = face.height_unscaled();
    let extent = if extent > 0.0 { extent } else { units_per_em };
    let scale_factor = extent / units_per_em;
    Ok(Font {
        face,
        collection_index: index,
        os2,
        names,
        units_per_em,
        scale_factor,
    })
}

/// Collects the family names of a parsed face.
///
/// The typographic family (name id 16) comes first, then the plain family
/// (name id 1); every record of both is kept, so a face that names itself
/// differently per platform is registered under each of its names. The names
/// are decoded per platform: the Unicode and Windows platforms store UTF-16BE,
/// the Macintosh platform stores single-byte text.
fn family_names(face: &ttf_parser::Face<'_>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for id in [16u16, 1u16] {
        for name in face.names() {
            if name.name_id != id {
                continue;
            }
            let Some(decoded) = decode_name(name.platform_id, name.name) else {
                continue;
            };
            let decoded = decoded.trim().to_string();
            if decoded.is_empty() || names.iter().any(|known| known == &decoded) {
                continue;
            }
            names.push(decoded);
        }
    }
    names
}

/// Decodes a name record's bytes for its platform.
///
/// The Unicode and Windows platforms store UTF-16BE; the Macintosh platform
/// stores single-byte text, which is read as Latin-1. A record that is not
/// valid text in its encoding is skipped.
fn decode_name(platform_id: ttf_parser::PlatformId, bytes: &[u8]) -> Option<String> {
    match platform_id {
        ttf_parser::PlatformId::Unicode | ttf_parser::PlatformId::Windows => {
            if !bytes.len().is_multiple_of(2) {
                return None;
            }
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair))
                .collect();
            String::from_utf16(&units).ok()
        }
        ttf_parser::PlatformId::Macintosh => {
            Some(bytes.iter().map(|byte| char::from(*byte)).collect())
        }
        ttf_parser::PlatformId::Iso | ttf_parser::PlatformId::Custom => None,
    }
}

/// Rasterizes `glyph` at `size_px` into an 8-bit coverage bitmap.
///
/// `size_px` is the *em size*: [`px_scale_for_height`] rescales it so a
/// full-width CJK glyph is exactly `size_px` pixels wide.
///
/// # Behavior
///
/// * Control characters produce an empty bitmap with zero advance.
/// * A character the face does not map has no glyph: [`GlyphError::MissingGlyph`]
///   is returned. The face that does map the character is chosen by the
///   middle layer (the per-character fallback), never substituted here; the
///   face's own default glyph is drawn on request, through
///   [`rasterize_default_glyph`].
/// * A glyph the face maps but does not outline (a space, a combining mark)
///   produces an empty bitmap carrying that glyph's advance.
/// * [`GlyphStyle::bold`] applies a 1 px rightward coverage dilation and adds
///   [`BOLD_ADVANCE`] to the drawn advance; [`glyph_advance`] reports the same
///   advance, so a layout that measures and a layout that draws agree.
/// * [`GlyphStyle::italic`] applies a synthetic oblique shear about the
///   glyph's vertical center without changing the advance.
///
/// # Errors
///
/// Returns [`GlyphError::Rasterize`] for a non-positive/non-finite `size_px`,
/// and [`GlyphError::MissingGlyph`] for a character the face does not map.
pub fn rasterize_glyph(
    fs: &FontSystem,
    font: &Font,
    glyph: char,
    size_px: f32,
    style: GlyphStyle,
) -> Result<GlyphBitmap, GlyphError> {
    let _ = fs;
    if size_px <= 0.0 || !size_px.is_finite() {
        return Err(GlyphError::Rasterize {
            message: format!("invalid glyph size {size_px}"),
        });
    }
    if glyph.is_control() {
        return Ok(GlyphBitmap::default());
    }

    let scale = px_scale_for_height(font, size_px);
    let scaled = font.face().as_scaled(scale);
    let id = scaled.glyph_id(glyph);
    if id == GlyphId(0) {
        return Err(GlyphError::MissingGlyph {
            codepoint: glyph as u32,
        });
    }
    Ok(rasterize_outline(font, scale, id, style))
}

/// Rasterizes the face's default glyph, the glyph the face draws for a
/// character it does not map.
///
/// The default glyph is the face's own `.notdef` glyph. A face whose
/// `.notdef` carries no outline draws an empty bitmap, so the pen stays
/// where it was and the run continues.
///
/// `glyph` names the character the default glyph is drawn for; it is the
/// character the error names when the face carries no glyph at all.
///
/// # Errors
///
/// Returns [`GlyphError::Rasterize`] for a non-positive/non-finite
/// `size_px`, and [`GlyphError::MissingGlyph`] when the face carries no
/// glyph at all.
pub fn rasterize_default_glyph(
    fs: &FontSystem,
    font: &Font,
    glyph: char,
    size_px: f32,
    style: GlyphStyle,
) -> Result<GlyphBitmap, GlyphError> {
    if size_px <= 0.0 || !size_px.is_finite() {
        return Err(GlyphError::Rasterize {
            message: format!("invalid glyph size {size_px}"),
        });
    }
    if !has_default_glyph(fs, font) {
        return Err(GlyphError::MissingGlyph {
            codepoint: glyph as u32,
        });
    }
    let scale = px_scale_for_height(font, size_px);
    Ok(rasterize_outline(font, scale, GlyphId(0), style))
}

/// Returns whether the face carries a glyph to draw for a character it does
/// not map.
///
/// The face's default glyph is the one it carries; a face that carries no
/// glyph at all cannot draw a character it does not map.
pub fn has_default_glyph(fs: &FontSystem, font: &Font) -> bool {
    let _ = fs;
    font.face().glyph_count() > 0
}

/// Rasterizes the glyph `id` of `font` at `scale` into an 8-bit coverage
/// bitmap.
///
/// A glyph the face carries without an outline produces an empty bitmap that
/// keeps the glyph's advance, so the pen still moves.
fn rasterize_outline(font: &Font, scale: PxScale, id: GlyphId, style: GlyphStyle) -> GlyphBitmap {
    let scaled = font.face().as_scaled(scale);
    let mut advance = round_advance(scaled.h_advance(id)) as f32;
    // The bold pixel is part of the advance whatever the glyph outlines, so the
    // no-outline and empty-bitmap returns below report it too.
    if style.bold {
        advance += BOLD_ADVANCE;
    }

    let positioned = id.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0));
    let Some(outline) = scaled.outline_glyph(positioned) else {
        // The face maps this glyph but it has no outline; keep its advance so
        // the pen still moves.
        return GlyphBitmap::new(0, 0, Vec::new(), 0.0, 0.0, advance);
    };

    let bounds = outline.px_bounds();
    let mut width = bounds.width() as u32;
    let height = bounds.height() as u32;
    let mut bearing_x = bounds.min.x;
    let bearing_y = (-bounds.min.y).round();

    if width == 0 || height == 0 {
        return GlyphBitmap::new(0, 0, Vec::new(), bearing_x, bearing_y, advance);
    }

    let w = width as usize;
    let h = height as usize;
    let mut coverage = vec![0u8; w * h];
    outline.draw(|dx, dy, value| {
        if value <= 0.0 {
            return;
        }
        let index = dy as usize * w + dx as usize;
        if let Some(slot) = coverage.get_mut(index) {
            let alpha = if value >= 1.0 {
                255
            } else {
                (value * 255.0 + 0.5) as u8
            };
            *slot = (*slot).max(alpha);
        }
    });

    if style.bold {
        coverage = dilate_right(&coverage, w, h);
        width += 1;
    }
    if style.italic {
        let (sheared, sheared_width, bearing_delta) = shear_coverage(&coverage, width, height);
        coverage = sheared;
        width = sheared_width;
        bearing_x += bearing_delta;
    }

    debug_assert_eq!(coverage.len(), width as usize * height as usize);
    GlyphBitmap::new(width, height, coverage, bearing_x, bearing_y, advance)
}

/// Returns whether the face maps `glyph` to a glyph of its own.
///
/// A control character has no glyph but needs none: the rasterizer draws it as
/// an empty bitmap, so it counts as present.
pub fn has_glyph(fs: &FontSystem, font: &Font, glyph: char) -> bool {
    let _ = fs;
    if glyph.is_control() {
        return true;
    }
    font.face().glyph_id(glyph) != GlyphId(0)
}

/// Returns whether the face at `index` in `bytes` maps `glyph` to a glyph.
///
/// This is the cheap form of [`has_glyph`]: it reads the character map of the
/// data without parsing the outlines, so a scan over the host's fonts stays
/// cheap.
pub fn font_data_has_glyph(fs: &FontSystem, bytes: &[u8], index: u32, glyph: char) -> bool {
    let _ = fs;
    if glyph.is_control() {
        return true;
    }
    let Ok(face) = ttf_parser::Face::parse(bytes, index) else {
        return false;
    };
    face.glyph_index(glyph).is_some_and(|id| id.0 != 0)
}

/// Returns the horizontal pen advance for `glyph`.
///
/// The result is the glyph's rounded advance plus [`BOLD_ADVANCE`] when the
/// style is bold, i.e. exactly the `advance` [`rasterize_glyph`] reports for the
/// same arguments: a measurement and a drawing of the same run advance alike.
/// Control characters advance by `0`.
///
/// # Errors
///
/// Returns [`GlyphError::Rasterize`] for a non-positive/non-finite `size_px`,
/// and [`GlyphError::MissingGlyph`] for a character the face does not map.
pub fn glyph_advance(
    fs: &FontSystem,
    font: &Font,
    glyph: char,
    size_px: f32,
    style: GlyphStyle,
) -> Result<f32, GlyphError> {
    let _ = fs;
    if size_px <= 0.0 || !size_px.is_finite() {
        return Err(GlyphError::Rasterize {
            message: format!("invalid glyph size {size_px}"),
        });
    }
    if glyph.is_control() {
        return Ok(0.0);
    }
    let scale = px_scale_for_height(font, size_px);
    let scaled = font.face().as_scaled(scale);
    let id = scaled.glyph_id(glyph);
    if id == GlyphId(0) {
        return Err(GlyphError::MissingGlyph {
            codepoint: glyph as u32,
        });
    }
    let mut advance = round_advance(scaled.h_advance(id)) as f32;
    if style.bold {
        advance += BOLD_ADVANCE;
    }
    Ok(advance)
}

/// Returns the scaled metrics of `font` at `size_px`.
///
/// `descent` is reported as a positive distance below the baseline, matching
/// [`FontMetrics`]; `units_per_em` falls back to `1000` when the face does not
/// expose it. The outline metrics come from the face's OS/2 table and stay
/// zero for a face without one. A non-positive or non-finite `size_px` yields
/// [`FontMetrics::default`].
pub fn font_metrics(fs: &FontSystem, font: &Font, size_px: f32) -> FontMetrics {
    let _ = fs;
    if size_px <= 0.0 || !size_px.is_finite() {
        return FontMetrics::default();
    }
    let scale = px_scale_for_height(font, size_px);
    let scaled = font.face().as_scaled(scale);
    let units_per_em = font.units_per_em;
    let mut metrics = FontMetrics {
        ascent: scaled.ascent(),
        descent: -scaled.descent(),
        line_gap: scaled.line_gap(),
        units_per_em,
        ..FontMetrics::default()
    };
    if let Some(os2) = font.os2 {
        let px_per_unit = size_px / units_per_em;
        metrics.otm_ascent = f32::from(os2.typo_ascent) * px_per_unit;
        metrics.otm_descent = f32::from(os2.typo_descent) * px_per_unit;
        if os2.win_ascent == 0 && os2.win_descent == 0 {
            metrics.win_ascent = metrics.ascent;
            metrics.win_descent = metrics.descent;
        } else {
            metrics.win_ascent = f32::from(os2.win_ascent) * px_per_unit;
            metrics.win_descent = f32::from(os2.win_descent) * px_per_unit;
        }
    }
    metrics
}

/// Converts an em size in pixels into an `ab_glyph` [`PxScale`].
///
/// `ab_glyph` treats `PxScale.y` as the font's line height (`ascent −
/// descent`), whereas a font height here is the em size. Rescaling by
/// `height / units_per_em` makes a full-width CJK glyph exactly `size_px`
/// pixels wide.
fn px_scale_for_height(font: &Font, size_px: f32) -> PxScale {
    // `rasterize_glyph`, `glyph_advance` and `font_metrics` all reject a
    // non-positive or non-finite `size_px` before they call this, so the scale
    // factor is positive here.
    debug_assert!(size_px > 0.0, "pixel size must be positive");
    PxScale::from(size_px * font.scale_factor)
}

/// Rounds a pixel-space advance: round-half-up for positive values
/// (`((x + 32) >> 6)` on 26.6 fixed point).
fn round_advance(advance: f32) -> i32 {
    (advance + 0.5).floor() as i32
}

/// Dilates `coverage` one pixel to the right (synthetic bold).
///
/// Returns a buffer one column wider; each output pixel is the maximum of the
/// source pixel and its left neighbour, so the shift never cascades beyond one
/// pixel.
fn dilate_right(coverage: &[u8], width: usize, height: usize) -> Vec<u8> {
    let out_w = width + 1;
    let mut out = vec![0u8; out_w * height];
    if width == 0 {
        return out;
    }
    for (src_row, dst_row) in coverage
        .chunks_exact(width)
        .zip(out.chunks_exact_mut(out_w))
        .take(height)
    {
        dst_row[0] = src_row[0];
        for x in 1..width {
            dst_row[x] = src_row[x - 1].max(src_row[x]);
        }
        dst_row[width] = src_row[width - 1];
    }
    out
}

/// Shears `coverage` horizontally about its vertical center (synthetic
/// italic).
///
/// Returns the sheared buffer, its width, and the shift to add to the bitmap's
/// left bearing. Rows are rounded to whole pixels, so no extra antialiasing is
/// introduced; the returned bearing is negative because the shear extends the
/// glyph to the left more than the right.
fn shear_coverage(coverage: &[u8], width: u32, height: u32) -> (Vec<u8>, u32, f32) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return (coverage.to_vec(), width, 0.0);
    }
    let half_h = h as f32 / 2.0;
    // `ITALIC_SLANT * (half_h - y)` is monotonically non-increasing in `y`.
    let max_shift = (ITALIC_SLANT * half_h).round() as i32;
    let min_shift = (ITALIC_SLANT * (half_h - (h - 1) as f32)).round() as i32;
    let new_w = w + (max_shift - min_shift) as usize;
    let mut out = vec![0u8; new_w * h];
    for (y, src_row) in coverage.chunks_exact(w).take(h).enumerate() {
        let shift = (ITALIC_SLANT * (half_h - y as f32)).round() as i32;
        let offset = (shift - min_shift) as usize;
        out[y * new_w + offset..][..w].copy_from_slice(src_row);
    }
    (out, new_w as u32, min_shift as f32)
}
