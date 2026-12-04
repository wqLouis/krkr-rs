//! L2 text layout, glyph-atlas composition and GPU projection.
//!
//! The module delegates the hard parts:
//!
//! * **Layout/shaping/bidi/line-breaking/font-fallback** go to
//!   [`cosmic_text`], a pure-Rust text stack (harfrust shaping, `fontdb`
//!   discovery/fallback, `unicode-bidi`, `unicode-linebreak`).
//! * **Rasterization** is the L1 [`render`] `FontSystem` /
//!   [`render::rasterize_glyph`] / [`render::glyph_advance`] /
//!   [`render::font_metrics`] contract. L1 owns the font and the coverage
//!   bitmap; L2 owns the *atlas* that packs those bitmaps.
//! * **GPU projection** is the L1 quad pipeline: [`project_text`] turns
//!   positioned glyphs into per-glyph [`RenderContent::Texture`] quads against
//!   an L2-owned [`GlyphAtlas`].
//!
//! Script-visible text is drawn by compositing per-character coverage into the
//! layer's [`BitmapState`] ([`rasterize_text_coverage`] +
//! [`compose_text_into`]), so `getPixel` and every other readback observe the
//! same composited pixels. The [`GlyphAtlas`] path rasterizes the
//! same coverage once, packs it into a texture, and [`project_text`] emits
//! textured quads for the L1 pipeline; it needs a live [`RenderPipeline`].
//!
//! ## State
//!
//! Everything here is explicit caller-owned state: [`TextEngine`] holds the
//! shaping system and the registered faces, [`GlyphAtlas`] holds the atlas
//! texture, its CPU mirror and the glyph cache, and [`TextCoverageCache`]
//! holds the rasterized character masks and their blurred shadows. There are
//! no globals, no statics and no hidden caches.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;

use api::geometry::{PixelRegion, RectF};
use api::glyph::{GlyphBackend, GlyphBitmap, GlyphStyle};
use render::{
    Font, FontMetrics, FontSystem, RenderContent, RenderNode, RenderNodeId, RenderPipeline,
    RenderScene, RenderState, Texture, TextureDesc, TextureFormat,
};

use crate::BitmapState;
use crate::font::{FontFace, FontId, FontRegistry};
use crate::hasher::{Map, map};
use crate::layer_ops::{RectI, intersect_rect};

use cosmic_text::fontdb;
use cosmic_text::{Attrs, Buffer, Family, FontSystem as CosmicFontSystem, Metrics, Shaping};

/// Maximum number of entries held by each L2 text memo.
///
/// It bounds the rasterized character masks ([`TextCoverageCache`]), the
/// shaped-layout memo, the per-character advance memo and the
/// missing-family memo ([`TextEngine`]) and the glyph atlas' entry map
/// ([`GlyphAtlas`]).
pub const MAX_TEXT_CACHE_ENTRIES: usize = 1300;

/// Errors produced by text layout, atlas composition and projection.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TextError {
    /// A [`FontId`] was used that was not registered on this engine.
    #[error("font {0} is not registered")]
    UnknownFont(usize),
    /// The requested pixel size is zero, negative or not finite.
    #[error("invalid text size {0}")]
    InvalidSize(f32),
    /// The font data is not a usable face at the requested collection index.
    #[error("invalid font data: {message}")]
    InvalidFont {
        /// Human-readable description of the failure.
        message: String,
    },
    /// No registered face provides the character, and the requested face
    /// carries no glyph at all, so there is no glyph to draw and no extent
    /// to measure.
    ///
    /// The per-character fallback draws a character the requested face does
    /// not carry with the default face, then with a host face that carries
    /// it, and finally with the requested face's own default glyph. A face
    /// that carries no glyph at all has nothing left to draw.
    #[error("no registered face provides the character U+{codepoint:04X}")]
    MissingGlyph {
        /// The code point no face provides.
        codepoint: u32,
    },
    /// No installed system font provides the requested family.
    #[error("no system font provides family '{family}'")]
    FontNotFound {
        /// Requested family name.
        family: String,
    },
    /// The host's font directories could not be read.
    ///
    /// The scan that reads them failed and the read that followed it failed
    /// too, so the host's faces are unknown and no face can be resolved from
    /// them.
    #[error("the host's font scan failed: {message}")]
    HostFontScan {
        /// Human-readable description of the failure.
        message: String,
    },
    /// The glyph atlas has no free cell for the requested bitmap.
    ///
    /// This is never silently worked around: the caller must grow or recreate
    /// the atlas.
    #[error("glyph atlas ({width}x{height}) has no room for the glyph")]
    AtlasFull {
        /// Atlas width in pixels.
        width: u32,
        /// Atlas height in pixels.
        height: u32,
    },
    /// A coverage mask's byte count does not match its dimensions.
    #[error("coverage mask {width}x{height} has {len} bytes")]
    InvalidCoverage {
        /// Declared mask width.
        width: u32,
        /// Declared mask height.
        height: u32,
        /// Number of coverage bytes supplied.
        len: usize,
    },
    /// A coverage convolution would produce a mask too large to allocate.
    #[error("blurring coverage by {blur_width} pixels overflows the mask size")]
    MaskTooLarge {
        /// Requested blur width in pixels.
        blur_width: i32,
    },
    /// The L1 glyph rasterizer failed.
    #[error(transparent)]
    Glyph(#[from] api::error::GlyphError),
    /// An L1 render action (texture creation/upload) failed.
    #[error(transparent)]
    Render(#[from] api::error::RenderError),
}

/// Style of a run of text.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct TextStyle {
    /// Em size in pixels.
    pub size_px: f32,
    /// Synthetic bold (applied by the L1 rasterizer).
    pub bold: bool,
    /// Synthetic italic/oblique (applied by the L1 rasterizer).
    pub italic: bool,
    /// Straight-alpha RGBA text colour.
    ///
    /// This is **not** part of the glyph-atlas cache key: the atlas stores
    /// colour-independent coverage and the colour is applied as a per-node
    /// tint, so recolouring reuses cached glyphs.
    pub color: [u8; 4],
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            size_px: 16.0,
            bold: false,
            italic: false,
            color: [0, 0, 0, 255],
        }
    }
}

impl TextStyle {
    /// Creates a style at `size_px` with default colour and no synthesis.
    pub const fn new(size_px: f32) -> Self {
        Self {
            size_px,
            ..Self::DEFAULT
        }
    }

    const DEFAULT: Self = Self {
        size_px: 16.0,
        bold: false,
        italic: false,
        color: [0, 0, 0, 255],
    };

    /// Returns the L1 rasterizer style for this text style.
    const fn glyph_style(self) -> GlyphStyle {
        GlyphStyle {
            bold: self.bold,
            italic: self.italic,
        }
    }
}

/// One glyph after shaping and layout, in the text's local coordinate space.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct LaidOutGlyph {
    /// Unicode code point of the glyph's cluster.
    pub codepoint: char,
    /// Face the glyph was shaped with.
    pub font: FontId,
    /// Zero-based visual line index.
    pub line: usize,
    /// Pen x offset from the text origin, in pixels.
    pub x: f32,
    /// Baseline y offset from the text origin, in pixels (y grows down).
    ///
    /// A line's baseline is the face's ascent in whole pixels, so a glyph's
    /// ink starts `bearing_y` pixels above it.
    pub baseline_y: f32,
    /// Shaped advance of the glyph, in pixels.
    pub advance: f32,
}

/// The result of laying out one string.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct TextLayout {
    /// Positioned glyphs in visual order.
    pub glyphs: Vec<LaidOutGlyph>,
    /// Maximum line width in pixels.
    pub width: f32,
    /// Total height in pixels (`line_height * line_count`).
    pub height: f32,
    /// Baseline-to-baseline line height used for the layout.
    pub line_height: f32,
}

impl TextLayout {
    /// Returns `true` if the layout contains no glyphs.
    pub fn is_empty(&self) -> bool {
        self.glyphs.is_empty()
    }

    /// Returns the number of positioned glyphs.
    pub fn len(&self) -> usize {
        self.glyphs.len()
    }
}

/// An 8-bit single-channel coverage mask with the position of its top-left
/// corner in a text's local coordinate space.
///
/// `coverage` holds exactly `width * height` row-major bytes, where `0` is
/// fully transparent and `255` fully covered. The constructor enforces that
/// invariant, so a mask is always internally consistent. The coverage buffer is
/// shared (refcounted) so placing the same mask at a different pen position is a
/// cheap handle copy, not a pixel copy.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct CoverageMask {
    x: f32,
    y: f32,
    width: u32,
    height: u32,
    coverage: Arc<Vec<u8>>,
}

impl CoverageMask {
    /// Creates a coverage mask from a positioned buffer.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::InvalidCoverage`] when `coverage.len()` is not
    /// exactly `width * height`.
    pub fn new(
        x: f32,
        y: f32,
        width: u32,
        height: u32,
        coverage: Vec<u8>,
    ) -> Result<Self, TextError> {
        if coverage.len() as u64 != u64::from(width) * u64::from(height) {
            return Err(TextError::InvalidCoverage {
                width,
                height,
                len: coverage.len(),
            });
        }
        Ok(Self {
            x,
            y,
            width,
            height,
            coverage: Arc::new(coverage),
        })
    }

    /// The mask's left edge in text-local pixels.
    pub const fn x(&self) -> f32 {
        self.x
    }

    /// The mask's top edge in text-local pixels.
    pub const fn y(&self) -> f32 {
        self.y
    }

    /// The mask width in pixels.
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// The mask height in pixels.
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The row-major `width * height` coverage bytes.
    pub fn coverage(&self) -> &[u8] {
        self.coverage.as_slice()
    }

    /// Returns `true` when the mask has no pixels.
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Cache key for a shaped [`TextLayout`].
///
/// It covers every input that affects shaping: the face, the text, the size,
/// the synthetic style and the wrap width. The text colour is deliberately
/// absent because colour does not move glyphs, so recolouring a label reuses
/// its layout.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LayoutKey {
    /// Registered face index.
    font: FontId,
    /// The number of registered faces.
    ///
    /// The shaper picks a face per character from the registered ones, so a
    /// newly registered face changes the shaping inputs.
    faces: usize,
    /// Source text.
    text: String,
    /// `size_px.to_bits()` (so the key stays `Eq`).
    size_bits: u32,
    /// Synthetic bold.
    bold: bool,
    /// Synthetic italic.
    italic: bool,
    /// `wrap_width.to_bits()` when wrapping takes effect.
    wrap_bits: Option<u32>,
}

/// Borrowed lookup key for [`LayoutKey`] so cache hits avoid allocating a
/// `String`.
///
/// Field order and types must match [`LayoutKey`] so `#[derive(Hash)]` produces
/// the exact same hash value.
#[derive(Hash)]
struct LayoutKeyRef<'a> {
    font: FontId,
    faces: usize,
    text: &'a str,
    size_bits: u32,
    bold: bool,
    italic: bool,
    wrap_bits: Option<u32>,
}

impl hashbrown::Equivalent<LayoutKey> for LayoutKeyRef<'_> {
    fn equivalent(&self, key: &LayoutKey) -> bool {
        self.font == key.font
            && self.faces == key.faces
            && self.size_bits == key.size_bits
            && self.bold == key.bold
            && self.italic == key.italic
            && self.wrap_bits == key.wrap_bits
            && self.text == key.text
    }
}

/// Cache key for one measured per-character advance.
///
/// It covers every input the rasterizer's advance depends on: the face, the
/// character, the exact pixel size and the synthetic style. The text colour
/// is absent because colour does not move a glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AdvanceKey {
    /// Registered face index.
    font: FontId,
    /// Code point.
    codepoint: char,
    /// `size_px.to_bits()` (so the key stays `Eq`).
    size_bits: u32,
    /// Synthetic bold.
    bold: bool,
    /// Synthetic italic.
    italic: bool,
}

/// The host's font role and the state of its resolution.
///
/// The host selects the role; the text service resolves it on its first use,
/// so the host's faces are registered then and not when they are selected. A
/// game that asks about no font never registers a host face.
#[derive(Debug)]
struct HostFaces {
    /// The families the host installs as its own default font, in the order
    /// the engine tries them. The resolution takes them, so a resolved role
    /// holds none.
    default_families: Vec<String>,
    /// Whether the default face has been resolved.
    resolved: bool,
}

/// The database the host's font directories provide, and what the scan found.
struct HostFontDatabase {
    /// The faces the host's directories provide.
    database: fontdb::Database,
    /// The number of faces the scan found.
    faces: usize,
    /// The number of directories the scan read.
    directories: usize,
    /// The thread that read the directories.
    thread: ThreadId,
}

/// The host font scan: the database the host's font directories provide.
///
/// The scan runs on a thread of its own, so the request that needs a host
/// face does not read the host's font directories on the thread that asks.
/// The scan starts when the host selects its role, so it runs while the
/// game starts up instead of inside the first font request, and it publishes
/// its result when it has one. A request that arrives before the result
/// waits for the scan.
struct HostFontScan {
    /// The state the scan and its waiter share.
    shared: Arc<Mutex<HostScanState>>,
    /// Signalled when the scan publishes its result.
    ready: Arc<Condvar>,
}

/// The state of the host font scan.
enum HostScanState {
    /// The scan is running.
    Running,
    /// The scan produced the host's faces.
    ///
    /// The database is shared, not moved: the scan keeps it, so a request
    /// that needs the host's faces again reads the same one.
    Ready(Arc<HostFontDatabase>),
    /// The scan failed; the failure is reported to every request that needs
    /// the host's faces.
    Failed(String),
}

/// Locks the host scan's state, recovering from a poisoned lock.
fn lock_host_scan(state: &Mutex<HostScanState>) -> MutexGuard<'_, HostScanState> {
    match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Waits for the host scan to publish its result.
fn wait_host_scan<'a>(
    condvar: &Condvar,
    state: MutexGuard<'a, HostScanState>,
) -> MutexGuard<'a, HostScanState> {
    match condvar.wait(state) {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The message of the panic the host font scan caught.
///
/// The panic of a scan thread is reported to the request that waits for it,
/// so the failure names itself instead of ending the process.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else {
        "the scan panicked".to_owned()
    }
}

/// L2 text service: shaping/layout system plus registered faces.
///
/// Created once per engine and owned by it. It keeps no globals; the glyph
/// atlas and render state are separate explicit values.
#[non_exhaustive]
pub struct TextEngine {
    /// L1 stateless rasterizer service.
    render_system: FontSystem,
    /// `cosmic-text` shaping/layout system (stateless service).
    cosmic: CosmicFontSystem,
    /// The registered faces, the names they answer to and the role the
    /// default face holds.
    registry: FontRegistry,
    /// The host font database used by [`TextEngine::load_system_font`], once
    /// it is built.
    ///
    /// It is kept separate from the shaping database so that only explicitly
    /// resolved faces participate in layout. The database is shared with the
    /// scan that built it, so a request that needs the host's faces again
    /// reads the same one.
    system_fonts: Option<Arc<HostFontDatabase>>,
    /// System-font directories the host supplied through
    /// [`TextEngine::set_system_font_dirs`]. They are scanned, in addition to
    /// `fontdb`'s default locations, when the system database is first built.
    system_font_dirs: Vec<PathBuf>,
    /// The host's font role, and whether it has been resolved.
    ///
    /// `None` when the host selected no role: the text service then
    /// registers no host face, and every face comes from a script.
    host_faces: Option<HostFaces>,
    /// The host font scan, when the host selected its role.
    ///
    /// The scan runs on a thread of its own and publishes the database it
    /// builds; the text service takes it when it first needs a host face.
    host_scan: Option<HostFontScan>,
    /// The thread that read the host's font directories.
    ///
    /// The scan runs off the thread that asks for a face, so the request
    /// never reads the host's font directories itself. The id is kept as
    /// the evidence of that. A text service whose host selected no role has
    /// no scan and reads the directories on the thread that asks.
    host_font_thread: Option<ThreadId>,
    /// The number of times the host font database was built.
    ///
    /// The database is built once, on the first use of the text service.
    system_database_builds: usize,
    /// The first face the engine registered.
    /// Memoized shaped layouts, keyed by shaping inputs only. Bounded at the
    /// cache limit with least-recently-used eviction.
    layout_cache: LruCache<LayoutKey, TextLayout>,
    /// Memoized per-character advances, keyed by face, character, size and
    /// synthetic style. Bounded at [`MAX_TEXT_CACHE_ENTRIES`] with
    /// least-recently-used eviction.
    advance_cache: LruCache<AdvanceKey, f32>,
    /// Families the host's installed fonts do not provide, memoized so that a
    /// repeated exact lookup does not scan the font database again. Bounded at
    /// [`MAX_TEXT_CACHE_ENTRIES`] with least-recently-used eviction.
    missing_system_families: LruCache<String, ()>,
    /// The host face that carries a character, memoized per character.
    ///
    /// The per-character search over the host's faces reads the host's font
    /// files, so the face it found is memoized: a repeated request for the
    /// same character does not read them again. The memo is dropped with the
    /// database it describes.
    host_glyph_faces: LruCache<char, Option<FontId>>,
}

impl TextEngine {
    /// Creates an empty text engine with no registered faces.
    ///
    /// The shaping database starts empty: only faces added with
    /// [`TextEngine::add_font`] or resolved with
    /// [`TextEngine::load_system_font`] are available, which keeps
    /// rendering deterministic and free of unrelated host font state.
    pub fn new() -> Self {
        Self {
            render_system: render::create_font_system(),
            cosmic: CosmicFontSystem::new_with_locale_and_db(
                String::new(),
                cosmic_text::fontdb::Database::new(),
            ),
            registry: FontRegistry::new(),
            system_fonts: None,
            system_font_dirs: Vec::new(),
            host_faces: None,
            host_scan: None,
            host_font_thread: None,
            system_database_builds: 0,
            layout_cache: LruCache::new(MAX_TEXT_CACHE_ENTRIES),
            advance_cache: LruCache::new(MAX_TEXT_CACHE_ENTRIES),
            missing_system_families: LruCache::new(MAX_TEXT_CACHE_ENTRIES),
            host_glyph_faces: LruCache::new(MAX_TEXT_CACHE_ENTRIES),
        }
    }

