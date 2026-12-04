//! The `GdiPlus` namespace object published by `layerExDraw`.
//!
//! Reference: `reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp:
//! 3463-3651`. `NCB_REGISTER_CLASS(GdiPlus)` publishes one global class
//! object carrying ~150 `ENUM` constants plus the nested `NCB_SUBCLASS`
//! classes `PointF`, `RectF`, `Image`, `Matrix`, `Font` (C++ `FontInfo`),
//! `Appearance` and (blend2d only) `Path`. `NCB_SUBCLASS` attaches a class
//! as a member of the enclosing class object and does not publish it
//! globally (`reference/cpp/core/plugin/ncbind.hpp:1792-1799,1963-1990`), so
//! the port registers each nested class through the always-global
//! registration ABI, aliases the class object into `GdiPlus`, then deletes
//! the registration global.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::DetachedValue;
use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::bridge::scope_global;
use tjs::vm::runtime::object::{Dispatch, MemberFlags};
use tjs::vm::runtime::string::TjsString;

use crate::{CompatCtx, CompatError};

/// Generate one read-only static property per GDI+ constant.
macro_rules! gdiplus_constants {
    ($($name:ident = $value:expr;)*) => {
        // The getter identifiers mirror the TJS member names, which the
        // reference spells in CamelCase (`ENUM(...)` in
        // `reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp:3463`).
        #[allow(non_snake_case)]
        mod constants {
            use tjs::native_seam::{self, MemberFn};
            use tjs::vm::runtime::variant::Variant;

            pub(super) fn members() -> Vec<(&'static str, MemberFn)> {
                vec![
                    $(
                        (
                            stringify!($name),
                            native_seam::value(|_| Variant::Integer($value)),
                        ),
                    )*
                ]
            }
        }
    };
}

// The values match the blend2d enum definitions
// (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.hpp:65-262`),
// the backend the Linux/Android build uses
// (`reference/cpp/plugins/layerex_draw/CMakeLists.txt`).
gdiplus_constants! {
    Ok = 0;
    GenericError = 1;
    InvalidParameter = 2;
    OutOfMemory = 3;
    ObjectBusy = 4;
    InsufficientBuffer = 5;
    NotImplemented = 6;
    Win32Error = 7;
    WrongState = 8;
    Aborted = 9;
    FileNotFound = 10;
    ValueOverflow = 11;
    AccessDenied = 12;
    UnknownImageFormat = 13;
    FontFamilyNotFound = 14;
    FontStyleNotFound = 15;
    NotTrueTypeFont = 16;
    UnsupportedGdiplusVersion = 17;
    GdiplusNotInitialized = 18;
    PropertyNotFound = 19;
    PropertyNotSupported = 20;
    ProfileNotFound = 21;

    FontStyleRegular = 0;
    FontStyleBold = 1;
    FontStyleItalic = 2;
    FontStyleBoldItalic = 3;
    FontStyleUnderline = 4;
    FontStyleStrikeout = 8;

    BrushTypeSolidColor = 0;
    BrushTypeHatchFill = 1;
    BrushTypeTextureFill = 2;
    BrushTypePathGradient = 3;
    BrushTypeLinearGradient = 4;

    DashCapFlat = 0;
    DashCapRound = 2;
    DashCapTriangle = 3;

    DashStyleSolid = 0;
    DashStyleDash = 1;
    DashStyleDot = 2;
    DashStyleDashDot = 3;
    DashStyleDashDotDot = 4;

    HatchStyleHorizontal = 0;
    HatchStyleVertical = 1;
    HatchStyleForwardDiagonal = 2;
    HatchStyleBackwardDiagonal = 3;
    HatchStyleCross = 4;
    HatchStyleDiagonalCross = 5;
    HatchStyle05Percent = 6;
    HatchStyle10Percent = 7;
    HatchStyle20Percent = 8;
    HatchStyle25Percent = 9;
    HatchStyle30Percent = 10;
    HatchStyle40Percent = 11;
    HatchStyle50Percent = 12;
    HatchStyle60Percent = 13;
    HatchStyle70Percent = 14;
    HatchStyle75Percent = 15;
    HatchStyle80Percent = 16;
    HatchStyle90Percent = 17;
    HatchStyleLightDownwardDiagonal = 18;
    HatchStyleLightUpwardDiagonal = 19;
    HatchStyleDarkDownwardDiagonal = 20;
    HatchStyleDarkUpwardDiagonal = 21;
    HatchStyleWideDownwardDiagonal = 22;
    HatchStyleWideUpwardDiagonal = 23;
    HatchStyleLightVertical = 24;
    HatchStyleLightHorizontal = 25;
    HatchStyleNarrowVertical = 26;
    HatchStyleNarrowHorizontal = 27;
    HatchStyleDarkVertical = 28;
    HatchStyleDarkHorizontal = 29;
    HatchStyleDashedDownwardDiagonal = 30;
    HatchStyleDashedUpwardDiagonal = 31;
    HatchStyleDashedHorizontal = 32;
    HatchStyleDashedVertical = 33;
    HatchStyleSmallConfetti = 34;
    HatchStyleLargeConfetti = 35;
    HatchStyleZigZag = 36;
    HatchStyleWave = 37;
    HatchStyleDiagonalBrick = 38;
    HatchStyleHorizontalBrick = 39;
    HatchStyleWeave = 40;
    HatchStylePlaid = 41;
    HatchStyleDivot = 42;
    HatchStyleDottedGrid = 43;
    HatchStyleDottedDiamond = 44;
    HatchStyleShingle = 45;
    HatchStyleTrellis = 46;
    HatchStyleSphere = 47;
    HatchStyleSmallGrid = 48;
    HatchStyleSmallCheckerBoard = 49;
    HatchStyleLargeCheckerBoard = 50;
    HatchStyleOutlinedDiamond = 51;
    HatchStyleSolidDiamond = 52;
    HatchStyleTotal = 53;
    HatchStyleLargeGrid = 4;
    HatchStyleMin = 0;
    HatchStyleMax = 52;

    LinearGradientModeHorizontal = 0;
    LinearGradientModeVertical = 1;
    LinearGradientModeForwardDiagonal = 2;
    LinearGradientModeBackwardDiagonal = 3;

    LineCapFlat = 0;
    LineCapSquare = 1;
    LineCapRound = 2;
    LineCapTriangle = 3;
    LineCapNoAnchor = 16;
    LineCapSquareAnchor = 17;
    LineCapRoundAnchor = 18;
    LineCapDiamondAnchor = 19;
    LineCapArrowAnchor = 20;

    LineJoinMiter = 0;
    LineJoinBevel = 1;
    LineJoinRound = 2;
    LineJoinMiterClipped = 3;

    PenAlignmentCenter = 0;
    PenAlignmentInset = 1;

    WrapModeTile = 0;
    WrapModeTileFlipX = 1;
    WrapModeTileFlipY = 2;
    WrapModeTileFlipXY = 3;
    WrapModeClamp = 4;

    MatrixOrderPrepend = 0;
    MatrixOrderAppend = 1;

    ImageTypeUnknown = 0;
    ImageTypeBitmap = 1;
    ImageTypeMetafile = 2;

    RotateNoneFlipNone = 0;
    Rotate90FlipNone = 1;
    Rotate180FlipNone = 2;
    Rotate270FlipNone = 3;
    RotateNoneFlipX = 4;
    Rotate90FlipX = 5;
    Rotate180FlipX = 6;
    Rotate270FlipX = 7;
    RotateNoneFlipY = 6;
    Rotate90FlipY = 7;
    Rotate180FlipY = 4;
    Rotate270FlipY = 5;
    RotateNoneFlipXY = 2;
    Rotate90FlipXY = 3;
    Rotate180FlipXY = 0;
    Rotate270FlipXY = 1;

    SmoothingModeInvalid = -1;
    SmoothingModeDefault = 0;
    SmoothingModeHighSpeed = 1;
    SmoothingModeHighQuality = 2;
    SmoothingModeNone = 3;
    SmoothingModeAntiAlias = 4;

    TextRenderingHintSystemDefault = 0;
    TextRenderingHintSingleBitPerPixelGridFit = 1;
    TextRenderingHintSingleBitPerPixel = 2;
    TextRenderingHintAntiAliasGridFit = 3;
    TextRenderingHintAntiAlias = 4;
    TextRenderingHintClearTypeGridFit = 5;
}