    /// Selects the host's system-font directories.
    ///
    /// The directories are read by the host font scan, which runs on a
    /// thread of its own when the host selects its role. A scan reads the
    /// directories it was started with, so a new list starts a new scan:
    /// the thread of the old scan publishes into a state nobody reads any
    /// more.
    ///
    /// The missing-family memo is dropped with the database it describes: a
    /// family the previous directories did not provide may be in the new ones.
    /// The per-character host memo is dropped with it for the same reason.
    pub fn set_system_font_dirs(&mut self, dirs: Vec<PathBuf>) {
        self.system_font_dirs = dirs;
        self.system_fonts = None;
        self.missing_system_families.clear();
        self.host_glyph_faces.clear();
        // A scan that is running reads the directories it was started with,
        // so the new list starts a new scan.
        if self.host_scan.is_some() {
            self.host_scan = None;
            self.start_host_scan();
        }
    }

    /// Selects the host's font role.
    ///
    /// `default_families` names the families the host installs as its own
    /// default font, in the order the engine tries them; the first one the
    /// host provides becomes the engine's default face, the face a face name
    /// that resolves to nothing takes its metrics from, and the face the
    /// per-character fallback reaches for when the requested face does not
    /// carry a character.
    ///
    /// The role is resolved on the first use of the text service, not here:
    /// the host's faces are registered then, so a game that asks about no font
    /// never registers a host face. Selecting the role starts the host font
    /// scan, so the scan runs while the game starts up. Select the role
    /// before any face is resolved.
    pub fn set_host_faces(&mut self, default_families: Vec<String>) {
        self.host_faces = Some(HostFaces {
            default_families,
            resolved: false,
        });
        self.start_host_scan();
    }