/// Register the `GdiPlus` class object, its enum constants and its nested
/// classes.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // The nested classes are ordinary instance classes in the port.
    super::geom::register_classes(ctx)?;
    super::path::register_class(ctx)?;
    super::appearance::register_class(ctx)?;
    super::font::register_class(ctx)?;
    super::image::register_class(ctx)?;
    super::matrix::register_class(ctx)?;

    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    let raw = engine.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();
    // The registration ABI publishes a global for every class; these classes
    // are reachable only under `GdiPlus`.
    let global = match engine.global_object() {
        Ok(object) => Some(object),
        Err(error) => {
            log::warn!("compat.plugin: layerExDraw: the global object is unreachable: {error}");
            None
        }
    };
    let global_id = global
        .as_ref()
        .map(DetachedValue::raw_id)
        .unwrap_or(tjs::Tjs2ValueId::null());

    let mut table: Vec<(&'static str, MemberFn)> = vec![
        // `NCB_METHOD(addPrivateFont)` / `NCB_METHOD(getFontList)`
        // (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp:3639-3640`).
        (
            "addPrivateFont",
            native_seam::static_member(move |_class, arguments, _objthis| {
                super::font::add_private_font(raw, arguments)
            }),
        ),
        (
            "getFontList",
            native_seam::static_member(move |_class, arguments, _objthis| {
                super::font::get_font_list(raw, arguments)
            }),
        ),
    ];
    table.extend(constants::members());

    if let Some(scope) = scope_global(&globals) {
        // `Font` is registered as `FontInfo` because that is the C++ class name
        // (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp:3648`).
        // A nested class keeps no registration global.
        for (public, internal, keeps_global) in [
            ("PointF", "PointF", false),
            ("RectF", "RectF", false),
            ("Image", "Image", false),
            ("Matrix", "Matrix", false),
            ("Path", "Path", false),
            ("Appearance", "Appearance", false),
            ("Font", "FontInfo", false),
        ] {
            let name = TjsString::from(internal);
            if let Ok(value) = scope.prop_get(&name, MemberFlags::default(), None) {
                table.push((public, native_seam::value(move |_| value.clone())));
            }
            // The name is absent until a compiled script entry mirrors the
            // Rust classes, so a missing registration global is the wanted
            // state, not a failure.
            if !keeps_global
                && !global_id.is_null()
                && let Err(error) = ctx.delete_member(global_id, internal)
            {
                log::debug!(
                    "compat.plugin: layerExDraw: the `{internal}` registration global is absent: {error}"
                );
            }
        }
    }

    ctx.register_rust_class(NativeClass::new("GdiPlus", Rc::new(()), table, None))
}