    /// Starts the host font scan on a thread of its own.
    ///
    /// The scan reads the host's font directories, which is the work the
    /// first face request would otherwise do on the thread that asks for it.
    /// The scan starts when the host selects its role, so it runs while the
    /// game starts up; the request that needs a host face waits for the scan
    /// that is already running.
    ///
    /// A scan that is already running is left alone: it reads the
    /// directories the host selected.
    fn start_host_scan(&mut self) {
        if self.host_scan.is_some() {
            return;
        }
        let dirs = self.system_font_dirs.clone();
        let shared = Arc::new(Mutex::new(HostScanState::Running));
        let ready = Arc::new(Condvar::new());
        let worker_shared = Arc::clone(&shared);
        let worker_ready = Arc::clone(&ready);
        let worker = std::thread::Builder::new()
            .name("krkr-font-scan".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    scan_host_faces(&dirs)
                }));
                let mut state = lock_host_scan(&worker_shared);
                *state = match result {
                    Ok(database) => HostScanState::Ready(Arc::new(database)),
                    Err(payload) => HostScanState::Failed(panic_message(payload)),
                };
                worker_ready.notify_all();
            });
        match worker {
            Ok(_) => {
                self.host_scan = Some(HostFontScan { shared, ready });
            }
            Err(error) => {
                // The scan could not start: the faces are read on the thread
                // that asks for them, and the failure is reported.
                log::warn!("engine.text: the host's system font scan could not start: {error}");
            }
        }
    }

    /// Resolves the host's default face, once.
    ///
    /// The default face is the oldest registered face, so the host's own
    /// default font is registered before any script face. It is resolved on
    /// the first use of the text service, so a game that asks about no font
    /// never registers a host face. The guard lives with the state it
    /// guards, so the work happens on whichever thread asks first and it
    /// happens once: the text service is reached through an exclusive
    /// borrow, so two callers cannot ask for the role at the same time.
    ///
    /// A host that selected no role resolves nothing: every face then comes
    /// from a script.
    fn resolve_host_default_face(&mut self) {
        let Some(faces) = self.host_faces.as_mut() else {
            return;
        };
        if faces.resolved {
            return;
        }
        faces.resolved = true;
        // The families are taken out of the role, so the engine registers the
        // faces without borrowing it.
        let default_families = std::mem::take(&mut faces.default_families);
        if let Err(error) = self.install_default_face(&default_families) {
            log::warn!(
                "engine.text: no installed system face provides the host's default font: {error}"
            );
        }
        // The role is named so the host log says which face fills it.
        let default_name = match self.default_face_id() {
            Some(id) => self.family_name(id).unwrap_or("none"),
            None => "none",
        };
        log::info!("engine.text: the system default face is {default_name}");
    }

    /// Registers a font face from `bytes` (a TTF/OTF, or a TTC/OTC with
    /// `index`) and returns its id.
    ///
    /// The same bytes are loaded into both the L1 rasterizer and the
    /// `cosmic-text` shaping database so layout and rasterization agree on the
    /// face. The face is registered under every family name its name table
    /// carries, so it is found under each of them.
    ///
    /// The host's default face is resolved first, so the host's own face
    /// stays the oldest one and the default face is the host's.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::Glyph`] when the L1 rasterizer rejects the data
    /// and [`TextError::InvalidFont`] when `index` is not a face in the
    /// collection.
    pub fn add_font(&mut self, bytes: &[u8], index: u32) -> Result<FontId, TextError> {
        self.resolve_host_default_face();
        let face = render::load_font(&self.render_system, bytes, index)?;
        self.register_face(bytes, index, face)
    }

    /// Registers a face the rasterizer parsed, under the same bytes.
    ///
    /// The face enters the shaping database from the bytes it was parsed
    /// from, so the layout and the rasterization agree on it.
    fn register_face(&mut self, bytes: &[u8], index: u32, face: Font) -> Result<FontId, TextError> {
        let source = cosmic_text::fontdb::Source::Binary(Arc::new(bytes.to_vec()));
        let ids = self.cosmic.db_mut().load_font_source(source);
        let cosmic = *ids
            .get(index as usize)
            .ok_or_else(|| TextError::InvalidFont {
                message: format!("font collection has no face at index {index}"),
            })?;
        let family = self
            .cosmic
            .db()
            .face(cosmic)
            .and_then(|info| info.families.first())
            .map(|(name, _)| name.clone())
            .unwrap_or_default();
        let mut names = face.names().to_vec();
        if !family.is_empty() && !names.iter().any(|name| name == &family) {
            names.push(family.clone());
        }
        let id = self.registry.register(FontFace {
            names,
            family,
            render: face,
        });
        Ok(id)
    }

    /// Looks up a face registered under `family` (case-insensitive).
    pub fn font_id(&self, family: &str) -> Option<FontId> {
        self.registry.by_name(family)
    }

    /// Records `name` as resolving to `id`.
    ///
    /// An alias is the name a caller asked for (a face name with a
    /// comma-separated candidate list, a storage path): it resolves the same
    /// face on the next lookup, but it is not a name the face itself carries,
    /// so it stays out of the registered-name list.
    pub fn alias(&mut self, name: &str, id: FontId) {
        self.registry.alias(name, id);
    }

    /// The font registry: the registered faces, the names they answer to and
    /// the default face.
    ///
    /// The registry describes the faces the engine knows. The host's role is
    /// resolved through [`TextEngine::default_face`], which resolves it
    /// first.
    pub fn registry(&self) -> &FontRegistry {
        &self.registry
    }

    /// The engine's default face: the oldest registered face.
    ///
    /// The engine's default face: the oldest registered face.
    ///
    /// The host's own default font is registered before any script face, so
    /// it is the oldest one, and the registry answers it.
    fn default_face_id(&self) -> Option<FontId> {
        self.registry.default_face()
    }

    /// The default face: the oldest registered face.
    ///
    /// The default face supplies the metrics of a face name that resolves to
    /// nothing. The host's default face is resolved first, so the host's own
    /// default font is the default face.
    pub fn default_face(&mut self) -> Option<FontId> {
        self.resolve_host_default_face();
        self.default_face_id()
    }

    /// The name the default face is registered under.
    ///
    /// The host's default face is resolved first, so the name is the host's
    /// own default font.
    pub fn default_face_name(&mut self) -> Option<&str> {
        self.resolve_host_default_face();
        self.default_face_id()
            .and_then(|id| self.registry.face(id))
            .and_then(|face| face.names.first())
            .map(String::as_str)
    }

    /// The registered face names, newest first, without the oldest name.
    ///
    /// The host's default face is resolved first, so the list holds the
    /// faces the host provides.
    pub fn registered_face_names(&mut self) -> Vec<String> {
        self.resolve_host_default_face();
        self.registry.list_names()
    }

    /// Resolves `family` against the host's installed fonts, registers the
    /// matched face and returns its id.
    ///
    /// The family is matched case-insensitively, including the localized
    /// family names in the font's name table. Only the resolved face is
    /// loaded into the shaping database, so layout never picks up an
    /// unrelated system font.
    ///
    /// A family the host does not provide is memoized, so a repeated query
    /// reports the same [`TextError::FontNotFound`] without scanning the host
    /// font database again. The memo holds misses only: a family the host does
    /// provide resolves on the first query, and a face registered afterwards
    /// is found by [`TextEngine::font_id`] before the memo is consulted. The
    /// memo is dropped when [`TextEngine::set_system_font_dirs`] rebuilds the
    /// font database.
    ///
    /// The host's default face is resolved first, so the face the host
    /// provides is found under its own name instead of being registered a
    /// second time.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::FontNotFound`] when no installed face carries
    /// `family`, and propagates the registration errors of
    /// [`TextEngine::add_font`].
    pub fn load_system_font(&mut self, family: &str) -> Result<FontId, TextError> {
        self.resolve_host_default_face();
        let key = family.to_lowercase();
        // A face registered on this engine resolves by name, so a family added
        // after a failed lookup is not shadowed by the memoized miss.
        if let Some(id) = self.font_id(family) {
            self.missing_system_families.remove(&key);
            return Ok(id);
        }
        if self.missing_system_families.get(&key).is_some() {
            return Err(TextError::FontNotFound {
                family: family.to_string(),
            });
        }
        let (bytes, index) = match self.system_face_bytes(family) {
            Ok(found) => found,
            Err(error) => {
                if matches!(error, TextError::FontNotFound { .. }) {
                    self.missing_system_families.insert(key, ());
                }
                return Err(error);
            }
        };
        self.missing_system_families.remove(&key);
        self.finish_system_face(family, &bytes, index)
    }

    /// The host font database, taken from the host font scan.
    ///
    /// The database is built once, by the scan the host started when it
    /// selected its role: the first use waits for that scan and reads the
    /// database it built, and every later use reads the database the first
    /// use took. A text service whose host selected no role has no scan:
    /// the first use reads the host's font directories itself.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::HostFontScan`] when the scan failed and the
    /// directories could not be read either.
    fn system_database(&mut self) -> Result<Arc<HostFontDatabase>, TextError> {
        if let Some(scanned) = self.system_fonts.as_ref() {
            return Ok(Arc::clone(scanned));
        }
        let scanned = self.host_scan_database()?;
        // The scan's own report, printed where the faces are used: the
        // same words the scan printed when it ran on the thread that
        // asked for a face.
        if scanned.faces == 0 {
            log::info!(
                "engine.text: the host's system font scan found no font in directories={}; \
                 text has no face to fall back to",
                scanned.directories
            );
        } else {
            log::info!(
                "engine.text: the host's system font scan found faces={} in directories={}",
                scanned.faces,
                scanned.directories
            );
        }
        self.host_font_thread = Some(scanned.thread);
        self.system_database_builds += 1;
        self.system_fonts = Some(Arc::clone(&scanned));
        Ok(scanned)
    }

    /// The database the host's font directories provide, waiting for the
    /// scan that is already running.
    ///
    /// The wait is on the scan alone: the request that needs a host face
    /// waits for the scan and never reads the host's font directories
    /// itself.
    ///
    /// A text service whose host selected no role has no scan: the
    /// directories are read here, on the thread that asked for a face.
    ///
    /// A scan that failed does not leave the host's faces unknown: the scan
    /// is an eager read of the directories, and a read that failed is read
    /// again here, on the thread that asks. The failure is reported, and the
    /// read is guarded, so a font database that fails twice is a typed error
    /// and not a process that ends.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::HostFontScan`] when the scan failed and the
    /// directories could not be read either.
    fn host_scan_database(&mut self) -> Result<Arc<HostFontDatabase>, TextError> {
        let Some(scan) = self.host_scan.as_ref() else {
            return self.read_host_faces();
        };
        let mut state = lock_host_scan(&scan.shared);
        loop {
            if let HostScanState::Failed(message) = &*state {
                let message = message.clone();
                drop(state);
                log::warn!(
                    "engine.text: the host's system font scan failed: {message}; \
                     the font directories are read again"
                );
                return self.read_host_faces();
            }
            if let HostScanState::Ready(database) = &*state {
                return Ok(Arc::clone(database));
            }
            // The scan has not published its result: wait for it.
            state = wait_host_scan(&scan.ready, state);
        }
    }

    /// Reads the host's font directories on the thread that asks for a face.
    ///
    /// The read is guarded: a font database that panics is reported as
    /// [`TextError::HostFontScan`] instead of ending the process.
    fn read_host_faces(&self) -> Result<Arc<HostFontDatabase>, TextError> {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            scan_host_faces(&self.system_font_dirs)
        }));
        match result {
            Ok(database) => Ok(Arc::new(database)),
            Err(payload) => Err(TextError::HostFontScan {
                message: panic_message(payload),
            }),
        }
    }

    /// The number of times the host font database was built.
    ///
    /// The database is built once, on the first use of the text service: a
    /// second use reads the database the first use built. The value never
    /// affects rendering.
    pub fn system_database_builds(&self) -> usize {
        self.system_database_builds
    }

    /// Reads the bytes and collection index of the system face matching
    /// `family`.
    fn system_face_bytes(&mut self, family: &str) -> Result<(Vec<u8>, u32), TextError> {
        let scanned = self.system_database()?;
        let system = &scanned.database;
        find_family(system, family)
            .and_then(|id| system.with_face_data(id, |data, index| (data.to_vec(), index)))
            .ok_or_else(|| TextError::FontNotFound {
                family: family.to_string(),
            })
    }

    /// Registers a system face already read from the font database and
    /// aliases `family` to it.
    fn finish_system_face(
        &mut self,
        family: &str,
        bytes: &[u8],
        index: u32,
    ) -> Result<FontId, TextError> {
        let id = self.add_font(bytes, index)?;
        self.registry.alias(family, id);
        Ok(id)
    }

    /// Returns the L1 face for `id`, if registered.
    pub fn face(&self, id: FontId) -> Option<&Font> {
        self.registry.face(id).map(|face| &face.render)
    }

    /// Returns the family name registered for `id`, if the face has one.
    pub fn family_name(&self, id: FontId) -> Option<&str> {
        self.registry
            .face(id)
            .map(|face| face.family.as_str())
            .filter(|family| !family.is_empty())
    }

    /// Returns whether the face `id` maps `codepoint` to a glyph of its own.
    pub fn has_glyph(&self, id: FontId, codepoint: char) -> bool {
        self.registry
            .face(id)
            .is_some_and(|face| render::has_glyph(&self.render_system, &face.render, codepoint))
    }

    /// The face that draws `codepoint` for a request for `id`.
    ///
    /// The requested face draws the character when it maps it. Otherwise the
    /// default face draws it, when the default face maps it; otherwise a
    /// host face that maps this character draws it. A character no face maps
    /// is drawn by the requested face's own default glyph.
    ///
    /// The host's faces are searched per character, and the face the search
    /// found is memoized, so a repeated request for the same character does
    /// not read the host's font files again. A host whose faces cannot be
    /// read yields no face, and the failure is recorded: the resolution
    /// continues with the faces that are registered.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] when `id` is not registered, and
    /// [`TextError::MissingGlyph`] when the requested face carries no glyph
    /// at all.
    pub fn provider_for(&mut self, id: FontId, codepoint: char) -> Result<FontId, TextError> {
        let face = self
            .registry
            .face(id)
            .ok_or(TextError::UnknownFont(id.index()))?;
        if render::has_glyph(&self.render_system, &face.render, codepoint) {
            return Ok(id);
        }
        // The requested face does not carry the character: it can still draw
        // its own default glyph, so the substitute is available.
        let has_default = render::has_default_glyph(&self.render_system, &face.render);
        // The default face is the face the fallback reaches for. It is
        // resolved here, because this is the first character that needs it.
        self.resolve_host_default_face();
        if let Some(default) = self.default_face_id()
            && default != id
        {
            let default_face = self
                .registry
                .face(default)
                .ok_or(TextError::UnknownFont(default.index()))?;
            if render::has_glyph(&self.render_system, &default_face.render, codepoint) {
                return Ok(default);
            }
        }
        // Then a host face that carries this character.
        if let Some(host) = self.host_face_for(codepoint)
            && host != id
        {
            return Ok(host);
        }
        // Nothing carries the character: the requested face draws its own
        // default glyph in its place.
        if has_default {
            return Ok(id);
        }
        Err(TextError::MissingGlyph {
            codepoint: codepoint as u32,
        })
    }

    /// The measured extent of one character in the face `id`.
    ///
    /// The measurement follows the requested face: a character the face maps
    /// measures the advance the rasterizer reports for it, and a character the
    /// face does not map measures the face's em box (the requested size in
    /// pixels). The face that would draw the character never contributes to a
    /// measurement, so a measurement and a drawing of the same character can
    /// differ.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] when `id` is not registered, and
    /// [`TextError::InvalidSize`] for a bad size.
    pub fn measure_code_unit(
        &mut self,
        id: FontId,
        codepoint: char,
        style: &TextStyle,
    ) -> Result<f32, TextError> {
        validate_size(style.size_px)?;
        if codepoint.is_control() {
            return Ok(0.0);
        }
        if !self.has_glyph(id, codepoint) {
            return Ok(style.size_px);
        }
        self.glyph_advance(id, codepoint, style)
    }

    /// Checks that `font` and `style` can measure a text.
    ///
    /// The face is applied before a text is measured, so a face the engine
    /// does not know and a size the rasterizer cannot use are both reported
    /// by a measurement.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] when `font` is not registered and
    /// [`TextError::InvalidSize`] for a bad size.
    pub fn validate_text(&self, font: FontId, style: &TextStyle) -> Result<(), TextError> {
        validate_size(style.size_px)?;
        if self.registry.face(font).is_none() {
            return Err(TextError::UnknownFont(font.index()));
        }
        Ok(())
    }

    /// The measured width of `text`: the sum of every character's rounded
    /// advance.
    ///
    /// The width comes from the font's metrics, one character at a time.
    /// Nothing is shaped and nothing is rasterized: a width needs the
    /// advances, not the glyphs, so the run never enters the layout cache.
    ///
    /// A TJS string is UTF-16, so each code unit (not each Unicode scalar
    /// value) contributes an advance; a surrogate pair contributes two.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] when `font` is not registered and
    /// [`TextError::InvalidSize`] for a bad size.
    pub fn measure_text(
        &mut self,
        font: FontId,
        text: &str,
        style: &TextStyle,
    ) -> Result<f64, TextError> {
        self.validate_text(font, style)?;
        let mut width: i64 = 0;
        for unit in text.encode_utf16() {
            let ch = char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}');
            width = width.saturating_add(self.measure_code_unit(font, ch, style)?.round() as i64);
        }
        Ok(width as f64)
    }

    /// Registers the engine's default face: the first of `families` the host
    /// provides, or one of the host's own faces when none of them resolves.
    ///
    /// The default face is the oldest registered face, so it is the face a
    /// face name that resolves to nothing takes its metrics from. The host's
    /// role is resolved before any script face is registered, so the host's
    /// own default font is the default face; a registry that already holds a
    /// face keeps it.
    ///
    /// The families are a preference, not a requirement. A host whose fonts
    /// are named differently still has a default face: the engine registers
    /// one of the host's own faces rather than losing the faces the scan
    /// found.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::FontNotFound`] when the host provides neither one
    /// of the families nor any face at all, [`TextError::HostFontScan`] when
    /// the host's font directories could not be read, and propagates the
    /// registration errors of [`TextEngine::add_font`].
    fn install_default_face(&mut self, families: &[String]) -> Result<FontId, TextError> {
        if let Some(default) = self.default_face_id() {
            return Ok(default);
        }
        let mut failure: Option<TextError> = None;
        for family in families {
            match self.load_system_font(family) {
                Ok(id) => return Ok(id),
                // The host does not provide the family: the next one is tried.
                Err(TextError::FontNotFound { .. }) => continue,
                // The host's faces could not be read: the failure is kept and
                // the families that follow are still tried.
                Err(error) => {
                    failure = Some(error);
                    continue;
                }
            }
        }
        // The preferred families did not resolve: the host's own face is the
        // default face.
        match self.install_host_face() {
            Ok(Some(id)) => Ok(id),
            Ok(None) => Err(failure.unwrap_or(TextError::FontNotFound {
                family: families.join(", "),
            })),
            Err(error) => Err(failure.unwrap_or(error)),
        }
    }

    /// Registers one of the host's own faces.
    ///
    /// The host's preferred families are a preference; the host's own faces
    /// are the fallback. A host whose fonts are named differently than the
    /// families the engine asked for therefore still has a face to draw
    /// with.
    ///
    /// A face the rasterizer cannot load is passed over, so a host that
    /// carries one unusable face still gets a face from the next face it
    /// carries.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::HostFontScan`] when the host's font directories
    /// could not be read.
    pub fn install_host_face(&mut self) -> Result<Option<FontId>, TextError> {
        let scanned = self.system_database()?;
        let system = &scanned.database;
        for face in system.faces() {
            let Some((bytes, index)) =
                system.with_face_data(face.id, |data, index| (data.to_vec(), index))
            else {
                continue;
            };
            let Ok(face) = render::load_font(&self.render_system, &bytes, index) else {
                continue;
            };
            if let Ok(id) = self.register_face(&bytes, index, face) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// The host face that carries `codepoint`, if the host has one.
    ///
    /// The search walks the host's installed faces and stops at the first one
    /// that carries the character. A host whose faces cannot be read, and a
    /// face that cannot be loaded or registered, are recorded and the search
    /// yields no face: the resolution continues with the faces that are
    /// registered.
    ///
    /// The face the search found is memoized per character, so a repeated
    /// request for the character does not read the host's font files again.
    /// The memo is dropped with the database it describes.
    fn host_face_for(&mut self, codepoint: char) -> Option<FontId> {
        if let Some(cached) = self.host_glyph_faces.get(&codepoint) {
            return *cached;
        }
        let found = self.search_host_face(codepoint);
        self.host_glyph_faces.insert(codepoint, found);
        found
    }

    /// Registers the first host face that carries `codepoint`.
    ///
    /// The search stops at the first face that carries the character: a host
    /// with many faces does not read them all.
    ///
    /// A face the scan finds is not taken on its word: the face the
    /// rasterizer loaded must map the character too, and the face must
    /// register. A face that fails either test is passed over, so a host
    /// that carries one unusable face still gets a face from the next face
    /// that carries the character.
    ///
    /// A host whose faces cannot be read, and a face that cannot be loaded or
    /// registered, are recorded: the search yields no face and the
    /// resolution continues with the faces that are registered.
    fn search_host_face(&mut self, codepoint: char) -> Option<FontId> {
        let mut seen = 0usize;
        while let Some((bytes, index)) = self.next_face_with_glyph(codepoint, seen) {
            seen += 1;
            let face = match render::load_font(&self.render_system, &bytes, index) {
                Ok(face) => face,
                Err(error) => {
                    log::warn!("engine.text: the host's face cannot be loaded: {error}");
                    continue;
                }
            };
            if !render::has_glyph(&self.render_system, &face, codepoint) {
                continue;
            }
            match self.register_face(&bytes, index, face) {
                Ok(id) => return Some(id),
                Err(error) => {
                    log::warn!("engine.text: the host's face cannot be registered: {error}");
                }
            }
        }
        None
    }

    /// Reads the bytes and collection index of the installed system face that
    /// maps `codepoint` to a glyph, skipping the first `seen` faces that did.
    ///
    /// The scan reads one font file at a time and stops at the face the
    /// caller asked for, so a host with many faces does not read them all.
    ///
    /// A host whose faces cannot be read yields no face, and the failure is
    /// recorded: the caller continues with the faces that are registered.
    fn next_face_with_glyph(&mut self, codepoint: char, seen: usize) -> Option<(Vec<u8>, u32)> {
        // The rasterizer service is copied out of the engine so the scan does
        // not borrow the engine while the font database is borrowed.
        let render_system = self.render_system;
        let scanned = match self.system_database() {
            Ok(scanned) => scanned,
            Err(error) => {
                log::warn!("engine.text: the host's faces cannot be read: {error}");
                return None;
            }
        };
        let system = &scanned.database;
        let mut matched = 0usize;
        for face in system.faces() {
            let found = system
                .with_face_data(face.id, |data, index| {
                    render::font_data_has_glyph(&render_system, data, index, codepoint)
                        .then(|| (data.to_vec(), index))
                })
                .flatten();
            let Some(found) = found else { continue };
            if matched < seen {
                matched += 1;
                continue;
            }
            return Some(found);
        }
        None
    }

    /// Returns the L1 metrics of `id` at `size_px`.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] when `id` is not registered.
    pub fn font_metrics(&self, id: FontId, size_px: f32) -> Result<FontMetrics, TextError> {
        let face = self
            .registry
            .face(id)
            .ok_or(TextError::UnknownFont(id.index()))?;
        Ok(render::font_metrics(
            &self.render_system,
            &face.render,
            size_px,
        ))
    }

    /// Lays out `text` for face `font` using `cosmic-text` shaping, bidi and
    /// line breaking, and returns the positioned glyphs.
    ///
    /// `wrap_width` sets the layout width; `None` lays the text out on a
    /// single line. Bold/italic are applied later by the L1 rasterizer, so
    /// shaping always uses the registered face's normal weight so the shaped
    /// positions are stable.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] or [`TextError::InvalidSize`].
    pub fn layout(
        &mut self,
        font: FontId,
        text: &str,
        style: &TextStyle,
        wrap_width: Option<f32>,
    ) -> Result<TextLayout, TextError> {
        validate_size(style.size_px)?;

        let wrap = wrap_width.filter(|w| w.is_finite() && *w > 0.0);
        let size_bits = style.size_px.to_bits();
        let wrap_bits = wrap.map(f32::to_bits);
        let lookup = LayoutKeyRef {
            font,
            faces: self.registry.len(),
            text,
            size_bits,
            bold: style.bold,
            italic: style.italic,
            wrap_bits,
        };
        if let Some(cached) = self.layout_cache.get_equivalent(&lookup) {
            return Ok(cached.clone());
        }
        let key = LayoutKey {
            font,
            faces: self.registry.len(),
            text: text.to_owned(),
            size_bits,
            bold: style.bold,
            italic: style.italic,
            wrap_bits,
        };

        let mut layout = {
            // Split the borrow so `cosmic` can be borrowed mutably while the
            // registry (and the immutable `render_system`) stay borrowed.
            let Self {
                render_system,
                cosmic,
                registry,
                ..
            } = &mut *self;
            let face = registry
                .face(font)
                .ok_or(TextError::UnknownFont(font.index()))?;

            let metrics = render::font_metrics(render_system, &face.render, style.size_px);
            let measured = metrics.line_height();
            let line_height = if measured.is_finite() && measured > 0.0 {
                measured
            } else {
                style.size_px * 1.2
            };
            // A line's baseline sits at the face's ascent in whole pixels:
            // the ascender scaled to the pixel size and truncated, the way
            // the outline rasterizer computes it. The line box is not
            // vertically centred around the baseline: a glyph's ink top is
            // `baseline - bitmap_top`, so a centred or fractional baseline
            // moves every glyph off its row.
            let baseline = metrics.ascent.floor();

            let attributes = Attrs::new()
                .family(Family::Name(&face.family))
                .weight(cosmic_text::Weight::NORMAL)
                .style(cosmic_text::Style::Normal);

            let mut buffer = Buffer::new(cosmic, Metrics::new(style.size_px, line_height));
            buffer.set_size(wrap, None);
            buffer.set_text(text, &attributes, Shaping::Advanced, None);

            let mut glyphs = Vec::new();
            let mut max_line = 0usize;
            let mut line_width: f32 = 0.0;
            {
                let mut borrowed = buffer.borrow_with(cosmic);
                for run in borrowed.layout_runs() {
                    max_line = max_line.max(run.line_i);
                    line_width = line_width.max(run.line_w);
                    let baseline_y = run.line_top + baseline;
                    for glyph in run.glyphs {
                        let cluster = &run.text[glyph.start..glyph.end];
                        let codepoint = cluster.chars().next().unwrap_or('\u{FFFD}');
                        glyphs.push(LaidOutGlyph {
                            codepoint,
                            font,
                            line: run.line_i,
                            x: glyph.x + glyph.font_size * glyph.x_offset,
                            baseline_y,
                            advance: glyph.w,
                        });
                    }
                }
            }

            TextLayout {
                glyphs,
                width: line_width,
                height: (max_line + 1) as f32 * line_height,
                line_height,
            }
        };

        // The fallback is per character: a character the requested face does
        // not map is drawn by the face that does map it, so every glyph names
        // the face it is drawn with. A face the resolution cannot name is an
        // error the caller sees, never a silently dropped one.
        for glyph in &mut layout.glyphs {
            glyph.font = self.provider_for(font, glyph.codepoint)?;
        }

        self.layout_cache.insert(key, layout.clone());
        Ok(layout)
    }

    /// Returns the number of shaped layouts currently memoized.
    ///
    /// Used by tests and diagnostics; the value never affects rendering.
    pub fn cached_layouts(&self) -> usize {
        self.layout_cache.len()
    }

    /// Rasterizes one glyph of `font` for `style`, returning its 8-bit
    /// coverage and pen bearings.
    ///
    /// A character the face does not carry is drawn with the face's own
    /// default glyph, so a run continues where the face has nothing to draw.
    ///
    /// This is the CPU half of the text pipeline without the atlas: it exists
    /// for consumers that composite glyph coverage directly into a bitmap
    /// (the compat `Layer.drawString` path) instead of uploading a texture.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] or [`TextError::InvalidSize`] for an
    /// unregistered face or a bad size, and [`TextError::Glyph`] when the L1
    /// rasterizer rejects the glyph.
    pub fn rasterize_glyph(
        &self,
        font: FontId,
        codepoint: char,
        style: &TextStyle,
    ) -> Result<GlyphBitmap, TextError> {
        validate_size(style.size_px)?;
        let face = self
            .registry
            .face(font)
            .ok_or(TextError::UnknownFont(font.index()))?;
        if !render::has_glyph(&self.render_system, &face.render, codepoint) {
            return Ok(render::rasterize_default_glyph(
                &self.render_system,
                &face.render,
                codepoint,
                style.size_px,
                style.glyph_style(),
            )?);
        }
        Ok(render::rasterize_glyph(
            &self.render_system,
            &face.render,
            codepoint,
            style.size_px,
            style.glyph_style(),
        )?)
    }

    /// Returns the rasterizer's pen advance for one character.
    ///
    /// This is the per-character extent a pre-rendered-font width sums in for
    /// a character the `.tft` does not carry. The synthetic style does not
    /// change it: the bold widens the drawn coverage, not the measured
    /// extent.
    ///
    /// The advance is memoized per face, character, size and synthetic
    /// style, so a repeated measurement of the same character reuses the
    /// value the rasterizer returned instead of scaling the face again. The
    /// memoized value is the rasterizer's own result, so it is identical to
    /// the value a fresh measurement returns.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`] when `font` is not registered,
    /// [`TextError::InvalidSize`] for a bad size, and
    /// [`TextError::Glyph`] when the face does not map the character.
    pub fn glyph_advance(
        &mut self,
        font: FontId,
        codepoint: char,
        style: &TextStyle,
    ) -> Result<f32, TextError> {
        validate_size(style.size_px)?;
        let key = AdvanceKey {
            font,
            codepoint,
            size_bits: style.size_px.to_bits(),
            bold: style.bold,
            italic: style.italic,
        };
        if let Some(cached) = self.advance_cache.get(&key) {
            return Ok(*cached);
        }
        let face = self
            .registry
            .face(font)
            .ok_or(TextError::UnknownFont(font.index()))?;
        let advance = render::glyph_advance(
            &self.render_system,
            &face.render,
            codepoint,
            style.size_px,
            style.glyph_style(),
        )?;
        self.advance_cache.insert(key, advance);
        Ok(advance)
    }

    /// The number of memoized per-character advances.
    #[cfg(test)]
    fn cached_advances(&self) -> usize {
        self.advance_cache.len()
    }

    /// Returns the bounding rectangle of the rasterized `text` in the text's
    /// local coordinate space (origin at the pen start), or `None` when the
    /// run has no ink.
    ///
    /// This is the union of each shaped glyph's bitmap box, the quantity
    /// `Font.getGlyphDrawRect` reports.
    ///
    /// # Errors
    ///
    /// Propagates the layout and rasterization errors of
    /// [`TextEngine::layout`] / [`TextEngine::rasterize_glyph`].
    pub fn glyph_draw_rect(
        &mut self,
        font: FontId,
        text: &str,
        style: &TextStyle,
        wrap_width: Option<f32>,
    ) -> Result<Option<RectI>, TextError> {
        let layout = self.layout(font, text, style, wrap_width)?;
        let mut ink: Option<RectI> = None;
        for glyph in &layout.glyphs {
            let mask = self.rasterize_glyph(glyph.font, glyph.codepoint, style)?;
            if mask.is_empty() {
                continue;
            }
            let left = (glyph.x + mask.bearing_x).round() as i32;
            let top = (glyph.baseline_y - mask.bearing_y).round() as i32;
            let rect = (
                left,
                top,
                left.saturating_add(mask.width as i32),
                top.saturating_add(mask.height as i32),
            );
            ink = Some(match ink {
                None => rect,
                Some(previous) => union_rect(previous, rect),
            });
        }
        Ok(ink)
    }
}

impl Default for TextEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// Scans the host's font directories into the database the text service uses.
///
/// `fontdb`'s own scan knows the Windows, macOS and Unix font directories but
/// excludes Android, so `dirs` (the host's system-font directories, supplied
/// through [`TextEngine::set_system_font_dirs`]) is scanned in addition. The
/// resulting face count and directory count travel with the database, so the
/// report is printed where the faces are used and a missing font source is
/// visible in the log rather than only in a later failure.
fn scan_host_faces(dirs: &[PathBuf]) -> HostFontDatabase {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let directories = load_font_directories(&mut db, dirs);
    let faces = db.len();
    HostFontDatabase {
        database: db,
        faces,
        directories,
        thread: std::thread::current().id(),
    }
}

/// Scans the font files in every existing directory of `dirs` into `db` and
/// returns how many directories existed.
///
/// A directory that is not present is skipped: the platform list names
/// locations a device may not mount, and an absent directory is an absent
/// source rather than an error.
fn load_font_directories(db: &mut fontdb::Database, dirs: &[PathBuf]) -> usize {
    let mut directories = 0;
    for dir in dirs {
        if dir.is_dir() {
            db.load_fonts_dir(dir);
            directories += 1;
        }
    }
    directories
}

/// Finds the face whose family name equals `family` case-insensitively.
///
/// The exact-name CSS query runs first so the best weight/style match for the
/// family is chosen; the scan then covers case differences and the localized
/// family names the query's exact comparison misses.
fn find_family(db: &fontdb::Database, family: &str) -> Option<fontdb::ID> {
    let query = fontdb::Query {
        families: &[fontdb::Family::Name(family)],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    if let Some(id) = db.query(&query) {
        return Some(id);
    }
    let wanted = family.to_lowercase();
    db.faces().find_map(|face| {
        face.families
            .iter()
            .any(|(name, _)| name.to_lowercase() == wanted)
            .then_some(face.id)
    })
}

/// Cache key for one rasterized glyph in the atlas.
///
/// The atlas stores colour-independent straight-alpha coverage, so the text
/// colour is **not** part of the key: a colour change reuses the cached
/// coverage and applies the colour as a per-node tint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
    /// Registered face index.
    font: usize,
    /// Code point.
    codepoint: char,
    /// `size_px.to_bits()` (so the key stays `Eq`).
    size_bits: u32,
    /// Synthetic bold.
    bold: bool,
    /// Synthetic italic.
    italic: bool,
}

/// One glyph packed into the atlas.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct AtlasGlyph {
    /// Sub-rectangle of the atlas holding the glyph's RGBA pixels.
    pub region: PixelRegion,
    /// Horizontal bearing from the pen to the bitmap's left edge.
    pub bearing_x: f32,
    /// Vertical bearing from the baseline to the bitmap's top edge.
    pub bearing_y: f32,
    /// Shaped advance after the glyph, in pixels.
    pub advance: f32,
    /// Em size the glyph was rasterized at.
    pub size_px: f32,
}

impl AtlasGlyph {
    /// Returns `true` when the glyph has no ink (e.g. a space).
    pub const fn is_empty(&self) -> bool {
        self.region.width == 0 || self.region.height == 0
    }
}

/// A glyph atlas: an L2-owned RGBA texture plus its CPU mirror and cache.
///
/// Glyphs are packed left-to-right, top-to-bottom, one pixel apart to avoid
/// bilinear bleeding. Rasterizing a glyph writes its sub-rectangle into the CPU
/// mirror and records the region as pending; [`GlyphAtlas::flush`] uploads
/// every pending region as one [`render::upload_textures`] batch. The CPU
/// mirror is kept coherent with the GPU so the same pixels can be composited
/// for CPU readback and re-uploaded after a render-state recreation.
///
/// The entry map is bounded at [`MAX_TEXT_CACHE_ENTRIES`] and evicts the least
/// recently used glyph, the same bound and policy as [`TextCoverageCache`] and
/// the shaped-layout memo. Eviction drops the map entry only: the shelf packer
/// never reclaims the cell, so [`GlyphAtlas::clear`] is the way to reset the
/// pixel space between frames.
#[non_exhaustive]
pub struct GlyphAtlas {
    /// Atlas texture handle passed to the quad pipeline.
    texture: Texture,
    /// Atlas width in pixels.
    width: u32,
    /// Atlas height in pixels.
    height: u32,
    /// CPU mirror, `width * height * 4` straight-alpha RGBA bytes.
    pixels: Vec<u8>,
    /// Next free x in the current shelf.
    cursor_x: u32,
    /// Current shelf top.
    cursor_y: u32,
    /// Tallest glyph in the current shelf.
    row_height: u32,
    /// Rasterized glyphs, keyed by face/codepoint/size/style and evicted least
    /// recently used at the cache limit.
    entries: LruCache<GlyphKey, AtlasGlyph>,
    /// Regions written to the CPU mirror but not yet copied to the GPU.
    pending: Vec<PendingGlyphUpload>,
}

/// One rasterized glyph region waiting for its GPU copy.
struct PendingGlyphUpload {
    /// Sub-rectangle of the atlas holding the pixels.
    region: PixelRegion,
    /// Tightly packed straight-alpha RGBA pixels for `region`.
    pixels: Vec<u8>,
}

impl GlyphAtlas {
    /// Creates a square `size × size` RGBA atlas texture.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::Render`] when the backend rejects the descriptor.
    pub fn new(pipeline: &RenderPipeline, size: u32) -> Result<Self, TextError> {
        let size = size.max(1);
        let texture = render::create_texture(
            pipeline,
            TextureDesc::new(size, size).with_format(TextureFormat::Rgba8Srgb),
        )?;
        let len = (size as usize) * (size as usize) * 4;
        Ok(Self {
            texture,
            width: size,
            height: size,
            pixels: vec![0; len],
            cursor_x: 0,
            cursor_y: 0,
            row_height: 0,
            entries: LruCache::new(MAX_TEXT_CACHE_ENTRIES),
            pending: Vec::new(),
        })
    }

    /// Drops every cached glyph and resets the shelf packer, zeroing the CPU
    /// mirror.
    ///
    /// A glyph handle returned before the call is no longer valid. Pixel space
    /// is only reclaimed here because the shelf packer never reuses an
    /// individual cell; the owner calls this between frames once the frame's
    /// projected glyphs have been consumed.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.pixels.fill(0);
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.row_height = 0;
        self.pending.clear();
    }

    /// Returns the atlas texture handle.
    pub fn texture(&self) -> &Texture {
        &self.texture
    }

    /// Returns the atlas dimensions in pixels.
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Returns the CPU mirror, `width * height * 4` straight-alpha RGBA bytes.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Returns the number of cached glyphs.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no glyph has been cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of rasterized regions waiting for
    /// [`GlyphAtlas::flush`].
    ///
    /// This is a diagnostic: a caller can check that a run of text queued its
    /// glyphs for one batch instead of uploading each glyph separately.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Rasterizes `codepoint` (if needed) and packs it into the atlas.
    ///
    /// The glyph is cached by face, code point, size and style (never colour),
    /// so a repeated request does not re-rasterize or re-upload and a colour
    /// change reuses the cached coverage. The new region is written to the CPU
    /// mirror and queued for [`GlyphAtlas::flush`]; it is not copied to the GPU
    /// until that flush.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::UnknownFont`], [`TextError::Glyph`] or
    /// [`TextError::AtlasFull`].
    pub fn glyph(
        &mut self,
        engine: &TextEngine,
        font: FontId,
        codepoint: char,
        style: &TextStyle,
    ) -> Result<AtlasGlyph, TextError> {
        validate_size(style.size_px)?;
        let key = GlyphKey {
            font: font.index(),
            codepoint,
            size_bits: style.size_px.to_bits(),
            bold: style.bold,
            italic: style.italic,
        };
        if let Some(entry) = self.entries.get(&key) {
            return Ok(*entry);
        }

        let face = engine
            .registry
            .face(font)
            .ok_or(TextError::UnknownFont(font.index()))?;
        let bitmap = render::rasterize_glyph(
            &engine.render_system,
            &face.render,
            codepoint,
            style.size_px,
            style.glyph_style(),
        )?;

        let entry = if bitmap.is_empty() {
            AtlasGlyph {
                region: PixelRegion::ZERO,
                bearing_x: bitmap.bearing_x,
                bearing_y: bitmap.bearing_y,
                advance: bitmap.advance,
                size_px: style.size_px,
            }
        } else {
            let (x, y) =
                self.allocate(bitmap.width, bitmap.height)
                    .ok_or(TextError::AtlasFull {
                        width: self.width,
                        height: self.height,
                    })?;
            let rgba = coverage_rgba(&bitmap);
            self.blit(x, y, bitmap.width, bitmap.height, &rgba);
            let region = PixelRegion::new(x, y, bitmap.width, bitmap.height);
            self.pending.push(PendingGlyphUpload {
                region,
                pixels: rgba,
            });
            AtlasGlyph {
                region,
                bearing_x: bitmap.bearing_x,
                bearing_y: bitmap.bearing_y,
                advance: bitmap.advance,
                size_px: style.size_px,
            }
        };

        self.entries.insert(key, entry);
        Ok(entry)
    }

    /// Copies every region rasterized since the last flush to the atlas texture
    /// as one [`render::upload_textures`] batch.
    ///
    /// On success the pending list is cleared; on failure it is kept so the
    /// caller can retry. [`GlyphAtlas::glyph`] updates the CPU mirror
    /// regardless, so CPU readback stays coherent whether or not the GPU copy
    /// has happened.
    ///
    /// # Errors
    ///
    /// Returns [`TextError::Render`] when the backend rejects the batch.
    pub fn flush(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
    ) -> Result<(), TextError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let uploads: Vec<render::TextureUpload<'_>> = self
            .pending
            .iter()
            .map(|pending| render::TextureUpload {
                texture: &self.texture,
                region: pending.region,
                pixels: &pending.pixels,
            })
            .collect();
        render::upload_textures(pipeline, state, &uploads)?;
        drop(uploads);
        self.pending.clear();
        Ok(())
    }

    /// Rasterizes every glyph of `layout` and returns them positioned for
    /// projection or CPU composition.
    ///
    /// Every new glyph in the layout is uploaded by a single
    /// [`GlyphAtlas::flush`] at the end, so a line of N new glyphs costs one
    /// GPU batch rather than N.
    ///
    /// # Errors
    ///
    /// Propagates the same errors as [`GlyphAtlas::glyph`] and
    /// [`GlyphAtlas::flush`].
    pub fn rasterize_layout(
        &mut self,
        pipeline: &RenderPipeline,
        state: &mut RenderState,
        engine: &TextEngine,
        layout: &TextLayout,
        style: &TextStyle,
        opacity: f32,
    ) -> Result<Vec<PositionedGlyph>, TextError> {
        let mut positioned = Vec::with_capacity(layout.glyphs.len());
        for glyph in &layout.glyphs {
            let entry = self.glyph(engine, glyph.font, glyph.codepoint, style)?;
            positioned.push(PositionedGlyph {
                glyph: entry,
                x: glyph.x,
                baseline_y: glyph.baseline_y,
                opacity,
                color: style.color,
            });
        }
        self.flush(pipeline, state)?;
        Ok(positioned)
    }

    /// Finds a free `width × height` cell, advancing a shelf packer.
    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width == 0 || height == 0 || width > self.width || height > self.height {
            return None;
        }
        if self.cursor_x.saturating_add(width) > self.width {
            self.cursor_x = 0;
            self.cursor_y = self
                .cursor_y
                .saturating_add(self.row_height)
                .saturating_add(1);
            self.row_height = 0;
        }
        if self.cursor_y.saturating_add(height) > self.height {
            return None;
        }
        let position = (self.cursor_x, self.cursor_y);
        self.cursor_x = self.cursor_x.saturating_add(width).saturating_add(1);
        self.row_height = self.row_height.max(height);
        Some(position)
    }

    /// Copies a tightly packed RGBA rectangle into the CPU mirror.
    fn blit(&mut self, x: u32, y: u32, width: u32, height: u32, rgba: &[u8]) {
        if width == 0 || height == 0 {
            return;
        }
        let stride = self.width as usize * 4;
        let row = width as usize * 4;
        let start = y as usize * stride + x as usize * 4;
        for (r, src) in rgba.chunks_exact(row).take(height as usize).enumerate() {
            let destination = start + r * stride;
            if let Some(dst) = self.pixels.get_mut(destination..destination + row) {
                dst.copy_from_slice(src);
            }
        }
    }
}

/// A glyph resolved against an atlas and placed at a pen position.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct PositionedGlyph {
    /// Atlas entry for the glyph.
    pub glyph: AtlasGlyph,
    /// Pen x offset in the target coordinate space.
    pub x: f32,
    /// Baseline y offset in the target coordinate space (y grows down).
    pub baseline_y: f32,
    /// Composed opacity in `[0, 1]`.
    pub opacity: f32,
    /// Straight-alpha text colour applied as a tint to the coverage.
    pub color: [u8; 4],
}

impl PositionedGlyph {
    /// Create a positioned glyph at `(x, baseline_y)` with the given tint and
    /// opacity.
    pub fn new(glyph: AtlasGlyph, x: f32, baseline_y: f32, opacity: f32, color: [u8; 4]) -> Self {
        Self {
            glyph,
            x,
            baseline_y,
            opacity,
            color,
        }
    }

    /// Returns the destination rectangle for the glyph's bitmap, or `None`
    /// for a zero-size glyph.
    pub fn destination(&self) -> Option<RectF> {
        if self.glyph.is_empty() {
            return None;
        }
        Some(RectF::new(
            self.x + self.glyph.bearing_x,
            self.baseline_y - self.glyph.bearing_y,
            self.glyph.region.width as f32,
            self.glyph.region.height as f32,
        ))
    }
}

/// Projects positioned glyphs into `scene` as textured quads under `parent`.
///
/// Each glyph becomes a [`RenderContent::Texture`] node that samples its cell
/// of the shared [`GlyphAtlas`] texture and is drawn by the existing quad
/// pipeline. Sibling `z` order follows the glyph order, so overlapping glyphs
/// (e.g. combining marks) composite deterministically. Returns the new node
/// ids.
pub fn project_text(
    scene: &mut RenderScene,
    parent: RenderNodeId,
    atlas: &GlyphAtlas,
    glyphs: &[PositionedGlyph],
    start_z: i32,
) -> Vec<RenderNodeId> {
    let mut ids = Vec::with_capacity(glyphs.len());
    let mut z = start_z;
    for positioned in glyphs {
        let Some(dst) = positioned.destination() else {
            continue;
        };
        let node = RenderNode {
            parent: Some(parent),
            content: RenderContent::Texture(atlas.texture.clone()),
            dst,
            src: positioned.glyph.region,
            opacity: clamp01(positioned.opacity),
            color: rgba_tint(positioned.color),
            z,
            ..RenderNode::default()
        };
        ids.push(scene.push(node));
        z = z.saturating_add(1);
    }
    if let Some(parent_node) = scene.node_mut(parent) {
        parent_node.children.extend_from_slice(&ids);
    }
    ids
}

/// Composites positioned glyphs into a fresh `width × height` RGBA buffer.
///
/// This is the buffer-based companion of [`project_text`]: it reads the same
/// [`GlyphAtlas`] coverage, tints it with each glyph's colour and applies
/// straight-alpha source-over with the glyph's opacity. It is not the
/// production text path — the emulator composites coverage straight into the
/// layer bitmap with [`compose_text_into`] — but it is the model for a
/// test that compares the projected atlas pixels with a CPU composite. The
/// returned buffer starts fully transparent.
pub fn compose_text_cpu(
    atlas: &GlyphAtlas,
    glyphs: &[PositionedGlyph],
    width: u32,
    height: u32,
) -> Vec<u8> {
    let mut out = vec![0u8; width as usize * height as usize * 4];
    if width == 0 || height == 0 {
        return out;
    }
    let (atlas_w, atlas_h) = (atlas.width as usize, atlas.height as usize);
    let out_w = width as usize;
    let out_h = height as usize;
    for positioned in glyphs {
        let region = positioned.glyph.region;
        if region.is_empty() {
            continue;
        }
        let dest_x = (positioned.x + positioned.glyph.bearing_x).round() as i64;
        let dest_y = (positioned.baseline_y - positioned.glyph.bearing_y).round() as i64;
        let opacity = clamp01(positioned.opacity);
        if opacity <= 0.0 || positioned.color[3] == 0 {
            continue;
        }
        let row_start = (0i64.max(-dest_y)).min(region.height as i64);
        let row_end = ((out_h as i64 - dest_y).min(region.height as i64))
            .min(atlas_h as i64 - region.y as i64)
            .max(row_start);
        let col_start = (0i64.max(-dest_x)).min(region.width as i64);
        let col_end = ((out_w as i64 - dest_x).min(region.width as i64))
            .min(atlas_w as i64 - region.x as i64)
            .max(col_start);
        if row_start >= row_end || col_start >= col_end {
            continue;
        }
        let color_f32 = [
            ALPHA_FRACTION[positioned.color[0] as usize],
            ALPHA_FRACTION[positioned.color[1] as usize],
            ALPHA_FRACTION[positioned.color[2] as usize],
        ];
        let cols = (col_end - col_start) as usize;
        for row in row_start..row_end {
            let sy = (region.y as i64 + row) as usize;
            let sx = (region.x as i64 + col_start) as usize;
            let dy = (dest_y + row) as usize;
            let dx = (dest_x + col_start) as usize;
            let src_slice = &atlas.pixels[(sy * atlas_w + sx) * 4..][..cols * 4];
            let dst_slice = &mut out[(dy * out_w + dx) * 4..][..cols * 4];
            for (src_px, dst_px) in src_slice
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_slice.as_chunks_mut::<4>().0.iter_mut())
            {
                if src_px[3] != 0 {
                    blend_tinted_coverage_fast(
                        dst_px,
                        src_px[3],
                        positioned.color,
                        color_f32,
                        opacity,
                    );
                }
            }
        }
    }
    out
}

/// Cache key for one rasterized character mask in [`TextCoverageCache`].
///
/// The key covers the face, the character, the size, the synthetic style,
/// antialiasing and the blur parameters. The sharp character and its blurred
/// shadow are separate entries distinguished by `blur`. Rotation is absent
/// because the rasterizer produces an unrotated bitmap and the draw only
/// offsets it; colour is absent because it is a draw argument, not cached
/// data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CoverageKey {
    /// Registered face index.
    font: usize,
    /// Code point.
    codepoint: char,
    /// `size_px.to_bits()` (so the key stays `Eq`).
    size_bits: u32,
    /// Synthetic bold.
    bold: bool,
    /// Synthetic italic.
    italic: bool,
    /// Coverage antialiasing.
    antialias: bool,
    /// `None` for the sharp character; `Some((blur_level, blur_width))` for
    /// the blurred shadow (the `Blured` variant plus its blur parameters).
    blur: Option<(u8, i32)>,
}

impl CoverageKey {
    /// The key of the sharp, unblurred character.
    fn sharp(font: FontId, codepoint: char, style: &TextStyle, antialias: bool) -> Self {
        Self {
            font: font.index(),
            codepoint,
            size_bits: style.size_px.to_bits(),
            bold: style.bold,
            italic: style.italic,
            antialias,
            blur: None,
        }
    }

    /// The key of the blurred shadow of the same character.
    fn blurred(
        font: FontId,
        codepoint: char,
        style: &TextStyle,
        antialias: bool,
        blur_level: u8,
        blur_width: i32,
    ) -> Self {
        Self {
            blur: Some((blur_level, blur_width)),
            ..Self::sharp(font, codepoint, style, antialias)
        }
    }
}

/// A fixed-capacity least-recently-used map.
///
/// A hit moves to the front of the recency order; an insert at the limit
/// evicts the entry at the back.
struct LruCache<K, V> {
    /// Live and reusable slots; a live key owns exactly one slot.
    slots: Vec<Slot<K, V>>,
    /// Indices of evicted slots available for reuse.
    free: Vec<usize>,
    /// Live key → slot index.
    index: Map<K, usize>,
    /// Most-recently-used slot.
    head: Option<usize>,
    /// Least-recently-used slot, the next eviction victim.
    tail: Option<usize>,
    /// Maximum number of live entries; must be positive.
    capacity: usize,
}

/// One slot of an [`LruCache`] recency list.
struct Slot<K, V> {
    /// Key while the slot is live.
    key: Option<K>,
    /// Value while the slot is live.
    value: Option<V>,
    /// More-recently-used neighbour.
    prev: Option<usize>,
    /// Less-recently-used neighbour.
    next: Option<usize>,
}

impl<K, V> Slot<K, V> {
    /// An unoccupied slot.
    fn empty() -> Self {
        Self {
            key: None,
            value: None,
            prev: None,
            next: None,
        }
    }
}

impl<K: Eq + std::hash::Hash + Clone, V> LruCache<K, V> {
    /// Creates an empty cache holding at most `capacity` entries.
    fn new(capacity: usize) -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            index: map(),
            head: None,
            tail: None,
            capacity,
        }
    }

    /// The number of live entries.
    fn len(&self) -> usize {
        self.index.len()
    }

    /// Returns `true` when the cache holds no entry.
    fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Drops every entry.
    fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
        self.index.clear();
        self.head = None;
        self.tail = None;
    }

    /// Returns the value for `key`, marking it the most recently used.
    fn get(&mut self, key: &K) -> Option<&V> {
        let slot = *self.index.get(key)?;
        if self.head != Some(slot) {
            self.unlink(slot);
            self.link_front(slot);
        }
        self.slots[slot].value.as_ref()
    }

    /// Returns the value for a borrowed `key`, marking it the most recently
    /// used.
    fn get_equivalent<Q>(&mut self, key: &Q) -> Option<&V>
    where
        Q: std::hash::Hash + hashbrown::Equivalent<K> + ?Sized,
    {
        let slot = *self.index.get(key)?;
        if self.head != Some(slot) {
            self.unlink(slot);
            self.link_front(slot);
        }
        self.slots[slot].value.as_ref()
    }

    /// Inserts `value` under `key`, marking it the most recently used and
    /// evicting the least recently used entry when the cache is full.
    fn insert(&mut self, key: K, value: V) {
        if let Some(&slot) = self.index.get(&key) {
            self.slots[slot].value = Some(value);
            if self.head != Some(slot) {
                self.unlink(slot);
                self.link_front(slot);
            }
            return;
        }
        if self.index.len() >= self.capacity {
            self.evict_lru();
        }
        let slot = match self.free.pop() {
            Some(slot) => slot,
            None => {
                self.slots.push(Slot::empty());
                self.slots.len() - 1
            }
        };
        self.slots[slot].key = Some(key.clone());
        self.slots[slot].value = Some(value);
        self.slots[slot].prev = None;
        self.slots[slot].next = None;
        self.index.insert(key, slot);
        self.link_front(slot);
    }

    /// Removes the entry for `key`, dropping its value, and reports whether
    /// an entry was present.
    fn remove(&mut self, key: &K) -> bool {
        let Some(&slot) = self.index.get(key) else {
            return false;
        };
        self.slots[slot].value = None;
        self.slots[slot].key = None;
        self.index.remove(key);
        self.unlink(slot);
        self.free.push(slot);
        true
    }

    /// Removes the least recently used entry, if any.
    fn evict_lru(&mut self) {
        let Some(slot) = self.tail else {
            return;
        };
        self.unlink(slot);
        if let Some(key) = self.slots[slot].key.take() {
            self.index.remove(&key);
        }
        self.slots[slot].value = None;
        self.free.push(slot);
    }

    /// Detaches `slot` from the recency list.
    fn unlink(&mut self, slot: usize) {
        let (prev, next) = {
            let entry = &self.slots[slot];
            (entry.prev, entry.next)
        };
        match prev {
            Some(prev) => self.slots[prev].next = next,
            None => self.head = next,
        }
        match next {
            Some(next) => self.slots[next].prev = prev,
            None => self.tail = prev,
        }
        self.slots[slot].prev = None;
        self.slots[slot].next = None;
    }

    /// Inserts `slot` at the front of the recency list.
    fn link_front(&mut self, slot: usize) {
        let head = self.head;
        self.slots[slot].prev = None;
        self.slots[slot].next = head;
        if let Some(head) = head {
            self.slots[head].prev = Some(slot);
        }
        self.head = Some(slot);
        if self.tail.is_none() {
            self.tail = Some(slot);
        }
    }
}

/// L2-owned cache of rasterized character masks and their blurred shadows.
///
/// A character is looked up by [`CoverageKey`] and, on a miss, rasterized and
/// (when the font is blurred) its shadow derived from that coverage before
/// inserting, so both the sharp character and its shadow are reused by a
/// later draw. Eviction is least-recently-used. The type is explicit
/// caller-owned state; there is no global cache.
pub struct TextCoverageCache {
    /// Cached masks, evicted least-recently-used at the cache limit.
    entries: LruCache<CoverageKey, CoverageMask>,
    /// Number of masks produced by rasterization; a diagnostic for tests.
    rasterizations: u64,
}

impl TextCoverageCache {
    /// Creates an empty cache.
    pub fn new() -> Self {
        Self {
            entries: LruCache::new(MAX_TEXT_CACHE_ENTRIES),
            rasterizations: 0,
        }
    }

    /// The number of cached masks.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the cache holds no mask.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of glyphs rasterized through this cache.
    ///
    /// Used by tests and diagnostics; the value never affects rendering.
    pub fn rasterizations(&self) -> u64 {
        self.rasterizations
    }

    /// Drops every cached mask.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Looks `key` up, marking it the most recently used.
    fn get(&mut self, key: &CoverageKey) -> Option<&CoverageMask> {
        self.entries.get(key)
    }

    /// Inserts `mask` under `key`, evicting the least recently used entry at
    /// the cache limit.
    fn insert(&mut self, key: CoverageKey, mask: CoverageMask) {
        self.entries.insert(key, mask);
    }
}

impl Default for TextCoverageCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Places a pen-relative (cached) mask at `glyph`'s pen position.
///
/// The cached mask stores only the glyph's bearings, so the same coverage is
/// reused at any pen position; this adds the layout's `x`/`baseline_y`. The
/// coverage buffer is shared, not copied.
fn position_mask(mask: &CoverageMask, glyph: &LaidOutGlyph) -> CoverageMask {
    CoverageMask {
        x: glyph.x + mask.x,
        y: glyph.baseline_y + mask.y,
        width: mask.width,
        height: mask.height,
        coverage: Arc::clone(&mask.coverage),
    }
}

/// Rasterizes one glyph into a cached pen-relative sharp mask, rasterizing it
/// only on a miss.
///
/// `None` means the glyph has no ink (a space or a mapped glyph without an
/// outline); the empty result is cached so a repeated draw does not rasterize
/// it again.
fn sharp_coverage(
    cache: &mut TextCoverageCache,
    engine: &TextEngine,
    glyph: &LaidOutGlyph,
    style: &TextStyle,
    antialias: bool,
) -> Result<Option<CoverageMask>, TextError> {
    let key = CoverageKey::sharp(glyph.font, glyph.codepoint, style, antialias);
    if let Some(cached) = cache.get(&key) {
        if cached.is_empty() {
            return Ok(None);
        }
        return Ok(Some(cached.clone()));
    }
    let bitmap = engine.rasterize_glyph(glyph.font, glyph.codepoint, style)?;
    cache.rasterizations += 1;
    if bitmap.is_empty() || !bitmap.is_consistent() {
        cache.insert(key, CoverageMask::new(0.0, 0.0, 0, 0, Vec::new())?);
        return Ok(None);
    }
    let mut coverage = bitmap.coverage;
    if !antialias {
        for value in &mut coverage {
            *value = if *value >= 128 { 255 } else { 0 };
        }
    }
    // The mask is relative to the pen, not the layout, so it is reusable at
    // any position.
    let mask = CoverageMask::new(
        bitmap.bearing_x,
        -bitmap.bearing_y,
        bitmap.width,
        bitmap.height,
        coverage,
    )?;
    cache.insert(key, mask.clone());
    Ok(Some(mask))
}

/// Rasterizes every glyph of `layout` into its own 8-bit coverage mask,
/// positioned in the text's local coordinate space, reusing `cache`.
///
/// Each glyph keeps its own mask (rather than one mask for the whole run) so
/// a caller can blur or transform one character without bleeding into its
/// neighbours.
///
/// When `antialias` is false the glyph coverage is thresholded to fully
/// transparent or fully opaque, matching the aliased coverage the CPU
/// compositor blends.
///
/// # Errors
///
/// Propagates [`TextEngine::rasterize_glyph`]'s errors.
pub fn rasterize_text_coverage(
    cache: &mut TextCoverageCache,
    engine: &TextEngine,
    layout: &TextLayout,
    style: &TextStyle,
    antialias: bool,
) -> Result<Vec<CoverageMask>, TextError> {
    let mut masks = Vec::with_capacity(layout.glyphs.len());
    for glyph in &layout.glyphs {
        let key = CoverageKey::sharp(glyph.font, glyph.codepoint, style, antialias);
        if let Some(cached) = cache.get(&key) {
            if !cached.is_empty() {
                masks.push(position_mask(cached, glyph));
            }
            continue;
        }
        if let Some(mask) = sharp_coverage(cache, engine, glyph, style, antialias)? {
            masks.push(position_mask(&mask, glyph));
        }
    }
    // A run whose non-whitespace characters all rasterize to no ink means the
    // resolved face cannot render them; report a typed error instead of
    // compositing nothing.
    if masks.is_empty()
        && let Some(glyph) = layout
            .glyphs
            .iter()
            .find(|glyph| requires_ink(glyph.codepoint))
    {
        return Err(TextError::Glyph(api::error::GlyphError::MissingGlyph {
            codepoint: glyph.codepoint as u32,
        }));
    }
    Ok(masks)
}

/// Blurs every glyph of `layout` with the character-blur kernel, returning the
/// cached shadow masks positioned in the text's local coordinate space.
///
/// The blurred mask is derived from the cached sharp coverage, so a shadow
/// never rasterizes a glyph a second time.
///
/// # Errors
///
/// Propagates [`rasterize_text_coverage`]'s errors and
/// [`TextError::MaskTooLarge`].
pub fn blurred_text_coverage(
    cache: &mut TextCoverageCache,
    engine: &TextEngine,
    layout: &TextLayout,
    style: &TextStyle,
    antialias: bool,
    blur_level: u8,
    blur_width: i32,
) -> Result<Vec<CoverageMask>, TextError> {
    let mut masks = Vec::with_capacity(layout.glyphs.len());
    for glyph in &layout.glyphs {
        let key = CoverageKey::blurred(
            glyph.font,
            glyph.codepoint,
            style,
            antialias,
            blur_level,
            blur_width,
        );
        if let Some(cached) = cache.get(&key) {
            masks.push(position_mask(cached, glyph));
            continue;
        }
        let Some(sharp) = sharp_coverage(cache, engine, glyph, style, antialias)? else {
            continue;
        };
        let blurred = blur_coverage(&sharp, blur_level, blur_width)?;
        cache.insert(key, blurred.clone());
        masks.push(position_mask(&blurred, glyph));
    }
    Ok(masks)
}

/// The drawable form one layout takes under the selected glyph backend.
///
/// The two forms are deliberately different values: the `cpu` form carries
/// per-character coverage the caller composites into a bitmap, and the `gpu`
/// form carries pen-positioned atlas glyphs the caller projects into a
/// [`RenderScene`]. Both are built from the same [`TextLayout`], so the glyph
/// positions, advances and metrics agree; only the rasterization and draw path
/// differ.
#[derive(Clone, Debug, PartialEq)]
pub enum RasterizedRun {
    /// Coverage masks in text-local space, for [`compose_text_into`].
    Coverage(Vec<CoverageMask>),
    /// Pen-positioned glyphs backed by the caller's [`GlyphAtlas`], for
    /// [`project_text`] or [`compose_text_cpu`].
    Atlas(Vec<PositionedGlyph>),
}

/// The services and caches one [`rasterize_run`] pass draws from.
pub struct TextRasterServices<'a> {
    /// Coverage cache the CPU backend reuses.
    pub cache: &'a mut TextCoverageCache,
    /// Glyph atlas the GPU backend fills.
    pub atlas: &'a mut GlyphAtlas,
    /// Render pipeline that uploads the atlas texture.
    pub pipeline: &'a RenderPipeline,
    /// Render state the atlas upload updates.
    pub state: &'a mut RenderState,
    /// Shaping engine the glyphs are rasterized from.
    pub engine: &'a TextEngine,
}

/// Rasterizes `layout` through the selected glyph `backend`.
///
/// `Cpu` returns the coverage masks [`compose_text_into`] composites into a
/// bitmap, reusing [`TextRasterServices::cache`]. `Gpu` fills
/// [`TextRasterServices::atlas`] and returns pen-positioned glyphs for
/// [`project_text`]; it needs a live [`TextRasterServices::pipeline`] to
/// upload the atlas texture.
///
/// The shaped [`TextLayout`] is the single source of glyph positions and
/// advances, so choosing `Gpu` changes only which raster coverage the draw
/// consumes, never a script-observable metric. The one visual difference is
/// antialiasing: `Cpu` thresholds the coverage to on/off when `antialias` is
/// false, while the atlas cache keys coverage without it, so `Gpu` always
/// rasterizes antialiased coverage (the readback bitmap the `Cpu` composite
/// produces is unaffected).
///
/// # Errors
///
/// Propagates [`rasterize_text_coverage`] / [`GlyphAtlas::rasterize_layout`]'s
/// errors.
pub fn rasterize_run(
    backend: GlyphBackend,
    services: TextRasterServices<'_>,
    layout: &TextLayout,
    style: &TextStyle,
    antialias: bool,
    opacity: f32,
) -> Result<RasterizedRun, TextError> {
    let TextRasterServices {
        cache,
        atlas,
        pipeline,
        state,
        engine,
    } = services;
    match backend {
        GlyphBackend::Cpu => Ok(RasterizedRun::Coverage(rasterize_text_coverage(
            cache, engine, layout, style, antialias,
        )?)),
        GlyphBackend::Gpu => Ok(RasterizedRun::Atlas(
            atlas.rasterize_layout(pipeline, state, engine, layout, style, opacity)?,
        )),
    }
}

/// Whether a codepoint is expected to leave ink.
///
/// Whitespace and control characters legitimately rasterize to nothing; any
/// other character with no coverage means the resolved face cannot render it.
fn requires_ink(codepoint: char) -> bool {
    !codepoint.is_whitespace() && !codepoint.is_control()
}

/// Blurs a positioned 8-bit coverage mask with the character-blur
/// kernel.
///
/// `blur_width == 0` keeps the mask's size and scales every byte by
/// `blur_level / 256`; `blur_level == 255 && blur_width == 0` is the sharp
/// no-op. A nonzero width expands the mask by `abs(blur_width)` transparent
/// pixels on every side and convolves the source with the cone kernel.
///
/// # Errors
///
/// Returns [`TextError::MaskTooLarge`] when the expanded mask cannot be
/// allocated.
pub fn blur_coverage(
    mask: &CoverageMask,
    blur_level: u8,
    blur_width: i32,
) -> Result<CoverageMask, TextError> {
    if blur_level == 255 && blur_width == 0 {
        return Ok(mask.clone());
    }
    if blur_width == 0 {
        let coverage = mask
            .coverage
            .iter()
            .map(|&src| mul_coverage(src, blur_level))
            .collect();
        return CoverageMask::new(mask.x, mask.y, mask.width, mask.height, coverage);
    }

    let bw = blur_width.unsigned_abs();
    let pad = bw
        .checked_mul(2)
        .ok_or(TextError::MaskTooLarge { blur_width })?;
    let width = mask
        .width
        .checked_add(pad)
        .ok_or(TextError::MaskTooLarge { blur_width })?;
    let height = mask
        .height
        .checked_add(pad)
        .ok_or(TextError::MaskTooLarge { blur_width })?;
    let len = (width as usize)
        .checked_mul(height as usize)
        .ok_or(TextError::MaskTooLarge { blur_width })?;
    let mut dest = Vec::new();
    dest.try_reserve_exact(len)
        .map_err(|_| TextError::MaskTooLarge { blur_width })?;
    dest.resize(len, 0);

    // The integer cone radius and normalisation.
    let bw_i = i64::from(bw);
    let mut lvsum_total: i64 = 0;
    for oy in -bw_i..=bw_i {
        for ox in -bw_i..=bw_i {
            let distance = i64::from(fast_int_hypot(ox as i32, oy as i32));
            if distance <= bw_i {
                lvsum_total += bw_i - distance + 1;
            }
        }
    }
    let lvsum = if lvsum_total != 0 {
        (1i64 << 18) / lvsum_total
    } else {
        1i64 << 18
    };

    let source_width = mask.width as usize;
    let source_height = mask.height as usize;
    let dest_width = width as usize;
    let bw_usize = bw as usize;
    if source_width > 0 && source_height > 0 && mask.coverage.len() >= source_width * source_height
    {
        for oy in -bw_i..=bw_i {
            let row_offset = (bw_i + oy) as usize;
            for ox in -bw_i..=bw_i {
                let distance = i64::from(fast_int_hypot(ox as i32, oy as i32));
                if distance > bw_i {
                    continue;
                }
                let weight = ((bw_i - distance + 1) * lvsum * i64::from(blur_level)) >> 8;
                if weight <= 0 {
                    continue;
                }
                let column_offset = (bw_i + ox) as usize;
                let weight_u32 = weight as u32;
                let _ = bw_usize;
                for sy in 0..source_height {
                    let source_row = &mask.coverage[sy * source_width..][..source_width];
                    let destination_row =
                        &mut dest[(sy + row_offset) * dest_width + column_offset..][..source_width];
                    for (dst, &coverage) in destination_row.iter_mut().zip(source_row.iter()) {
                        let add = ((u32::from(coverage) * weight_u32) >> 18).min(255) as u8;
                        let dst_byte: &mut u8 = dst;
                        *dst_byte = dst_byte.saturating_add(add);
                    }
                }
            }
        }
    }

    CoverageMask::new(
        mask.x - blur_width as f32,
        mask.y - blur_width as f32,
        width,
        height,
        dest,
    )
}

/// Scales one coverage byte by `level / 256`, saturating at `255`.
fn mul_coverage(src: u8, level: u8) -> u8 {
    ((u32::from(src) * u32::from(level)) >> 8).min(255) as u8
}

/// The integer hypotenuse approximation, reproduced bit for bit.
fn fast_int_hypot(lx: i32, ly: i32) -> u32 {
    let lx = lx.unsigned_abs();
    let ly = ly.unsigned_abs();
    let (len1, len2) = if lx >= ly { (lx, ly) } else { (ly, lx) };
    let t = len2 + (len2 >> 1);
    len1 - (len1 >> 5) - (len1 >> 7) + (t >> 2) + (t >> 6)
}

/// Composites a positioned coverage mask into `bitmap`, source-over, tinted
/// with `color` and scaled by `opacity` (`0..=255`).
///
/// Returns the clipped destination rectangle that received ink, or `None`
/// when the mask falls entirely outside `clip` or `bitmap`.
pub fn blit_coverage_into(
    bitmap: &mut BitmapState,
    clip: RectI,
    mask: &CoverageMask,
    dest_x: i32,
    dest_y: i32,
    color: [u8; 4],
    opacity: u8,
) -> Option<RectI> {
    if mask.is_empty() {
        return None;
    }
    let rect = (
        dest_x,
        dest_y,
        dest_x.saturating_add(mask.width as i32),
        dest_y.saturating_add(mask.height as i32),
    );
    let drawn = clip_glyph_rect(bitmap, clip, rect)?;
    if opacity == 0 || color[3] == 0 {
        return Some(drawn);
    }
    let opacity_f = f32::from(opacity) / 255.0;
    let color_f32 = [
        ALPHA_FRACTION[color[0] as usize],
        ALPHA_FRACTION[color[1] as usize],
        ALPHA_FRACTION[color[2] as usize],
    ];
    let mask_width = mask.width as usize;
    let first_column = (drawn.0 - dest_x) as usize;
    let drawn_cols = (drawn.2 - drawn.0) as usize;
    let first_row = (drawn.1 - dest_y) as usize;
    let last_row = (drawn.3 - dest_y) as usize;
    let dst_stride = bitmap.width as usize * 4;
    let dst_x_bytes = drawn.0 as usize * 4;
    let dst_row_bytes = drawn_cols * 4;
    for row in first_row..last_row {
        let y = (dest_y + row as i32) as usize;
        let source_row = &mask.coverage[row * mask_width + first_column..][..drawn_cols];
        let dst_row = &mut bitmap.rgba[y * dst_stride + dst_x_bytes..][..dst_row_bytes];
        for (&coverage, pixel) in source_row
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            if coverage != 0 {
                blend_tinted_coverage_fast(pixel, coverage, color, color_f32, opacity_f);
            }
        }
    }
    // The ink landed inside the clipped glyph rectangle alone, so the upload
    // needs that rectangle and not the whole bitmap.
    bitmap.mark_dirty_rect(PixelRegion::from_min_max(
        drawn.0 as u32,
        drawn.1 as u32,
        drawn.2 as u32,
        drawn.3 as u32,
    ));
    Some(drawn)
}

/// Composites a run of already-rasterized glyph masks directly into `bitmap`,
/// source-over.
///
/// Unlike [`compose_text_cpu`], this needs no [`GlyphAtlas`] or render
/// pipeline: it blends the tinted coverage into the existing bitmap in place.
/// That is the CPU path a script-visible `Layer.drawText`/`ImageFunction.drawText`
/// needs, since those natives run without a renderer. The masks are the sharp
/// coverage [`rasterize_text_coverage`] already produced, so the main pass does
/// not rasterize the glyphs a second time.
///
/// `origin` is the pen start in bitmap coordinates. `angle` rotates each
/// glyph's rasterized box around `origin`, in radians. `clip` is a half-open
/// pixel rectangle intersected with the bitmap bounds. `opacity` is `0..=255`.
///
/// Returns the union of the drawn glyph rectangles, or `None` when nothing had
/// ink.
///
/// # Errors
///
/// Returns [`TextError::InvalidSize`] for a bad text size.
pub fn compose_text_into(
    masks: &[CoverageMask],
    style: &TextStyle,
    origin: (f32, f32),
    angle: f32,
    bitmap: &mut BitmapState,
    clip: RectI,
    opacity: u8,
) -> Result<Option<RectI>, TextError> {
    validate_size(style.size_px)?;
    let (sin, cos) = angle.sin_cos();
    let mut ink: Option<RectI> = None;
    for mask in masks {
        let (rot_x, rot_y) = if angle == 0.0 {
            (mask.x, mask.y)
        } else {
            (mask.x * cos - mask.y * sin, mask.x * sin + mask.y * cos)
        };
        let dest_x = (origin.0 + rot_x).round() as i32;
        let dest_y = (origin.1 + rot_y).round() as i32;
        if let Some(drawn) =
            blit_coverage_into(bitmap, clip, mask, dest_x, dest_y, style.color, opacity)
        {
            ink = Some(match ink {
                None => drawn,
                Some(previous) => union_rect(previous, drawn),
            });
        }
    }
    Ok(ink)
}

/// Intersects `rect` with `clip` and the bitmap's own bounds.
fn clip_glyph_rect(bitmap: &BitmapState, clip: RectI, rect: RectI) -> Option<RectI> {
    let bounds = (
        0,
        0,
        bitmap.width.min(i32::MAX as u32) as i32,
        bitmap.height.min(i32::MAX as u32) as i32,
    );
    let clipped = intersect_rect(rect, clip)?;
    intersect_rect(clipped, bounds)
}

/// The smallest rectangle covering both `a` and `b`.
fn union_rect(a: RectI, b: RectI) -> RectI {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

/// Returns [`TextError::InvalidSize`] unless `size_px` is finite and positive.
fn validate_size(size_px: f32) -> Result<(), TextError> {
    if size_px.is_finite() && size_px > 0.0 {
        Ok(())
    } else {
        Err(TextError::InvalidSize(size_px))
    }
}

/// Expands 8-bit coverage into straight-alpha white RGBA.
///
/// The atlas keeps only coverage (`alpha = coverage`, RGB white) so one cached
/// cell can be tinted with any text colour at draw time without re-rasterizing.
fn coverage_rgba(bitmap: &GlyphBitmap) -> Vec<u8> {
    let mut out = vec![0u8; (bitmap.width as usize) * (bitmap.height as usize) * 4];
    for (pixel, &coverage) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(bitmap.coverage.iter())
    {
        pixel[0] = 255;
        pixel[1] = 255;
        pixel[2] = 255;
        pixel[3] = coverage;
    }
    out
}

/// Converts a straight-alpha `[u8; 4]` colour into a `[f32; 4]` node tint.
fn rgba_tint(color: [u8; 4]) -> [f32; 4] {
    [
        color[0] as f32 / 255.0,
        color[1] as f32 / 255.0,
        color[2] as f32 / 255.0,
        color[3] as f32 / 255.0,
    ]
}

/// Blends one coverage byte tinted by `color` into `dst`, scaled by `opacity`.
#[cfg(test)]
fn blend_tinted_coverage(dst: &mut [u8], coverage: u8, color: [u8; 4], opacity: f32) {
    let Ok(pixel) = <&mut [u8; 4]>::try_from(&mut dst[..4]) else {
        return;
    };
    let color_f32 = [
        ALPHA_FRACTION[color[0] as usize],
        ALPHA_FRACTION[color[1] as usize],
        ALPHA_FRACTION[color[2] as usize],
    ];
    blend_tinted_coverage_fast(pixel, coverage, color, color_f32, opacity);
}

/// Fast path for [`blend_tinted_coverage`] with pre-converted `color_f32`.
///
/// Special-cases transparent destinations (`dst[3] == 0`), opaque sources
/// (`source_alpha >= 1.0`), and opaque destinations (`dst[3] == 255`) to
/// avoid floating-point divisions, and uses a single reciprocal in the general
/// case.
#[inline(always)]
fn blend_tinted_coverage_fast(
    dst: &mut [u8; 4],
    coverage: u8,
    color: [u8; 4],
    color_f32: [f32; 3],
    opacity: f32,
) {
    let alpha = ((u16::from(coverage) * u16::from(color[3])) / 255) as u8;
    let source_alpha = ALPHA_FRACTION[alpha as usize] * opacity;
    if source_alpha <= 0.0 {
        return;
    }
    if source_alpha >= 1.0 {
        dst[0] = color[0];
        dst[1] = color[1];
        dst[2] = color[2];
        dst[3] = 255;
        return;
    }
    let dst_a = dst[3];
    if dst_a == 0 {
        dst[0] = color[0];
        dst[1] = color[1];
        dst[2] = color[2];
        dst[3] = (source_alpha * 255.0 + 0.5).min(255.0) as u8;
        return;
    }
    let inv_sa = 1.0 - source_alpha;
    if dst_a == 255 {
        for channel in 0..3 {
            let out =
                color_f32[channel] * source_alpha + ALPHA_FRACTION[dst[channel] as usize] * inv_sa;
            dst[channel] = (out.clamp(0.0, 1.0) * 255.0 + 0.5).min(255.0) as u8;
        }
        dst[3] = 255;
        return;
    }
    let dest_alpha = ALPHA_FRACTION[dst_a as usize];
    let da_inv_sa = dest_alpha * inv_sa;
    let out_alpha = source_alpha + da_inv_sa;
    if out_alpha <= 0.0 {
        *dst = [0; 4];
        return;
    }
    let inv_out_alpha = 1.0 / out_alpha;
    for channel in 0..3 {
        let out = (color_f32[channel] * source_alpha
            + ALPHA_FRACTION[dst[channel] as usize] * da_inv_sa)
            * inv_out_alpha;
        dst[channel] = (out.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    dst[3] = (out_alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
}

/// The fraction of a colour an 8-bit alpha byte covers.
///
/// The table holds the division the blend does per pixel, computed once: the
/// blend reads the fraction of an alpha byte from here instead of dividing by
/// 255 for every pixel it writes.
const ALPHA_FRACTION: [f32; 256] = alpha_fraction_table();

/// Builds [`ALPHA_FRACTION`].
const fn alpha_fraction_table() -> [f32; 256] {
    let mut table = [0.0f32; 256];
    let mut index = 0usize;
    while index < 256 {
        table[index] = index as f32 / 255.0;
        index += 1;
    }
    table
}

/// Clamps an opacity to `[0, 1]`, mapping NaN to `0`.
fn clamp01(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// System fonts tried by the tests; a missing font skips rather than
    /// fails.
    const TEST_FONT_PATHS: &[&str] = &[
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    ];

    /// Reads the first available test font, if any.
    fn load_test_font() -> Option<Vec<u8>> {
        TEST_FONT_PATHS
            .iter()
            .find_map(|path| std::fs::read(path).ok())
    }

    /// Reference: `tTVPNativeBaseBitmap::GetTextSize` sums the rasterizer's
    /// per-character extent, one UTF-16 unit at a time
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:1435-1473`). A
    /// character's advance therefore depends only on the face, the character,
    /// the size and the synthetic style, and a memoized advance must be the
    /// rasterizer's own value.
    #[test]
    fn a_memoized_advance_is_the_rasterizer_value() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let font = engine.add_font(&bytes, 0).expect("register font");
        let style = TextStyle::new(24.0);

        let first = engine
            .glyph_advance(font, 'A', &style)
            .expect("measure the advance");
        let second = engine
            .glyph_advance(font, 'A', &style)
            .expect("measure the advance");
        assert_eq!(
            first.to_bits(),
            second.to_bits(),
            "a repeated measurement must return the same advance"
        );
        assert_eq!(
            engine.cached_advances(),
            1,
            "a repeated measurement must not add a cache entry"
        );

        // A second engine measures the same face bytes from scratch, so the
        // memoized value must equal the freshly measured one.
        let mut other = TextEngine::new();
        let other_font = other.add_font(&bytes, 0).expect("register font");
        let fresh = other
            .glyph_advance(other_font, 'A', &style)
            .expect("measure the advance");
        assert_eq!(
            first.to_bits(),
            fresh.to_bits(),
            "the memoized advance must equal a fresh measurement"
        );
    }

    /// Reference: the width a text measurement sums is the rasterizer's
    /// `CellIncX`, and the rasterizer reports it from the same glyph slot it
    /// draws after emboldening that slot
    /// (`reference/cpp/core/visual/FreeType.cpp:620-627` reads
    /// `glyph->metrics.horiAdvance` after `:675-677` emboldened it, and
    /// `reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:1435-1473` sums it).
    /// A bold run therefore measures the advance it draws.
    #[test]
    fn a_bold_glyph_measures_the_advance_it_draws() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let font = engine.add_font(&bytes, 0).expect("register font");
        let bold = TextStyle {
            bold: true,
            ..TextStyle::new(24.0)
        };
        for codepoint in ['A', 'g', ' '] {
            let drawn = engine
                .rasterize_glyph(font, codepoint, &bold)
                .expect("rasterize the glyph")
                .advance;
            let measured = engine
                .glyph_advance(font, codepoint, &bold)
                .expect("measure the advance");
            assert_eq!(
                measured.to_bits(),
                drawn.to_bits(),
                "the measured advance of {codepoint:?} must be the drawn one"
            );
            let plain = engine
                .rasterize_glyph(font, codepoint, &TextStyle::new(24.0))
                .expect("rasterize the plain glyph")
                .advance;
            assert!(
                drawn >= plain,
                "the bold advance of {codepoint:?} must not be narrower"
            );
        }
    }

    /// Reference: the rasterizer's extent depends on the face, the character,
    /// the pixel size and the synthetic bold/italic
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:1435-1473`), so
    /// each of those must select its own memo entry.
    #[test]
    fn the_advance_memo_is_keyed_by_character_size_and_style() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let font = engine.add_font(&bytes, 0).expect("register font");
        let plain = TextStyle::new(24.0);
        let mut bold = plain;
        bold.bold = true;

        engine
            .glyph_advance(font, 'A', &plain)
            .expect("measure the advance");
        assert_eq!(engine.cached_advances(), 1);

        engine
            .glyph_advance(font, 'B', &plain)
            .expect("measure the advance");
        assert_eq!(
            engine.cached_advances(),
            2,
            "another character must select its own entry"
        );

        engine
            .glyph_advance(font, 'A', &TextStyle::new(26.0))
            .expect("measure the advance");
        assert_eq!(
            engine.cached_advances(),
            3,
            "another size must select its own entry"
        );

        engine
            .glyph_advance(font, 'A', &bold)
            .expect("measure the advance");
        assert_eq!(
            engine.cached_advances(),
            4,
            "the synthetic style must select its own entry"
        );
    }

    /// Reference: `TVPInternalEnumFonts` keys the enumerated font map by every
    /// localized `TT_NAME_ID_FONT_FAMILY` entry (Japanese, Chinese, Korean,
    /// English), not only the English family name
    /// (`reference/cpp/core/visual/FontImpl.cpp:82-124`) and `TVPFindFont`
    /// matches the requested name against that map
    /// (`FontImpl.cpp:277-285`). The port's family lookup must therefore find
    /// a face by any of its family names; the match is case-insensitive.
    #[test]
    fn find_family_matches_localized_names_case_insensitively() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut db = fontdb::Database::new();
        db.load_font_data(bytes);
        // Pick a family spelling that actually has case to fold, so the test
        // exercises the case-insensitive scan rather than the exact query.
        let Some(family) = db.faces().find_map(|face| {
            face.families
                .iter()
                .map(|(name, _)| name.clone())
                .find(|name| name.chars().any(|c| c.is_ascii_uppercase()))
        }) else {
            return;
        };
        let lowercased = family.to_lowercase();

        let check = |lookup: &str| {
            let id = find_family(&db, lookup).expect("family must match");
            let face = db.face(id).expect("matched face exists");
            assert!(
                face.families
                    .iter()
                    .any(|(name, _)| name.to_lowercase() == lowercased),
                "the matched face does not carry the requested family"
            );
        };
        check(&family);
        check(&lowercased);
    }

    /// The host's default face is resolved on the first use of the text
    /// service, not when the host selects its role: a game that asks about no
    /// font never registers a host face. The coverage face is resolved when a
    /// character needs it, so a measurement does not register it.
    ///
    /// The scan that reads the host's font directories starts when the host
    /// selects its role, but the database it builds is taken on the first
    /// use.
    ///
    /// Reference: `FontSystem::FontExists` calls `InitFontNames`, which
    /// enumerates the host's fonts once and is guarded by the font system's
    /// own flag (`reference/cpp/core/visual/FontSystem.cpp:14-25,31-37`), so
    /// the enumeration happens on the first existence query and never twice.
    #[test]
    fn the_host_faces_are_resolved_on_the_first_use() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        engine.set_host_faces(vec![family.clone()]);
        assert_eq!(
            engine.system_database_builds(),
            0,
            "selecting the role must not take the host's faces"
        );
        assert_eq!(
            engine.registry().len(),
            0,
            "selecting the role must not register a face"
        );

        // The first use resolves the default face and scans the host's faces
        // once.
        let default = engine.default_face().expect("the host's default face");
        assert_eq!(
            engine.system_database_builds(),
            1,
            "the first use must scan the host's faces once"
        );
        assert_eq!(
            engine.registry().len(),
            1,
            "the default face is the only face the first use registers"
        );
        let default_again = engine.default_face().expect("the host's default face");
        assert_eq!(
            engine.system_database_builds(),
            1,
            "a second use must read the database the first use built"
        );
        assert_eq!(
            engine.registry().len(),
            1,
            "the default face is the only face the host's role registers"
        );
        assert_eq!(
            default, default_again,
            "the default face must be the one the first use registered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The host font scan runs on a thread of its own, so the request that
    /// needs a host face does not read the host's font directories on the
    /// thread that asks.
    ///
    /// The scan starts when the host selects its role and publishes the
    /// database it built; the request takes that database and waits for the
    /// scan that is already running.
    #[test]
    fn the_host_font_scan_runs_off_the_thread_that_asks_for_a_face() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        engine.set_host_faces(vec![family.clone()]);
        let default = engine.default_face().expect("the host's default face");
        assert!(
            engine.registry().face(default).is_some(),
            "the host's default face is registered"
        );
        let scan_thread = engine.host_font_thread.expect("the host font scan ran");
        assert_ne!(
            scan_thread,
            std::thread::current().id(),
            "the host font scan must not run on the thread that asks for a face"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host whose fonts are not named like the families the engine asked
    /// for still has a default face: the engine registers one of the host's
    /// own faces instead of losing the faces the scan found.
    ///
    /// The reference's default font is one of the fonts its enumeration found
    /// (`reference/krkr2/cpp/core/visual/FontImpl.cpp:227-229`), so the name
    /// a host gives its fonts is a preference, not a requirement: a host that
    /// names its fonts differently still draws text.
    #[test]
    fn a_host_face_the_preferred_families_miss_is_still_the_default_face() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        // The host's fonts are named something the engine did not ask for.
        engine.set_host_faces(vec!["a-family-the-host-does-not-have".to_owned()]);
        let default = engine
            .default_face()
            .expect("the host's own face is the default face");
        assert!(
            engine.registry().face(default).is_some(),
            "the default face must be registered"
        );
        // The face is usable: it measures a text.
        assert!(
            engine
                .measure_text(default, "A", &TextStyle::new(24.0))
                .is_ok(),
            "the default face must measure a text"
        );
        // The exact query stays exact: a family the host does not provide is
        // still reported as absent.
        let missing = engine.load_system_font("a-family-the-host-does-not-have");
        assert!(
            matches!(missing, Err(TextError::FontNotFound { .. })),
            "an absent family must report its absence: {missing:?}"
        );
        // The host's own faces are reachable under their own names.
        assert!(
            engine.load_system_font(&family).is_ok(),
            "the host's own family must resolve"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The family the host was asked for is the default face when the host
    /// has it: the host's own face is the fallback, not the rule.
    #[test]
    fn the_preferred_family_is_the_default_face_when_the_host_has_it() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        if family.is_empty() {
            return;
        }
        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        engine.set_host_faces(vec![family.clone()]);
        let default = engine.default_face().expect("the host's default face");
        assert_eq!(
            engine.family_name(default),
            Some(family.as_str()),
            "the preferred family must be the default face"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scan that failed does not take the host's faces away: the font
    /// directories are read again on the thread that asks, the way a text
    /// service without a scan reads them.
    ///
    /// The scan is an eager read of the host's font directories; a read that
    /// failed in the background must not leave the engine without the host's
    /// faces, or a failure in the background read ends the game over a font
    /// the host does have.
    #[test]
    fn a_failed_scan_reads_the_font_directories_again() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        engine.set_host_faces(vec![family.clone()]);
        // The scan publishes its result, and the state is then marked as
        // failed: that is what a failed scan leaves behind.
        let scan = engine.host_scan.as_ref().expect("the scan is running");
        let mut state = lock_host_scan(&scan.shared);
        while !matches!(&*state, HostScanState::Ready(_)) {
            state = wait_host_scan(&scan.ready, state);
        }
        *state = HostScanState::Failed("the scan panicked".to_owned());
        drop(state);
        // The failed scan does not take the host's faces away.
        let resolved = engine.load_system_font(&family);
        assert!(
            resolved.is_ok(),
            "the host's face must resolve after a failed scan: {resolved:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A text service whose host selected no role still reads the host's
    /// own fonts: the request that needs a host face reads the font
    /// directories on its own thread, and the families the host provides
    /// resolve.
    ///
    /// Reference: the reference enumerates the host's fonts on the first
    /// font query, on the thread that asked for one
    /// (`reference/cpp/core/visual/FontImpl.cpp:277-289`), so a font query
    /// reaches the host's fonts whether or not the host configured
    /// anything.
    #[test]
    fn a_text_service_without_a_scan_reads_the_host_fonts() {
        let Some(family) = host_font_family() else {
            return;
        };
        let mut engine = TextEngine::new();
        let resolved = engine.load_system_font(&family);
        assert_eq!(
            engine.system_database_builds(),
            1,
            "the host's fonts must be read once"
        );
        assert_eq!(
            engine.host_font_thread,
            Some(std::thread::current().id()),
            "a text service without a scan reads the fonts on the asking thread"
        );
        // The family comes from the host's own fonts, so the database must
        // hold it. A face the rasterizer cannot load is another matter: the
        // host's fonts were read.
        if let Err(TextError::FontNotFound { .. }) = &resolved {
            panic!("the host's own font family must resolve: {family}");
        }
        if let Ok(id) = resolved {
            assert!(
                engine.registry().face(id).is_some(),
                "the resolved host face must be registered"
            );
        }
    }

    /// A new directory list starts a new scan: the database the first scan
    /// built is discarded, and the next request that needs a host face
    /// reads the host's font directories again.
    ///
    /// Reference: the reference enumerates the host's fonts once, on the
    /// first font query (`reference/cpp/core/visual/FontImpl.cpp:178-190`),
    /// so the enumeration a host asks for is the one its own fonts provide.
    #[test]
    fn a_new_directory_list_reads_the_host_fonts_again() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        engine.set_host_faces(vec![family.clone()]);
        let default = engine.default_face().expect("the host's default face");
        assert!(
            engine.registry().face(default).is_some(),
            "the host's default face is registered"
        );
        assert_eq!(
            engine.system_database_builds(),
            1,
            "the scan reads the host's font directories once"
        );
        // A new list of directories starts a new scan, and the database of
        // the first scan is discarded.
        engine.set_system_font_dirs(Vec::new());
        let missing = engine.load_system_font("this-family-is-not-installed");
        assert!(
            matches!(missing, Err(TextError::FontNotFound { .. })),
            "an absent family must not resolve"
        );
        assert_eq!(
            engine.system_database_builds(),
            2,
            "the new list reads the host's font directories again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lazily resolved role is the face the eager installation produced:
    /// the same default face.
    ///
    /// Reference: the reference's font system fills its font map in the same
    /// order whether the enumeration is reached through the first
    /// `FontExists` or through a later one
    /// (`reference/cpp/core/visual/FontSystem.cpp:14-25,31-37`), so the faces
    /// the role names do not depend on when the enumeration happened.
    #[test]
    fn the_resolved_role_is_the_eagerly_installed_face() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let families = vec![family.clone()];

        let mut eager = TextEngine::new();
        eager.set_system_font_dirs(vec![dir.clone()]);
        let eager_default = eager.install_default_face(&families).ok();

        let mut lazy = TextEngine::new();
        lazy.set_system_font_dirs(vec![dir.clone()]);
        lazy.set_host_faces(families.clone());
        let lazy_default = lazy.default_face();

        assert_eq!(
            lazy_default, eager_default,
            "the default face must be the one the eager installation produced"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The host's role is resolved before a script face is registered, so
    /// the host's own default font stays the oldest face and therefore the
    /// default face.
    ///
    /// Reference: the default font is the oldest entry of the font map
    /// (`reference/cpp/core/visual/FontImpl.cpp:242-245`), and the map is
    /// filled by the enumeration before any script registers a name in it
    /// (`reference/cpp/core/visual/FontImpl.cpp:178-244`).
    #[test]
    fn the_host_role_is_resolved_before_a_script_face_is_registered() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        engine.set_host_faces(vec![family.clone()]);
        let script = engine
            .add_font(&bytes, 0)
            .expect("register the script face");
        let default = engine.default_face().expect("the host's default face");
        assert_ne!(
            default, script,
            "the host's default face must stay the oldest face"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reference: `TVPFindFont` returns the matching face from the enumerated
    /// font map, and `TVPCreateFontStream` falls back to the default face when
    /// the requested name is absent (`reference/cpp/core/visual/FontImpl.cpp:
    /// 159-164,277-285`). The default face is the engine's own default, not a
    /// substitute family: an unknown family is reported as
    /// [`TextError::FontNotFound`], and the caller falls back to the default
    /// face itself.
    #[test]
    fn load_system_font_reports_an_unknown_family() {
        let mut engine = TextEngine::new();
        assert!(matches!(
            engine.load_system_font("this-family-is-not-installed"),
            Err(TextError::FontNotFound { .. })
        ));
    }

    /// Copies the first available test font into a fresh temporary directory
    /// and returns the directory plus the family name `fontdb` reports for
    /// it. `None` when the host has no usable test font.
    fn explicit_font_dir_fixture() -> Option<(PathBuf, String)> {
        let path = TEST_FONT_PATHS
            .iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())?;
        let mut probe = fontdb::Database::new();
        let ids = probe.load_font_source(fontdb::Source::File(path.clone()));
        let family = ids.into_iter().find_map(|id| {
            probe
                .face(id)
                .and_then(|face| face.families.first().map(|(name, _)| name.clone()))
        })?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("krkr-text-fonts-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::copy(&path, dir.join(path.file_name()?)).ok()?;
        Some((dir, family))
    }

    /// The family of the first face the host's own font directories provide.
    ///
    /// `None` when the host carries no font at all.
    fn host_font_family() -> Option<String> {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        db.faces().find_map(|face| {
            face.families
                .first()
                .map(|(name, _)| name.clone())
                .filter(|name| !name.is_empty())
        })
    }

    /// Reference: `TVPEnumFontsProc` enumerates a directory's fonts into the
    /// name→path map and `TVPFindFont` matches a requested name against that
    /// map (`reference/cpp/core/visual/FontImpl.cpp:100-168,277-285`). A
    /// directory supplied to the text engine must therefore make its families
    /// resolvable even when the platform's default scan does not reach it.
    #[test]
    fn an_explicit_directory_supplies_a_resolvable_family() {
        let Some((dir, family)) = explicit_font_dir_fixture() else {
            return;
        };
        let mut db = fontdb::Database::new();
        load_font_directories(&mut db, std::slice::from_ref(&dir));
        assert!(
            find_family(&db, &family).is_some(),
            "the explicit directory must supply {family:?}"
        );

        let mut engine = TextEngine::new();
        engine.set_system_font_dirs(vec![dir.clone()]);
        let id = engine
            .load_system_font(&family)
            .expect("a supplied directory must resolve its family");
        assert!(
            engine.layout(id, "A", &TextStyle::new(24.0), None).is_ok(),
            "the resolved face must shape"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reference: `TVPFindFont`/`TVPCreateFontStream` do not fabricate a face
    /// for a name that was never enumerated, and only the fallback entry
    /// point substitutes the default (`reference/cpp/core/visual/FontImpl.cpp:
    /// 159-168,277-285`). The exact query must therefore raise the typed
    /// error rather than silently picking another face.
    #[test]
    fn an_absent_exact_family_reports_a_typed_error() {
        let mut engine = TextEngine::new();
        let error = engine
            .load_system_font("this-family-is-not-installed")
            .expect_err("an absent exact family must not resolve");
        assert!(matches!(error, TextError::FontNotFound { .. }));
    }

    /// Reference: `TVPCreateFontStream` looks the requested name up in the
    /// enumerated font map and falls back to the default face when the map
    /// does not hold it (`reference/cpp/core/visual/FontImpl.cpp:159-168`),
    /// and `TVPFindFont` matches the map by name
    /// (`reference/cpp/core/visual/FontImpl.cpp:277-289`). A name the map
    /// does not hold therefore reports the same absence every time it is
    /// asked for, and the memo that answers the repeat must report the very
    /// same error.
    #[test]
    fn an_absent_exact_family_reports_the_same_error_twice() {
        let mut engine = TextEngine::new();
        let family = "this-family-is-not-installed";
        let first = engine
            .load_system_font(family)
            .expect_err("an absent exact family must not resolve");
        let second = engine
            .load_system_font(family)
            .expect_err("an absent exact family must not resolve");
        assert!(matches!(first, TextError::FontNotFound { .. }));
        assert!(matches!(second, TextError::FontNotFound { .. }));
        assert_eq!(
            first.to_string(),
            second.to_string(),
            "the memoized miss must report the same error as the first lookup"
        );
    }

    /// Reference: the font map is keyed by family name, so a face registered
    /// under a name is found by that name
    /// (`reference/cpp/core/visual/FontImpl.cpp:277-289`); the host's
    /// installed fonts are consulted only for a name the map does not hold.
    /// A face registered after a failed lookup must therefore resolve, and
    /// the memoized miss must not shadow it.
    #[test]
    fn a_registered_face_is_not_shadowed_by_a_memoized_miss() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let id = engine.add_font(&bytes, 0).expect("register the face");
        let family = engine.family_name(id).expect("family name").to_string();
        // The memo records the family as missing, as a failed exact lookup
        // does.
        engine
            .missing_system_families
            .insert(family.to_lowercase(), ());
        let resolved = engine
            .load_system_font(&family)
            .expect("the registered family must resolve");
        assert_eq!(resolved, id, "the registered face must answer the lookup");
        assert!(
            engine
                .missing_system_families
                .get(&family.to_lowercase())
                .is_none(),
            "the successful lookup must drop the memoized miss"
        );
    }

    /// A game may ship a font whose family name starts with `*`. The name
    /// lookup answers it, so the host's installed fonts are never consulted
    /// for it.
    ///
    /// Reference: the font map is keyed by family name
    /// (`reference/cpp/core/visual/FontImpl.cpp:96-131,277-289`), so a
    /// registered family resolves whatever its name looks like.
    #[test]
    fn a_registered_pseudo_family_resolves() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let id = engine.add_font(&bytes, 0).expect("register the face");
        engine.alias("*pseudo", id);
        let resolved = engine
            .load_system_font("*pseudo")
            .expect("the registered pseudo family must resolve");
        assert_eq!(resolved, id);
    }

    /// The memo describes one font database. Selecting the host's font
    /// directories rebuilds that database, so the memoized misses of the
    /// previous one are dropped with it.
    #[test]
    fn a_memoized_miss_is_dropped_with_the_font_database() {
        let mut engine = TextEngine::new();
        let family = "this-family-is-not-installed";
        assert!(matches!(
            engine.load_system_font(family),
            Err(TextError::FontNotFound { .. })
        ));
        assert!(
            engine
                .missing_system_families
                .get(&family.to_lowercase())
                .is_some(),
            "the miss must be memoized"
        );
        engine.set_system_font_dirs(Vec::new());
        assert!(
            engine
                .missing_system_families
                .get(&family.to_lowercase())
                .is_none(),
            "the rebuilt font database must not keep the previous misses"
        );
    }

    /// A directory that is not mounted is an absent source, not an error.
    #[test]
    fn a_missing_directory_is_skipped() {
        let mut db = fontdb::Database::new();
        load_font_directories(&mut db, &[PathBuf::from("/nonexistent-krkr-font-dir")]);
        assert_eq!(db.len(), 0);
    }

    /// Reference: `FreeTypeFontRasterizer::GetBitmap` falls back to the face's
    /// default and first glyph and raises `TVPFontRasterizeError` when none of
    /// them can be rendered
    /// (`reference/cpp/core/visual/FreeTypeFontRasterizer.cpp:185-194`). A run
    /// whose non-whitespace characters all rasterize to no ink must therefore
    /// report a typed error rather than composite nothing.
    #[test]
    fn a_blank_run_for_a_non_whitespace_character_is_a_typed_error() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let Ok(id) = engine.add_font(&bytes, 0) else {
            return;
        };
        let style = TextStyle::new(24.0);
        // Pick a codepoint the face maps to a glyph with no outline, so the
        // rasterizer returns an empty mask for a character that should ink.
        let chosen = ['\u{2800}', '\u{200B}', '\u{2060}', '\u{FEFF}', '\u{FFFC}']
            .into_iter()
            .find(|ch| {
                requires_ink(*ch)
                    && engine
                        .rasterize_glyph(id, *ch, &style)
                        .is_ok_and(|bitmap| bitmap.is_empty())
            });
        let Some(codepoint) = chosen else {
            return;
        };
        let layout = TextLayout {
            glyphs: vec![LaidOutGlyph {
                codepoint,
                font: id,
                line: 0,
                x: 0.0,
                baseline_y: 0.0,
                advance: 0.0,
            }],
            width: 0.0,
            height: 0.0,
            line_height: 0.0,
        };
        let mut cache = TextCoverageCache::new();
        let error = rasterize_text_coverage(&mut cache, &engine, &layout, &style, true)
            .expect_err("an inked-less non-whitespace run must not render blank");
        assert!(matches!(
            error,
            TextError::Glyph(api::error::GlyphError::MissingGlyph { .. })
        ));
    }

    /// Reference: `TVPGetCharacter` looks a character up in `tTVPFontCache`
    /// keyed by `tTVPFontAndCharacterData` (face, character, `Antialiased`,
    /// `BlurLevel`, `BlurWidth`, `Blured`, `Hinting`;
    /// `reference/cpp/core/visual/CharacterData.h:89-115`) and, on a miss,
    /// rasterizes it and, when `font.Blured` is set, applies
    /// `tTVPCharacterData::Blur` before inserting
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:222-232,244-320`).
    /// A repeated draw therefore reuses the cached mask instead of outlining
    /// the glyph again, and the shadow is derived from that cached coverage.
    #[test]
    fn coverage_cache_reuses_a_rasterized_character() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let Ok(font) = engine.add_font(&bytes, 0) else {
            return;
        };
        let style = TextStyle::new(24.0);
        let layout = engine
            .layout(font, "A", &style, None)
            .expect("layout of a single Latin glyph");
        let mut cache = TextCoverageCache::new();

        let first = rasterize_text_coverage(&mut cache, &engine, &layout, &style, true)
            .expect("first rasterization");
        let after_first = cache.rasterizations();
        assert_eq!(after_first, 1, "the first draw rasterizes the glyph");

        let second = rasterize_text_coverage(&mut cache, &engine, &layout, &style, true)
            .expect("second rasterization");
        assert_eq!(
            cache.rasterizations(),
            after_first,
            "a repeated draw must reuse the cached coverage"
        );
        assert_eq!(first, second, "the cached mask must be identical");

        // The shadow is blurred from the cached sharp coverage, so it does
        // not rasterize the glyph a second time.
        let blurred = blurred_text_coverage(&mut cache, &engine, &layout, &style, true, 255, 1)
            .expect("shadow rasterization");
        assert_eq!(
            cache.rasterizations(),
            after_first,
            "the shadow must reuse the cached sharp coverage"
        );
        assert!(!blurred.is_empty(), "the shadow has ink");
        assert_ne!(blurred, first, "the blurred mask is expanded");

        // The cached mask is pen-relative, so the same character at two pen
        // positions reuses one rasterization at each correct position.
        let pair = engine
            .layout(font, "AA", &style, None)
            .expect("layout of two Latin glyphs");
        let both = rasterize_text_coverage(&mut cache, &engine, &pair, &style, true)
            .expect("reuse across positions");
        assert_eq!(
            cache.rasterizations(),
            after_first,
            "the second position must reuse the cached coverage"
        );
        assert_eq!(both.len(), 2);
        assert_ne!(both[0].x(), both[1].x(), "each glyph keeps its own pen x");
        assert_eq!(both[0].coverage(), both[1].coverage());
    }

    /// Rasterizes `text` for `font` through `cache` and returns the layout
    /// plus the positioned sharp masks.
    fn cached_run(
        engine: &mut TextEngine,
        cache: &mut TextCoverageCache,
        font: FontId,
        text: &str,
        style: &TextStyle,
    ) -> (TextLayout, Vec<CoverageMask>) {
        let layout = engine.layout(font, text, style, None).expect("layout");
        let masks =
            rasterize_text_coverage(cache, engine, &layout, style, true).expect("rasterize");
        (layout, masks)
    }

    /// The uncached oracle: rasterizes each glyph directly from the L1
    /// rasterizer, bypassing [`TextCoverageCache`], and pairs the pen-relative
    /// mask with its glyph.
    fn uncached_pen_masks(
        engine: &TextEngine,
        layout: &TextLayout,
        style: &TextStyle,
        antialias: bool,
    ) -> Vec<(CoverageMask, LaidOutGlyph)> {
        let mut masks = Vec::new();
        for glyph in &layout.glyphs {
            let bitmap = engine
                .rasterize_glyph(glyph.font, glyph.codepoint, style)
                .expect("rasterize");
            if bitmap.is_empty() {
                continue;
            }
            let mut coverage = bitmap.coverage;
            if !antialias {
                for value in &mut coverage {
                    *value = if *value >= 128 { 255 } else { 0 };
                }
            }
            let mask = CoverageMask::new(
                bitmap.bearing_x,
                -bitmap.bearing_y,
                bitmap.width,
                bitmap.height,
                coverage,
            )
            .expect("consistent coverage");
            masks.push((mask, *glyph));
        }
        masks
    }

    /// Positions pen-relative masks at their glyphs' pen positions.
    fn position_all(pen: &[(CoverageMask, LaidOutGlyph)]) -> Vec<CoverageMask> {
        pen.iter()
            .map(|(mask, glyph)| position_mask(mask, glyph))
            .collect()
    }

    /// Blits positioned masks at their own coordinates.
    fn blit_run(
        bitmap: &mut BitmapState,
        clip: RectI,
        masks: &[CoverageMask],
        color: [u8; 4],
        opacity: u8,
    ) {
        for mask in masks {
            blit_coverage_into(
                bitmap,
                clip,
                mask,
                mask.x().round() as i32,
                mask.y().round() as i32,
                color,
                opacity,
            );
        }
    }

    /// The alpha table holds the division the blend does per pixel, so the
    /// composited pixels are the ones the division produced. Every byte is
    /// checked: a table entry that differed by one bit would change a
    /// pixel.
    #[test]
    fn the_alpha_fraction_table_is_the_division_it_replaces() {
        for byte in 0..=255u8 {
            assert_eq!(
                ALPHA_FRACTION[byte as usize],
                byte as f32 / 255.0,
                "the fraction of {byte} differs from the division"
            );
        }
    }

    /// Reference: the reference blends one character's coverage into the
    /// pixels the character covers
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:907-1010`), so a
    /// row-at-a-time walk of the destination writes the pixels a
    /// pixel-at-a-time walk writes. The oracle is the pixel-at-a-time walk.
    #[test]
    fn the_row_walk_writes_the_pixels_the_pixel_walk_writes() {
        let coverage: Vec<u8> = (0..6 * 5).map(|index| (index * 37 % 256) as u8).collect();
        let mask = CoverageMask::new(0.0, 0.0, 6, 5, coverage).expect("mask");
        let clip = (1, 1, 5, 4);
        let color = [30, 60, 90, 255];
        let opacity = 220;

        let mut walked = BitmapState::new(8, 6, vec![0; 8 * 6 * 4]);
        blit_coverage_into(&mut walked, clip, &mask, 0, 0, color, opacity);

        let mut pixeled = BitmapState::new(8, 6, vec![0; 8 * 6 * 4]);
        for row in 0..mask.height() as i32 {
            for column in 0..mask.width() as i32 {
                let value = mask.coverage()[row as usize * mask.width() as usize + column as usize];
                if value == 0 {
                    continue;
                }
                let x = column;
                let y = row;
                if x < clip.0 || y < clip.1 || x >= clip.2 || y >= clip.3 {
                    continue;
                }
                let Some(offset) = pixeled.pixel_offset(x as u32, y as u32) else {
                    continue;
                };
                let Some(pixel) = pixeled.rgba.get_mut(offset..offset + 4) else {
                    continue;
                };
                blend_tinted_coverage(pixel, value, color, f32::from(opacity) / 255.0);
            }
        }

        assert_eq!(
            walked.rgba, pixeled.rgba,
            "the row walk writes the pixels the pixel walk writes"
        );
    }

    /// Reference: `tTVPFontAndCharacterData` keys the character cache on the
    /// face (`tTVPFont`: height, flags, angle, face), the character,
    /// `Antialiased` and the blur fields
    /// (`reference/cpp/core/visual/CharacterData.h:89-115`), and
    /// `TVPGetCharacter` rasterizes on a miss
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:244-320`). A
    /// different size or style is therefore a distinct entry and rasterizes
    /// separately, while the same size and style reuses the cached mask.
    #[test]
    fn coverage_cache_distinguishes_size_and_style() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let Ok(font) = engine.add_font(&bytes, 0) else {
            return;
        };
        let mut cache = TextCoverageCache::new();
        let base = TextStyle::new(24.0);
        let mut bold = TextStyle::new(24.0);
        bold.bold = true;
        let large = TextStyle::new(32.0);

        let _ = cached_run(&mut engine, &mut cache, font, "A", &base);
        assert_eq!(cache.rasterizations(), 1);
        let _ = cached_run(&mut engine, &mut cache, font, "A", &base);
        assert_eq!(
            cache.rasterizations(),
            1,
            "same size and style reuses the mask"
        );
        let _ = cached_run(&mut engine, &mut cache, font, "A", &bold);
        assert_eq!(cache.rasterizations(), 2, "bold is a distinct cache entry");
        let _ = cached_run(&mut engine, &mut cache, font, "A", &large);
        assert_eq!(
            cache.rasterizations(),
            3,
            "a different size is a distinct entry"
        );
    }

    /// Reference: `tTVPFontAndCharacterData` carries no colour
    /// (`reference/cpp/core/visual/CharacterData.h:89-96`); colour is a draw
    /// argument (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:907-949`),
    /// so recolouring reuses the cached mask.
    #[test]
    fn coverage_cache_reuses_a_mask_across_colours() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let Ok(font) = engine.add_font(&bytes, 0) else {
            return;
        };
        let mut cache = TextCoverageCache::new();
        let mut red = TextStyle::new(24.0);
        red.color = [255, 0, 0, 255];
        let mut blue = TextStyle::new(24.0);
        blue.color = [0, 0, 255, 255];

        let (_, red_masks) = cached_run(&mut engine, &mut cache, font, "A", &red);
        assert_eq!(cache.rasterizations(), 1);
        let (_, blue_masks) = cached_run(&mut engine, &mut cache, font, "A", &blue);
        assert_eq!(
            cache.rasterizations(),
            1,
            "colour is not part of the mask key"
        );
        assert_eq!(red_masks, blue_masks, "the coverage is colour-independent");
    }

    /// Reference: the character cache is bounded by `TVP_CH_MAX_CACHE_COUNT`
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:108`) and evicts
    /// the least recently used entry, not the oldest inserted: a hit runs
    /// `FindAndTouchWithHash`, which moves the entry to the front, and
    /// `ChopLast` removes from the tail
    /// (`reference/cpp/core/tjs2/tjsHashSearch.h:358-364,424-433,593-599`). A
    /// request after eviction is still rasterized and cached correctly.
    #[test]
    fn coverage_cache_evicts_the_least_recently_used() {
        let style = TextStyle::new(16.0);
        let synthetic = |index: usize| {
            let codepoint =
                char::from_u32(u32::try_from(index).expect("small index")).expect("codepoint");
            CoverageKey::sharp(FontId::test_key(usize::MAX), codepoint, &style, true)
        };
        let mask = || CoverageMask::new(0.0, 0.0, 1, 1, vec![128]).expect("1x1 mask");

        let mut cache = TextCoverageCache::new();
        for index in 0..MAX_TEXT_CACHE_ENTRIES {
            cache.insert(synthetic(index), mask());
        }
        assert_eq!(cache.len(), MAX_TEXT_CACHE_ENTRIES);

        // Touch the oldest entry so the least recently used one is the second
        // inserted, which distinguishes LRU from FIFO.
        let touched = synthetic(0);
        assert!(cache.get(&touched).is_some());
        cache.insert(synthetic(MAX_TEXT_CACHE_ENTRIES), mask());
        assert_eq!(
            cache.len(),
            MAX_TEXT_CACHE_ENTRIES,
            "the reference limit is a hard bound"
        );
        assert!(
            cache.get(&touched).is_some(),
            "the touched entry survives eviction"
        );
        assert!(
            cache.get(&synthetic(1)).is_none(),
            "the least recently used entry is evicted"
        );

        // A genuinely new request after eviction rasterizes once and is then
        // reused; the glyph is still correct.
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let Ok(font) = engine.add_font(&bytes, 0) else {
            return;
        };
        let before = cache.rasterizations();
        let (layout, first) = cached_run(&mut engine, &mut cache, font, "A", &style);
        assert_eq!(
            cache.rasterizations(),
            before + 1,
            "the newly requested glyph is rasterized once"
        );
        assert_eq!(
            first,
            position_all(&uncached_pen_masks(&engine, &layout, &style, true)),
            "the glyph after eviction matches a fresh rasterization"
        );
        let (_, second) = cached_run(&mut engine, &mut cache, font, "A", &style);
        assert_eq!(
            cache.rasterizations(),
            before + 1,
            "the newly cached glyph is reused"
        );
        assert_eq!(first, second);
        assert!(!first.is_empty(), "the glyph still has ink after eviction");
    }

    /// Reference: `TVPGetCharacter` returns the same rasterized coverage
    /// whether it comes from the cache or a fresh rasterization
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:244-320`), so
    /// caching must not change a single output pixel. This compares the cached
    /// path against a freshly rasterized (uncached) composition of the same
    /// run, including its blurred shadow.
    #[test]
    fn cached_and_uncached_composition_are_pixel_identical() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let Ok(font) = engine.add_font(&bytes, 0) else {
            return;
        };
        let mut style = TextStyle::new(24.0);
        style.color = [30, 60, 90, 255];
        let shadow = [200, 10, 10, 255];
        let clip = (0, 0, 256, 64);

        let mut cache = TextCoverageCache::new();
        let (layout, sharp) = cached_run(&mut engine, &mut cache, font, "Ag", &style);
        let shadowed = blurred_text_coverage(&mut cache, &engine, &layout, &style, true, 200, 2)
            .expect("shadow");

        let pen = uncached_pen_masks(&engine, &layout, &style, true);
        assert_eq!(
            sharp,
            position_all(&pen),
            "cached sharp masks match a fresh rasterization"
        );
        let shadow_uncached: Vec<CoverageMask> = pen
            .iter()
            .map(|(mask, glyph)| position_mask(&blur_coverage(mask, 200, 2).expect("blur"), glyph))
            .collect();
        assert_eq!(
            shadowed, shadow_uncached,
            "cached shadows match a fresh blur"
        );

        let mut cached_bitmap = BitmapState::new(256, 64, vec![0; 256 * 64 * 4]);
        blit_run(&mut cached_bitmap, clip, &shadowed, shadow, 220);
        compose_text_into(
            &sharp,
            &style,
            (0.0, 0.0),
            0.0,
            &mut cached_bitmap,
            clip,
            255,
        )
        .expect("compose cached");

        let mut uncached_bitmap = BitmapState::new(256, 64, vec![0; 256 * 64 * 4]);
        blit_run(&mut uncached_bitmap, clip, &shadow_uncached, shadow, 220);
        compose_text_into(
            &position_all(&pen),
            &style,
            (0.0, 0.0),
            0.0,
            &mut uncached_bitmap,
            clip,
            255,
        )
        .expect("compose uncached");

        assert_eq!(
            cached_bitmap.rgba, uncached_bitmap.rgba,
            "caching must not change a pixel"
        );
    }

    /// Reference: the `tTVPFontCache` limit is `TVP_CH_MAX_CACHE_COUNT`
    /// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:108`) and eviction
    /// is least-recently-used: `FindAndTouchWithHash` promotes a hit and
    /// `ChopLast` removes the tail
    /// (`reference/cpp/core/tjs2/tjsHashSearch.h:358-364,424-433,593-599`).
    /// The shaped-layout memo shares that bound, stays at it by evicting one
    /// entry per insert, and keeps a re-read layout while dropping the least
    /// recently used one.
    #[test]
    fn layout_memo_evicts_the_least_recently_used_at_the_reference_bound() {
        let Some(bytes) = load_test_font() else {
            return;
        };
        let mut engine = TextEngine::new();
        let Ok(font) = engine.add_font(&bytes, 0) else {
            return;
        };
        let faces = engine.registry().len();
        let style = TextStyle::new(16.0);
        let wrap: Option<f32> = None;

        let key_for = |text: &str| LayoutKey {
            font,
            faces,
            text: text.to_owned(),
            size_bits: style.size_px.to_bits(),
            bold: style.bold,
            italic: style.italic,
            wrap_bits: wrap.map(f32::to_bits),
        };

        let mut texts = Vec::with_capacity(MAX_TEXT_CACHE_ENTRIES + 1);
        for index in 0..MAX_TEXT_CACHE_ENTRIES {
            let text = index.to_string();
            engine
                .layout(font, &text, &style, wrap)
                .expect("layout of a distinct label");
            texts.push(text);
        }
        // Re-read the first layout so it becomes the most recently used.
        engine
            .layout(font, &texts[0], &style, wrap)
            .expect("re-read a layout");
        let text = MAX_TEXT_CACHE_ENTRIES.to_string();
        engine
            .layout(font, &text, &style, wrap)
            .expect("layout past the reference bound");
        texts.push(text);

        assert_eq!(
            engine.cached_layouts(),
            MAX_TEXT_CACHE_ENTRIES,
            "the memo must stay at the reference bound, not shrink to zero"
        );
        assert!(
            engine.layout_cache.get(&key_for(&texts[0])).is_some(),
            "the re-read layout must survive eviction"
        );
        assert!(
            engine.layout_cache.get(&key_for(&texts[1])).is_none(),
            "the least recently used layout must be evicted first"
        );
        assert!(
            engine
                .layout_cache
                .get(&key_for(texts.last().expect("inserted a layout")))
                .is_some(),
            "the most recent layout must survive eviction"
        );
    }
}
