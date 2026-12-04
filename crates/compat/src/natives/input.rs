//! Input native classes: `Mouse`, `Key`, `Pad`.
//!
//! Behavioral reference: `crates/tvp-input/src/{lib.rs,mouse.rs,key.rs}`
//! and the reference `Pad` class (`reference/cpp/core/utils/PadIntf.cpp`).
//!
//! The input state is the generic L2 state
//! (`engine_api::InputState`) that the host attaches through
//! [`CompatServices::attach_input`](crate::CompatServices::attach_input) —
//! the TVP-specific parts (the VK code table, the click-sequence constants
//! and the `TVP_SS_*` flags) stay here.
//!
//! # Frame protocol
//!
//! The host owns the frame loop and feeds the L2 state from the L1 input
//! events:
//!
//! ```text
//! begin_input_frame                       // installs the TVP policy, clears per-frame data
//!   apply_input_event(event) ...          // pointer/button/key/wheel events
//! end_input_frame                         // commits held counters, frame += 1
//! ```
//!
//! `engine_api::InputState::begin_frame` clears the per-frame release
//! flags, the wheel accumulation, the released keys and `last_pressed`;
//! `engine_api::InputState::end_frame` bumps the held-frame counters and
//! advances the frame index. Both are driven by the host's per-frame body.
//!
//! # Host wiring
//!
//! The L1→L3 event path is [`crate::EventAdapter`]: `map` maps a
//! [`platform::PlatformEvent`] to a TJS-visible event and `dispatch` delivers
//! it. The input *state* side of that path is reachable through the inherent
//! methods on [`crate::EventAdapter`] defined below
//! ([`crate::EventAdapter::begin_input_frame`],
//! [`crate::EventAdapter::apply_input_event`],
//! [`crate::EventAdapter::end_input_frame`]). Applying an input event also
//! caches the pointer position and shift mask the mapping needs.
//!
//! # Script surface
//!
//! `Mouse.*`: `getCursorPos([obj])`, `getCursorX`, `getCursorY`,
//! `setCursorPos`, `getWheelRot`, `getWheelRotX/Y/Z`, `isVisible`,
//! `setVisible`, `getPressed`, `getReleased`, `getRepeat`, `getClickCount`.
//!
//! `Key.*`: `getPressed`, `getReleased`, `getRepeat` plus the `kXXX`
//! read-only key-code constants.
//!
//! `Pad`: the reference's read-only property stub (`text`, `fileName`,
//! `color`, `visible`, `title`, the font properties, `readOnly`, …); the
//! reference setters are accepted and ignored. `Pad` is the reference's
//! *text editor* placeholder (`reference/cpp/core/utils/PadIntf.cpp`); it is
//! not a gamepad class. Gamepad input reaches scripts as `VK_PAD*` keys in
//! the L2 [`InputState`], through `Key`/`System`.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::InputState;
use platform::{MouseButton, PhysicalKey, PlatformEvent};
use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::natives::tjsnum::tjs_string_to_integer;
use crate::{CompatCtx, CompatError};

use super::system::resolve;

// ---------------------------------------------------------------------------
// Mouse button indices (reference `enum tTVPMouseButton`, tvpinputdefs.h)
// ---------------------------------------------------------------------------

/// Left mouse button (`mbLeft`).
pub const MB_LEFT: usize = 0;
/// Right mouse button (`mbRight`).
pub const MB_RIGHT: usize = 1;
/// Middle mouse button (`mbMiddle`).
pub const MB_MIDDLE: usize = 2;
/// First extra button (`mbX1`).
pub const MB_X1: usize = 3;
/// Second extra button (`mbX2`).
pub const MB_X2: usize = 4;
/// The number of tracked mouse buttons.
pub const MOUSE_BUTTONS: usize = 5;

/// The Windows virtual-key code of a TVP mouse button (`VK_LBUTTON` …).
mod mouse_vk {
    /// `VK_LBUTTON` (`mbLeft`).
    pub const VK_LBUTTON: u32 = 0x01;
    /// `VK_RBUTTON` (`mbRight`).
    pub const VK_RBUTTON: u32 = 0x02;
    /// `VK_MBUTTON` (`mbMiddle`).
    pub const VK_MBUTTON: u32 = 0x04;
    /// `VK_XBUTTON1` (`mbX1`).
    pub const VK_XBUTTON1: u32 = 0x05;
    /// `VK_XBUTTON2` (`mbX2`).
    pub const VK_XBUTTON2: u32 = 0x06;
}

use mouse_vk::{VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2};

/// Map a Windows virtual-key code to the TVP button index
/// ([`MB_LEFT`]..[`MB_X2`]); `None` when `vk` is not a mouse-button code.
pub fn mouse_button_from_vk(vk: u32) -> Option<usize> {
    match vk {
        VK_LBUTTON => Some(MB_LEFT),
        VK_RBUTTON => Some(MB_RIGHT),
        VK_MBUTTON => Some(MB_MIDDLE),
        VK_XBUTTON1 => Some(MB_X1),
        VK_XBUTTON2 => Some(MB_X2),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Physical key <-> reference virtual-key code (`VK_*`)
// ---------------------------------------------------------------------------

/// The reference Windows virtual-key code a platform-neutral physical key
/// names, or `0` when the reference names no such key.
pub fn vk_from_physical(key: PhysicalKey) -> u32 {
    PHYSICAL_VK_TABLE
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map_or(0, |(_, vk)| *vk)
}

/// The physical key a reference virtual-key code names, or `None` for a code
/// the reference uses as a query pseudo-code (`VK_PADANY`) or a mouse button.
///
/// The generic modifier codes `VK_SHIFT`/`VK_CONTROL`/`VK_MENU` name either
/// side and are resolved by [`modifier_keys`]. The explicit side codes
/// (`VK_LSHIFT` … `VK_RMENU`) resolve to that side.
pub fn physical_from_vk(vk: u32) -> Option<PhysicalKey> {
    let side = match vk {
        VK_LSHIFT => Some(PhysicalKey::ShiftLeft),
        VK_RSHIFT => Some(PhysicalKey::ShiftRight),
        VK_LCONTROL => Some(PhysicalKey::ControlLeft),
        VK_RCONTROL => Some(PhysicalKey::ControlRight),
        VK_LMENU => Some(PhysicalKey::AltLeft),
        VK_RMENU => Some(PhysicalKey::AltRight),
        _ => None,
    };
    side.or_else(|| {
        PHYSICAL_VK_TABLE
            .iter()
            .find(|(_, value)| *value == vk)
            .map(|(key, _)| *key)
    })
}

/// The explicit side virtual-key codes (`VK_LSHIFT` … `VK_RMENU`).
const VK_LSHIFT: u32 = 0xA0;
const VK_RSHIFT: u32 = 0xA1;
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;

/// The physical keys a `vk` query against the generic modifier codes matches.
fn modifier_keys(vk: u32) -> Option<&'static [PhysicalKey]> {
    match vk {
        VK_SHIFT => Some(&[PhysicalKey::ShiftLeft, PhysicalKey::ShiftRight]),
        VK_CONTROL => Some(&[PhysicalKey::ControlLeft, PhysicalKey::ControlRight]),
        VK_MENU => Some(&[PhysicalKey::AltLeft, PhysicalKey::AltRight]),
        _ => None,
    }
}

/// The reference virtual-key code for a stored physical-key identity.
///
/// `index` is a [`PhysicalKey::index`] value; an identity with no named key
/// maps to `0`.
pub fn vk_from_index(index: u32) -> u32 {
    PHYSICAL_VK_TABLE
        .iter()
        .find(|(key, _)| key.index() == index)
        .map_or(0, |(_, vk)| *vk)
}

/// Physical key -> reference Windows virtual-key code.
///
/// The values are the codes the KiriKiri scripts compare against
/// (`system/window.tjs:119-193`), the C++ `VK_*` constants
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:180-198`) and the reference
/// platform's key conversion, which collapses the left/right modifiers onto the
/// generic codes (`reference/cpp/core/environ/cocos2d/CCKeyCodeConv.cpp:91-103`).
const PHYSICAL_VK_TABLE: &[(PhysicalKey, u32)] = &[
    (PhysicalKey::KeyA, 0x41),
    (PhysicalKey::KeyB, 0x42),
    (PhysicalKey::KeyC, 0x43),
    (PhysicalKey::KeyD, 0x44),
    (PhysicalKey::KeyE, 0x45),
    (PhysicalKey::KeyF, 0x46),
    (PhysicalKey::KeyG, 0x47),
    (PhysicalKey::KeyH, 0x48),
    (PhysicalKey::KeyI, 0x49),
    (PhysicalKey::KeyJ, 0x4A),
    (PhysicalKey::KeyK, 0x4B),
    (PhysicalKey::KeyL, 0x4C),
    (PhysicalKey::KeyM, 0x4D),
    (PhysicalKey::KeyN, 0x4E),
    (PhysicalKey::KeyO, 0x4F),
    (PhysicalKey::KeyP, 0x50),
    (PhysicalKey::KeyQ, 0x51),
    (PhysicalKey::KeyR, 0x52),
    (PhysicalKey::KeyS, 0x53),
    (PhysicalKey::KeyT, 0x54),
    (PhysicalKey::KeyU, 0x55),
    (PhysicalKey::KeyV, 0x56),
    (PhysicalKey::KeyW, 0x57),
    (PhysicalKey::KeyX, 0x58),
    (PhysicalKey::KeyY, 0x59),
    (PhysicalKey::KeyZ, 0x5A),
    (PhysicalKey::Digit0, 0x30),
    (PhysicalKey::Digit1, 0x31),
    (PhysicalKey::Digit2, 0x32),
    (PhysicalKey::Digit3, 0x33),
    (PhysicalKey::Digit4, 0x34),
    (PhysicalKey::Digit5, 0x35),
    (PhysicalKey::Digit6, 0x36),
    (PhysicalKey::Digit7, 0x37),
    (PhysicalKey::Digit8, 0x38),
    (PhysicalKey::Digit9, 0x39),
    (PhysicalKey::F1, 0x70),
    (PhysicalKey::F2, 0x71),
    (PhysicalKey::F3, 0x72),
    (PhysicalKey::F4, 0x73),
    (PhysicalKey::F5, 0x74),
    (PhysicalKey::F6, 0x75),
    (PhysicalKey::F7, 0x76),
    (PhysicalKey::F8, 0x77),
    (PhysicalKey::F9, 0x78),
    (PhysicalKey::F10, 0x79),
    (PhysicalKey::F11, 0x7A),
    (PhysicalKey::F12, 0x7B),
    (PhysicalKey::F13, 0x7C),
    (PhysicalKey::F14, 0x7D),
    (PhysicalKey::F15, 0x7E),
    (PhysicalKey::F16, 0x7F),
    (PhysicalKey::F17, 0x80),
    (PhysicalKey::F18, 0x81),
    (PhysicalKey::F19, 0x82),
    (PhysicalKey::F20, 0x83),
    (PhysicalKey::F21, 0x84),
    (PhysicalKey::F22, 0x85),
    (PhysicalKey::F23, 0x86),
    (PhysicalKey::F24, 0x87),
    (PhysicalKey::Backspace, 0x08),
    (PhysicalKey::Tab, 0x09),
    (PhysicalKey::Clear, 0x0C),
    (PhysicalKey::Enter, 0x0D),
    (PhysicalKey::NumpadEnter, 0x0D),
    (PhysicalKey::Escape, 0x1B),
    (PhysicalKey::Space, 0x20),
    (PhysicalKey::Delete, 0x2E),
    (PhysicalKey::Insert, 0x2D),
    (PhysicalKey::Home, 0x24),
    (PhysicalKey::End, 0x23),
    (PhysicalKey::PageUp, 0x21),
    (PhysicalKey::PageDown, 0x22),
    (PhysicalKey::ArrowUp, 0x26),
    (PhysicalKey::ArrowDown, 0x28),
    (PhysicalKey::ArrowLeft, 0x25),
    (PhysicalKey::ArrowRight, 0x27),
    (PhysicalKey::Select, 0x29),
    (PhysicalKey::Print, 0x2A),
    (PhysicalKey::Execute, 0x2B),
    (PhysicalKey::PrintScreen, 0x2C),
    (PhysicalKey::Help, 0x2F),
    (PhysicalKey::CapsLock, 0x14),
    (PhysicalKey::NumLock, 0x90),
    (PhysicalKey::ScrollLock, 0x91),
    (PhysicalKey::Pause, 0x13),
    (PhysicalKey::SuperLeft, 0x5B),
    (PhysicalKey::SuperRight, 0x5C),
    (PhysicalKey::ContextMenu, 0x5D),
    (PhysicalKey::Sleep, 0x5F),
    (PhysicalKey::ShiftLeft, 0x10),
    (PhysicalKey::ShiftRight, 0x10),
    (PhysicalKey::ControlLeft, 0x11),
    (PhysicalKey::ControlRight, 0x11),
    (PhysicalKey::AltLeft, 0x12),
    (PhysicalKey::AltRight, 0x12),
    (PhysicalKey::Numpad0, 0x60),
    (PhysicalKey::Numpad1, 0x61),
    (PhysicalKey::Numpad2, 0x62),
    (PhysicalKey::Numpad3, 0x63),
    (PhysicalKey::Numpad4, 0x64),
    (PhysicalKey::Numpad5, 0x65),
    (PhysicalKey::Numpad6, 0x66),
    (PhysicalKey::Numpad7, 0x67),
    (PhysicalKey::Numpad8, 0x68),
    (PhysicalKey::Numpad9, 0x69),
    (PhysicalKey::NumpadMultiply, 0x6A),
    (PhysicalKey::NumpadAdd, 0x6B),
    (PhysicalKey::NumpadSeparator, 0x6C),
    (PhysicalKey::NumpadSubtract, 0x6D),
    (PhysicalKey::NumpadDecimal, 0x6E),
    (PhysicalKey::NumpadDivide, 0x6F),
    (PhysicalKey::Backquote, 0xC0),
    (PhysicalKey::Backslash, 0xDC),
    (PhysicalKey::BracketLeft, 0xDB),
    (PhysicalKey::BracketRight, 0xDD),
    (PhysicalKey::Comma, 0xBC),
    (PhysicalKey::Period, 0xBE),
    (PhysicalKey::Semicolon, 0xBA),
    (PhysicalKey::Quote, 0xDE),
    (PhysicalKey::Minus, 0xBD),
    (PhysicalKey::Equal, 0xBB),
    (PhysicalKey::Slash, 0xBF),
    (PhysicalKey::IntlBackslash, 0xE2),
    (PhysicalKey::IntlRo, 0xC1),
    (PhysicalKey::IntlYen, 0xC2),
    (PhysicalKey::KanaMode, 0x15),
    (PhysicalKey::Hangul, 0x15),
    (PhysicalKey::Junja, 0x17),
    (PhysicalKey::Final, 0x18),
    (PhysicalKey::Hanja, 0x19),
    (PhysicalKey::Convert, 0x1C),
    (PhysicalKey::NonConvert, 0x1D),
    (PhysicalKey::Accept, 0x1E),
    (PhysicalKey::ModeChange, 0x1F),
    (PhysicalKey::ProcessKey, 0xE5),
    (PhysicalKey::BrowserBack, 0xA6),
    (PhysicalKey::BrowserForward, 0xA7),
    (PhysicalKey::BrowserRefresh, 0xA8),
    (PhysicalKey::BrowserStop, 0xA9),
    (PhysicalKey::BrowserSearch, 0xAA),
    (PhysicalKey::BrowserFavorites, 0xAB),
    (PhysicalKey::BrowserHome, 0xAC),
    (PhysicalKey::VolumeMute, 0xAD),
    (PhysicalKey::VolumeDown, 0xAE),
    (PhysicalKey::VolumeUp, 0xAF),
    (PhysicalKey::MediaTrackNext, 0xB0),
    (PhysicalKey::MediaTrackPrevious, 0xB1),
    (PhysicalKey::MediaStop, 0xB2),
    (PhysicalKey::MediaPlayPause, 0xB3),
    (PhysicalKey::LaunchMail, 0xB4),
    (PhysicalKey::MediaSelect, 0xB5),
    (PhysicalKey::LaunchApp1, 0xB6),
    (PhysicalKey::LaunchApp2, 0xB7),
];

// ---------------------------------------------------------------------------
// Gamepad virtual-key codes (reference `VK_PAD*`, tvpinputdefs.h)
// ---------------------------------------------------------------------------

/// Gamepad "left" code (`VK_PADLEFT`).
pub const VK_PADLEFT: u32 = 0x1B5;
/// Gamepad "up" code (`VK_PADUP`).
pub const VK_PADUP: u32 = 0x1B6;
/// Gamepad "right" code (`VK_PADRIGHT`).
pub const VK_PADRIGHT: u32 = 0x1B7;
/// Gamepad "down" code (`VK_PADDOWN`).
pub const VK_PADDOWN: u32 = 0x1B8;
/// Gamepad button 1 code (`VK_PAD1`).
pub const VK_PAD1: u32 = 0x1C0;
/// Gamepad button 2 code (`VK_PAD2`).
pub const VK_PAD2: u32 = 0x1C1;
/// Gamepad button 3 code (`VK_PAD3`).
pub const VK_PAD3: u32 = 0x1C2;
/// Gamepad button 4 code (`VK_PAD4`).
pub const VK_PAD4: u32 = 0x1C3;
/// Gamepad button 5 code (`VK_PAD5`).
pub const VK_PAD5: u32 = 0x1C4;
/// Gamepad button 6 code (`VK_PAD6`).
pub const VK_PAD6: u32 = 0x1C5;
/// Gamepad button 7 code (`VK_PAD7`).
pub const VK_PAD7: u32 = 0x1C6;
/// Gamepad button 8 code (`VK_PAD8`).
pub const VK_PAD8: u32 = 0x1C7;
/// Gamepad button 9 code (`VK_PAD9`).
pub const VK_PAD9: u32 = 0x1C8;
/// Gamepad button 10 code (`VK_PAD10`).
pub const VK_PAD10: u32 = 0x1C9;
/// "Any pad button held" pseudo-code (`VK_PADANY`).
pub const VK_PADANY: u32 = 0x1DF;

/// Every concrete pad button code (d-pad + pad buttons 1..10), in reference
/// order. [`VK_PADANY`] is a query pseudo-code, not a button.
pub const PAD_CODES: [u32; 14] = [
    VK_PADLEFT,
    VK_PADUP,
    VK_PADRIGHT,
    VK_PADDOWN,
    VK_PAD1,
    VK_PAD2,
    VK_PAD3,
    VK_PAD4,
    VK_PAD5,
    VK_PAD6,
    VK_PAD7,
    VK_PAD8,
    VK_PAD9,
    VK_PAD10,
];

/// The Windows virtual-key code of `VK_SHIFT`.
pub const VK_SHIFT: u32 = 0x10;
/// The Windows virtual-key code of `VK_CONTROL`.
pub const VK_CONTROL: u32 = 0x11;
/// The Windows virtual-key code of `VK_MENU` (Alt).
pub const VK_MENU: u32 = 0x12;

/// Reference `TVP_SS_*` shift-state flag bits (`tvpinputdefs.h`).
pub mod shift_state {
    /// Shift key held.
    pub const TVP_SS_SHIFT: u32 = 0x01;
    /// Alt/Menu key held.
    pub const TVP_SS_ALT: u32 = 0x02;
    /// Control key held.
    pub const TVP_SS_CTRL: u32 = 0x04;
    /// Left mouse button held.
    pub const TVP_SS_LEFT: u32 = 0x08;
    /// Right mouse button held.
    pub const TVP_SS_RIGHT: u32 = 0x10;
    /// Middle mouse button held.
    pub const TVP_SS_MIDDLE: u32 = 0x20;
}

use shift_state::{
    TVP_SS_ALT, TVP_SS_CTRL, TVP_SS_LEFT, TVP_SS_MIDDLE, TVP_SS_RIGHT, TVP_SS_SHIFT,
};

/// Frames within which a follow-up press counts as the next click of a
/// multi-click sequence (`Mouse.getClickCount`).
pub const MOUSE_CLICK_SEQUENCE_FRAMES: u64 = 30;
/// Maximum cursor movement (device pixels) between presses for them to stay
/// in one multi-click sequence.
pub const MOUSE_CLICK_MAX_MOVE: i32 = 4;

// ---------------------------------------------------------------------------
// TVP input semantics over the L2 state
// ---------------------------------------------------------------------------

/// The generic L2 mouse button for a TVP button index
/// ([`MB_LEFT`]..[`MB_X2`]); `None` for an out-of-range index.
pub fn mouse_button(index: usize) -> Option<MouseButton> {
    match index {
        MB_LEFT => Some(MouseButton::Left),
        MB_RIGHT => Some(MouseButton::Right),
        MB_MIDDLE => Some(MouseButton::Middle),
        MB_X1 => Some(MouseButton::Back),
        MB_X2 => Some(MouseButton::Forward),
        _ => None,
    }
}

/// Whether virtual-key `code` is held: mouse-button VKs resolve to the
/// generic mouse state, [`VK_PADANY`] is true while any pad button is held.
pub fn vk_pressed(state: &InputState, code: u32) -> bool {
    if let Some(index) = mouse_button_from_vk(code) {
        return mouse_button(index).is_some_and(|button| state.is_button_down(button));
    }
    if code == VK_PADANY {
        return PAD_CODES.iter().any(|&c| state.is_key_down(c));
    }
    if PAD_CODES.contains(&code) {
        return state.is_key_down(code);
    }
    if let Some(keys) = modifier_keys(code) {
        return keys.iter().any(|key| state.is_key_down(key.index()));
    }
    physical_from_vk(code).is_some_and(|key| state.is_key_down(key.index()))
}

/// Whether virtual-key `code` was released this frame (same mapping as
/// [`vk_pressed`]).
pub fn vk_released(state: &InputState, code: u32) -> bool {
    if let Some(index) = mouse_button_from_vk(code) {
        return mouse_button(index).is_some_and(|button| state.is_button_released(button));
    }
    if code == VK_PADANY {
        return PAD_CODES.iter().any(|&c| state.is_key_released(c));
    }
    if PAD_CODES.contains(&code) {
        return state.is_key_released(code);
    }
    if let Some(keys) = modifier_keys(code) {
        return keys.iter().any(|key| state.is_key_released(key.index()));
    }
    physical_from_vk(code).is_some_and(|key| state.is_key_released(key.index()))
}

/// Held-frame count for virtual-key `code` (`VK_PADANY` = longest pad).
pub fn vk_repeat(state: &InputState, code: u32) -> u32 {
    if let Some(index) = mouse_button_from_vk(code) {
        return mouse_button(index).map_or(0, |button| state.button_hold_frames(button));
    }
    if code == VK_PADANY {
        return PAD_CODES
            .iter()
            .map(|&c| state.key_hold_frames(c))
            .max()
            .unwrap_or(0);
    }
    if PAD_CODES.contains(&code) {
        return state.key_hold_frames(code);
    }
    if let Some(keys) = modifier_keys(code) {
        return keys
            .iter()
            .map(|key| state.key_hold_frames(key.index()))
            .max()
            .unwrap_or(0);
    }
    physical_from_vk(code).map_or(0, |key| state.key_hold_frames(key.index()))
}

/// The reference `TVP_SS_*` shift mask for the currently held state.
pub fn shift_flags(state: &InputState) -> u32 {
    let mut flags = 0;
    if vk_pressed(state, VK_SHIFT) {
        flags |= TVP_SS_SHIFT;
    }
    if vk_pressed(state, VK_MENU) {
        flags |= TVP_SS_ALT;
    }
    if vk_pressed(state, VK_CONTROL) {
        flags |= TVP_SS_CTRL;
    }
    if state.is_button_down(MouseButton::Left) {
        flags |= TVP_SS_LEFT;
    }
    if state.is_button_down(MouseButton::Right) {
        flags |= TVP_SS_RIGHT;
    }
    if state.is_button_down(MouseButton::Middle) {
        flags |= TVP_SS_MIDDLE;
    }
    flags
}

/// The reference `Mouse.getClickCount` value for TVP button `index`.
pub fn mouse_click_count(state: &InputState, index: usize) -> u32 {
    mouse_button(index).map_or(0, |button| state.button_click_count(button))
}

// ---------------------------------------------------------------------------
// Host-facing seam (see the module docs)
// ---------------------------------------------------------------------------

impl crate::EventAdapter {
    /// Clear the per-frame L2 input state and install the TVP click-sequence
    /// window. Call once at the top of the frame, before draining events.
    pub fn begin_input_frame(&self, ctx: &mut CompatCtx) {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        let services = unsafe { ctx.services() };
        if let Some(input) = services.input() {
            // SAFETY: `attach_input` guarantees the pointer stays valid while
            // the binding is installed.
            let input = unsafe { &mut *input };
            input.set_click_sequence(MOUSE_CLICK_SEQUENCE_FRAMES, MOUSE_CLICK_MAX_MOVE as f32);
            input.begin_frame();
        }
    }

    /// Apply one raw L1 platform event to the script-visible L2 input state
    /// and cache the pointer/shift the event mapping needs.
    pub fn apply_input_event(&mut self, ctx: &mut CompatCtx, event: &PlatformEvent) {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        let services = unsafe { ctx.services() };
        if let (Some(input), PlatformEvent::Input(raw)) = (services.input(), event) {
            // SAFETY: `attach_input` guarantees the pointer stays valid.
            let input = unsafe { &mut *input };
            input.apply(raw);
            self.cache_input_state(input);
        }
    }

    /// Commit the input frame: bump the held counters and advance the frame
    /// index. Call after draining events.
    pub fn end_input_frame(&self, ctx: &mut CompatCtx) {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        let services = unsafe { ctx.services() };
        if let Some(input) = services.input() {
            // SAFETY: `attach_input` guarantees the pointer stays valid.
            unsafe { &mut *input }.end_frame();
        }
    }
}

// ---------------------------------------------------------------------------
// `Key` key-code table (reference `VK_*` table, ScriptMgnIntf.cpp /
// tvpinputdefs.h)
// ---------------------------------------------------------------------------

/// Declare the `Key.kXXX` constant table: `($rname, "kName", value)` where
/// `$rname` names the constant and `value` is the Windows virtual-key code.
/// Generates the table from one source of truth.
macro_rules! key_code_table {
    ($(($rname:ident, $tjs:literal, $code:expr)),* $(,)?) => {
        /// The `Key` class key-code constants: TJS constant name → Windows
        /// virtual-key code, in declaration order.
        pub const KEY_CODE_TABLE: &[(&str, u32)] = &[ $(($tjs, $code)),* ];
    };
}

key_code_table! {
    // -- mouse buttons (VK_LBUTTON..VK_XBUTTON2) --------------------------
    (kLButton, "kLButton", 0x01),     // VK_LBUTTON
    (kRButton, "kRButton", 0x02),     // VK_RBUTTON
    (kCancel, "kCancel", 0x03),       // VK_CANCEL
    (kMButton, "kMButton", 0x04),     // VK_MBUTTON
    (kXButton1, "kXButton1", 0x05),   // VK_XBUTTON1
    (kXButton2, "kXButton2", 0x06),   // VK_XBUTTON2

    // -- navigation / control --------------------------------------------
    (kBack, "kBack", 0x08),           // VK_BACK
    (kTab, "kTab", 0x09),             // VK_TAB
    (kClear, "kClear", 0x0C),         // VK_CLEAR
    (kReturn, "kReturn", 0x0D),       // VK_RETURN
    (kShift, "kShift", 0x10),         // VK_SHIFT
    (kControl, "kControl", 0x11),     // VK_CONTROL
    (kMenu, "kMenu", 0x12),           // VK_MENU
    (kPause, "kPause", 0x13),         // VK_PAUSE
    (kCapital, "kCapital", 0x14),     // VK_CAPITAL
    (kKana, "kKana", 0x15),           // VK_KANA
    (kHangul, "kHangul", 0x15),       // VK_HANGUL
    (kJunja, "kJunja", 0x17),         // VK_JUNJA
    (kFinal, "kFinal", 0x18),         // VK_FINAL
    (kHanja, "kHanja", 0x19),         // VK_HANJA
    (kKanji, "kKanji", 0x19),         // VK_KANJI
    (kEscape, "kEscape", 0x1B),       // VK_ESCAPE
    (kConvert, "kConvert", 0x1C),     // VK_CONVERT
    (kNonConvert, "kNonConvert", 0x1D), // VK_NONCONVERT
    (kAccept, "kAccept", 0x1E),       // VK_ACCEPT
    (kModeChange, "kModeChange", 0x1F), // VK_MODECHANGE
    (kSpace, "kSpace", 0x20),         // VK_SPACE
    (kPrior, "kPrior", 0x21),         // VK_PRIOR
    (kNext, "kNext", 0x22),           // VK_NEXT
    (kEnd, "kEnd", 0x23),             // VK_END
    (kHome, "kHome", 0x24),           // VK_HOME
    (kLeft, "kLeft", 0x25),           // VK_LEFT
    (kUp, "kUp", 0x26),               // VK_UP
    (kRight, "kRight", 0x27),         // VK_RIGHT
    (kDown, "kDown", 0x28),           // VK_DOWN
    (kSelect, "kSelect", 0x29),       // VK_SELECT
    (kPrint, "kPrint", 0x2A),         // VK_PRINT
    (kExecute, "kExecute", 0x2B),     // VK_EXECUTE
    (kSnapshot, "kSnapshot", 0x2C),   // VK_SNAPSHOT
    (kInsert, "kInsert", 0x2D),       // VK_INSERT
    (kDelete, "kDelete", 0x2E),       // VK_DELETE
    (kHelp, "kHelp", 0x2F),           // VK_HELP

    // -- digits -----------------------------------------------------------
    (k0, "k0", 0x30),
    (k1, "k1", 0x31),
    (k2, "k2", 0x32),
    (k3, "k3", 0x33),
    (k4, "k4", 0x34),
    (k5, "k5", 0x35),
    (k6, "k6", 0x36),
    (k7, "k7", 0x37),
    (k8, "k8", 0x38),
    (k9, "k9", 0x39),

    // -- letters ----------------------------------------------------------
    (kA, "kA", 0x41),
    (kB, "kB", 0x42),
    (kC, "kC", 0x43),
    (kD, "kD", 0x44),
    (kE, "kE", 0x45),
    (kF, "kF", 0x46),
    (kG, "kG", 0x47),
    (kH, "kH", 0x48),
    (kI, "kI", 0x49),
    (kJ, "kJ", 0x4A),
    (kK, "kK", 0x4B),
    (kL, "kL", 0x4C),
    (kM, "kM", 0x4D),
    (kN, "kN", 0x4E),
    (kO, "kO", 0x4F),
    (kP, "kP", 0x50),
    (kQ, "kQ", 0x51),
    (kR, "kR", 0x52),
    (kS, "kS", 0x53),
    (kT, "kT", 0x54),
    (kU, "kU", 0x55),
    (kV, "kV", 0x56),
    (kW, "kW", 0x57),
    (kX, "kX", 0x58),
    (kY, "kY", 0x59),
    (kZ, "kZ", 0x5A),

    // -- Windows keys -----------------------------------------------------
    (kLWin, "kLWin", 0x5B),           // VK_LWIN
    (kRWin, "kRWin", 0x5C),           // VK_RWIN
    (kApps, "kApps", 0x5D),           // VK_APPS
    (kSleep, "kSleep", 0x5F),         // VK_SLEEP

    // -- numpad -----------------------------------------------------------
    (kNumPad0, "kNumPad0", 0x60),
    (kNumPad1, "kNumPad1", 0x61),
    (kNumPad2, "kNumPad2", 0x62),
    (kNumPad3, "kNumPad3", 0x63),
    (kNumPad4, "kNumPad4", 0x64),
    (kNumPad5, "kNumPad5", 0x65),
    (kNumPad6, "kNumPad6", 0x66),
    (kNumPad7, "kNumPad7", 0x67),
    (kNumPad8, "kNumPad8", 0x68),
    (kNumPad9, "kNumPad9", 0x69),
    (kMultiply, "kMultiply", 0x6A),
    (kAdd, "kAdd", 0x6B),
    (kSeparator, "kSeparator", 0x6C),
    (kSubtract, "kSubtract", 0x6D),
    (kDecimal, "kDecimal", 0x6E),
    (kDivide, "kDivide", 0x6F),

    // -- function keys ----------------------------------------------------
    (kF1, "kF1", 0x70),
    (kF2, "kF2", 0x71),
    (kF3, "kF3", 0x72),
    (kF4, "kF4", 0x73),
    (kF5, "kF5", 0x74),
    (kF6, "kF6", 0x75),
    (kF7, "kF7", 0x76),
    (kF8, "kF8", 0x77),
    (kF9, "kF9", 0x78),
    (kF10, "kF10", 0x79),
    (kF11, "kF11", 0x7A),
    (kF12, "kF12", 0x7B),
    (kF13, "kF13", 0x7C),
    (kF14, "kF14", 0x7D),
    (kF15, "kF15", 0x7E),
    (kF16, "kF16", 0x7F),
    (kF17, "kF17", 0x80),
    (kF18, "kF18", 0x81),
    (kF19, "kF19", 0x82),
    (kF20, "kF20", 0x83),
    (kF21, "kF21", 0x84),
    (kF22, "kF22", 0x85),
    (kF23, "kF23", 0x86),
    (kF24, "kF24", 0x87),

    (kNumLock, "kNumLock", 0x90),     // VK_NUMLOCK
    (kScroll, "kScroll", 0x91),       // VK_SCROLL

    // -- modifier keys ----------------------------------------------------
    (kLShift, "kLShift", 0xA0),       // VK_LSHIFT
    (kRShift, "kRShift", 0xA1),       // VK_RSHIFT
    (kLControl, "kLControl", 0xA2),   // VK_LCONTROL
    (kRControl, "kRControl", 0xA3),   // VK_RCONTROL
    (kLMenu, "kLMenu", 0xA4),         // VK_LMENU
    (kRMenu, "kRMenu", 0xA5),         // VK_RMENU

    // -- browser / media / launch keys ------------------------------------
    (kBrowserBack, "kBrowserBack", 0xA6),
    (kBrowserForward, "kBrowserForward", 0xA7),
    (kBrowserRefresh, "kBrowserRefresh", 0xA8),
    (kBrowserStop, "kBrowserStop", 0xA9),
    (kBrowserSearch, "kBrowserSearch", 0xAA),
    (kBrowserFavorites, "kBrowserFavorites", 0xAB),
    (kBrowserHome, "kBrowserHome", 0xAC),
    (kVolumeMute, "kVolumeMute", 0xAD),
    (kVolumeDown, "kVolumeDown", 0xAE),
    (kVolumeUp, "kVolumeUp", 0xAF),
    (kMediaNextTrack, "kMediaNextTrack", 0xB0),
    (kMediaPrevTrack, "kMediaPrevTrack", 0xB1),
    (kMediaStop, "kMediaStop", 0xB2),
    (kMediaPlayPause, "kMediaPlayPause", 0xB3),
    (kLaunchMail, "kLaunchMail", 0xB4),
    (kLaunchMediaSelect, "kLaunchMediaSelect", 0xB5),
    (kLaunchApp1, "kLaunchApp1", 0xB6),
    (kLaunchApp2, "kLaunchApp2", 0xB7),

    // -- OEM keys ---------------------------------------------------------
    (kOEM1, "kOEM1", 0xBA),
    (kOEMPlus, "kOEMPlus", 0xBB),
    (kOEMComma, "kOEMComma", 0xBC),
    (kOEMMinus, "kOEMMinus", 0xBD),
    (kOEMPeriod, "kOEMPeriod", 0xBE),
    (kOEM2, "kOEM2", 0xBF),
    (kOEM3, "kOEM3", 0xC0),
    (kOEM4, "kOEM4", 0xDB),
    (kOEM5, "kOEM5", 0xDC),
    (kOEM6, "kOEM6", 0xDD),
    (kOEM7, "kOEM7", 0xDE),
    (kOEM8, "kOEM8", 0xDF),

    // -- KiriKiri gamepad (VK_PAD*, tvpinputdefs.h) -----------------------
    (kPadLeft, "kPadLeft", 0x1B5),
    (kPadUp, "kPadUp", 0x1B6),
    (kPadRight, "kPadRight", 0x1B7),
    (kPadDown, "kPadDown", 0x1B8),
    (kPad1, "kPad1", 0x1C0),
    (kPad2, "kPad2", 0x1C1),
    (kPad3, "kPad3", 0x1C2),
    (kPad4, "kPad4", 0x1C3),
    (kPad5, "kPad5", 0x1C4),
    (kPad6, "kPad6", 0x1C5),
    (kPad7, "kPad7", 0x1C6),
    (kPad8, "kPad8", 0x1C7),
    (kPad9, "kPad9", 0x1C8),
    (kPad10, "kPad10", 0x1C9),
    (kPadAny, "kPadAny", 0x1DF),

    // -- IME / rare keys --------------------------------------------------
    (kProcessKey, "kProcessKey", 0xE5),
    (kAttn, "kAttn", 0xF6),
    (kCrsel, "kCrsel", 0xF7),
    (kExsel, "kExsel", 0xF8),
    (kEreof, "kEreof", 0xF9),
    (kPlay, "kPlay", 0xFA),
    (kZoom, "kZoom", 0xFB),
    (kNoName, "kNoName", 0xFC),
    (kPa1, "kPa1", 0xFD),
    (kOEMClear, "kOEMClear", 0xFE),
}

/// Coerce a TJS argument to a key code (negative/out-of-range never match).
fn key_code_arg(v: &Variant) -> u32 {
    loose_integer(v) as u32
}

/// Map a TJS argument to a TVP mouse-button index; `None` when out of range.
fn button_index(v: &Variant) -> Option<usize> {
    let b = loose_integer(v);
    if (0..MOUSE_BUTTONS as i64).contains(&b) {
        Some(b as usize)
    } else {
        None
    }
}

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The loose integer coercion the input members have always applied.
fn loose_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

/// The loose boolean coercion the input members have always applied.
fn loose_bool(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()) != 0,
        Variant::Void => false,
        Variant::Object(closure) if closure.is_null() => false,
        Variant::Object(_) | Variant::Octet(_) => true,
    }
}

/// The context a bound member call runs on.
fn bound_ctx(engine: *mut c_void, member: &str) -> Result<CompatCtx, ObjectError> {
    resolve(engine)
        .map(|resolved| resolved.ctx())
        .ok_or_else(|| engine_error(format!("{member}: compat context is not bound")))
}

/// The input state a bound member call reads.
fn bound_input(engine: *mut c_void, member: &str) -> Result<&'static InputState, ObjectError> {
    let ctx = bound_ctx(engine, member)?;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let ptr = unsafe { ctx.services() }
        .input()
        .ok_or_else(|| engine_error(format!("{member}: input state is not attached")))?;
    // SAFETY: `attach_input` guarantees the pointer stays valid while the
    // binding is installed.
    Ok(unsafe { &*ptr })
}

/// The first argument of a member that requires one.
fn require_argument<'a>(
    arguments: &'a [Variant],
    member: &str,
) -> Result<&'a Variant, ObjectError> {
    arguments
        .first()
        .ok_or_else(|| engine_error(format!("{member} requires 1 argument")))
}

// ---------------------------------------------------------------------------
// `Mouse` natives
// ---------------------------------------------------------------------------

fn mouse_get_cursor_pos(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let input = bound_input(engine, "Mouse.getCursorPos")?;
    let (px, py) = input.pointer();
    let (x, y) = (px.round() as i32, py.round() as i32);
    if let Some(Variant::Object(closure)) = arguments.first() {
        let Some(receiver) = closure.object() else {
            return Err(engine_error("Mouse.getCursorPos: cannot retain object"));
        };
        for (name, coordinate) in [("x", x), ("y", y)] {
            let name = TjsString::from(name);
            receiver
                .prop_set(
                    &name,
                    MemberFlags::ENSURE,
                    &Variant::Integer(i64::from(coordinate)),
                    Some(receiver.as_ref()),
                )
                .map_err(|error| engine_error(format!("Mouse.getCursorPos: {error}")))?;
        }
        Ok(Variant::Void)
    } else {
        Ok(Variant::String(TjsString::from(format!("{x},{y}"))))
    }
}

fn mouse_get_cursor_x(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let input = bound_input(engine, "Mouse.getCursorX")?;
    Ok(Variant::Integer(
        i64::from(input.pointer().0.round() as i32),
    ))
}

fn mouse_get_cursor_y(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let input = bound_input(engine, "Mouse.getCursorY")?;
    Ok(Variant::Integer(
        i64::from(input.pointer().1.round() as i32),
    ))
}

fn mouse_set_cursor_pos(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let read = || engine_error("Mouse.setCursorPos requires 2 arguments");
    let x = arguments.first().ok_or_else(read)?;
    let y = arguments.get(1).ok_or_else(read)?;
    let ctx = bound_ctx(engine, "Mouse.setCursorPos")?;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let ptr = unsafe { ctx.services() }
        .input()
        .ok_or_else(|| engine_error("Mouse.setCursorPos: input state is not attached"))?;
    // SAFETY: `attach_input` guarantees the pointer stays valid for the
    // binding's lifetime.
    let input = unsafe { &mut *ptr };
    input.warp_pointer(
        loose_integer(x) as i32 as f32,
        loose_integer(y) as i32 as f32,
    );
    Ok(Variant::Void)
}

fn mouse_get_wheel_rot(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let input = bound_input(engine, "Mouse.getWheelRot")?;
    Ok(Variant::Integer(i64::from(input.wheel().round() as i32)))
}

fn mouse_get_wheel_rot_x(engine: *mut c_void) -> Result<Variant, ObjectError> {
    bound_input(engine, "Mouse.getWheelRotX")?;
    Ok(Variant::Integer(0))
}

fn mouse_get_wheel_rot_y(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let input = bound_input(engine, "Mouse.getWheelRotY")?;
    Ok(Variant::Integer(i64::from(input.wheel().round() as i32)))
}

fn mouse_get_wheel_rot_z(engine: *mut c_void) -> Result<Variant, ObjectError> {
    bound_input(engine, "Mouse.getWheelRotZ")?;
    Ok(Variant::Integer(0))
}

fn mouse_is_visible(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let input = bound_input(engine, "Mouse.isVisible")?;
    Ok(Variant::Integer(i64::from(input.pointer_visible)))
}

fn mouse_set_visible(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Mouse.setVisible")?;
    let visible = loose_bool(value);
    let ctx = bound_ctx(engine, "Mouse.setVisible")?;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let ptr = unsafe { ctx.services() }
        .input()
        .ok_or_else(|| engine_error("Mouse.setVisible: input state is not attached"))?;
    // SAFETY: `attach_input` guarantees the pointer stays valid.
    unsafe { &mut *ptr }.pointer_visible = visible;
    Ok(Variant::Void)
}

fn mouse_get_pressed(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Mouse.getPressed")?;
    let input = bound_input(engine, "Mouse.getPressed")?;
    let pressed = button_index(value)
        .and_then(mouse_button)
        .is_some_and(|button| input.is_button_down(button));
    Ok(Variant::Integer(i64::from(pressed)))
}

fn mouse_get_released(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Mouse.getReleased")?;
    let input = bound_input(engine, "Mouse.getReleased")?;
    let released = button_index(value)
        .and_then(mouse_button)
        .is_some_and(|button| input.is_button_released(button));
    Ok(Variant::Integer(i64::from(released)))
}

fn mouse_get_repeat(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Mouse.getRepeat")?;
    let input = bound_input(engine, "Mouse.getRepeat")?;
    let repeat = button_index(value)
        .and_then(mouse_button)
        .map_or(0, |button| input.button_hold_frames(button));
    Ok(Variant::Integer(i64::from(repeat)))
}

fn mouse_get_click_count(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Mouse.getClickCount")?;
    let input = bound_input(engine, "Mouse.getClickCount")?;
    let count = button_index(value).map_or(0, |index| mouse_click_count(input, index));
    Ok(Variant::Integer(i64::from(count)))
}

/// The one class object and member table the `Mouse` class publishes.
fn mouse_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "getCursorPos",
            native_seam::static_member(move |_class, arguments, _objthis| {
                mouse_get_cursor_pos(engine, arguments)
            }),
        ),
        (
            "getCursorX",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                mouse_get_cursor_x(engine)
            }),
        ),
        (
            "getCursorY",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                mouse_get_cursor_y(engine)
            }),
        ),
        (
            "setCursorPos",
            native_seam::static_member(move |_class, arguments, _objthis| {
                mouse_set_cursor_pos(engine, arguments)
            }),
        ),
        (
            "getWheelRot",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                mouse_get_wheel_rot(engine)
            }),
        ),
        (
            "getWheelRotX",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                mouse_get_wheel_rot_x(engine)
            }),
        ),
        (
            "getWheelRotY",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                mouse_get_wheel_rot_y(engine)
            }),
        ),
        (
            "getWheelRotZ",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                mouse_get_wheel_rot_z(engine)
            }),
        ),
        (
            "isVisible",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                mouse_is_visible(engine)
            }),
        ),
        (
            "setVisible",
            native_seam::static_member(move |_class, arguments, _objthis| {
                mouse_set_visible(engine, arguments)
            }),
        ),
        (
            "getPressed",
            native_seam::static_member(move |_class, arguments, _objthis| {
                mouse_get_pressed(engine, arguments)
            }),
        ),
        (
            "getReleased",
            native_seam::static_member(move |_class, arguments, _objthis| {
                mouse_get_released(engine, arguments)
            }),
        ),
        (
            "getRepeat",
            native_seam::static_member(move |_class, arguments, _objthis| {
                mouse_get_repeat(engine, arguments)
            }),
        ),
        (
            "getClickCount",
            native_seam::static_member(move |_class, arguments, _objthis| {
                mouse_get_click_count(engine, arguments)
            }),
        ),
    ];
    NativeClass::new("Mouse", Rc::new(()), table, None)
}

// ---------------------------------------------------------------------------
// `Key` natives
// ---------------------------------------------------------------------------

fn key_get_pressed(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Key.getPressed")?;
    let input = bound_input(engine, "Key.getPressed")?;
    Ok(Variant::Integer(i64::from(vk_pressed(
        input,
        key_code_arg(value),
    ))))
}

fn key_get_released(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Key.getReleased")?;
    let input = bound_input(engine, "Key.getReleased")?;
    Ok(Variant::Integer(i64::from(vk_released(
        input,
        key_code_arg(value),
    ))))
}

fn key_get_repeat(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = require_argument(arguments, "Key.getRepeat")?;
    let input = bound_input(engine, "Key.getRepeat")?;
    Ok(Variant::Integer(i64::from(vk_repeat(
        input,
        key_code_arg(value),
    ))))
}

/// The constant member named by the key-code table.
fn key_code_member(name: &'static str) -> MemberFn {
    let (_, code) = KEY_CODE_TABLE
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .expect("the member table names a declared key constant");
    let code = *code;
    native_seam::value(move |_class| Variant::Integer(i64::from(code)))
}

/// The one class object and member table the `Key` class publishes.
fn key_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("kLButton", key_code_member("kLButton")),
        ("kRButton", key_code_member("kRButton")),
        ("kCancel", key_code_member("kCancel")),
        ("kMButton", key_code_member("kMButton")),
        ("kXButton1", key_code_member("kXButton1")),
        ("kXButton2", key_code_member("kXButton2")),
        ("kBack", key_code_member("kBack")),
        ("kTab", key_code_member("kTab")),
        ("kClear", key_code_member("kClear")),
        ("kReturn", key_code_member("kReturn")),
        ("kShift", key_code_member("kShift")),
        ("kControl", key_code_member("kControl")),
        ("kMenu", key_code_member("kMenu")),
        ("kPause", key_code_member("kPause")),
        ("kCapital", key_code_member("kCapital")),
        ("kKana", key_code_member("kKana")),
        ("kHangul", key_code_member("kHangul")),
        ("kJunja", key_code_member("kJunja")),
        ("kFinal", key_code_member("kFinal")),
        ("kHanja", key_code_member("kHanja")),
        ("kKanji", key_code_member("kKanji")),
        ("kEscape", key_code_member("kEscape")),
        ("kConvert", key_code_member("kConvert")),
        ("kNonConvert", key_code_member("kNonConvert")),
        ("kAccept", key_code_member("kAccept")),
        ("kModeChange", key_code_member("kModeChange")),
        ("kSpace", key_code_member("kSpace")),
        ("kPrior", key_code_member("kPrior")),
        ("kNext", key_code_member("kNext")),
        ("kEnd", key_code_member("kEnd")),
        ("kHome", key_code_member("kHome")),
        ("kLeft", key_code_member("kLeft")),
        ("kUp", key_code_member("kUp")),
        ("kRight", key_code_member("kRight")),
        ("kDown", key_code_member("kDown")),
        ("kSelect", key_code_member("kSelect")),
        ("kPrint", key_code_member("kPrint")),
        ("kExecute", key_code_member("kExecute")),
        ("kSnapshot", key_code_member("kSnapshot")),
        ("kInsert", key_code_member("kInsert")),
        ("kDelete", key_code_member("kDelete")),
        ("kHelp", key_code_member("kHelp")),
        ("k0", key_code_member("k0")),
        ("k1", key_code_member("k1")),
        ("k2", key_code_member("k2")),
        ("k3", key_code_member("k3")),
        ("k4", key_code_member("k4")),
        ("k5", key_code_member("k5")),
        ("k6", key_code_member("k6")),
        ("k7", key_code_member("k7")),
        ("k8", key_code_member("k8")),
        ("k9", key_code_member("k9")),
        ("kA", key_code_member("kA")),
        ("kB", key_code_member("kB")),
        ("kC", key_code_member("kC")),
        ("kD", key_code_member("kD")),
        ("kE", key_code_member("kE")),
        ("kF", key_code_member("kF")),
        ("kG", key_code_member("kG")),
        ("kH", key_code_member("kH")),
        ("kI", key_code_member("kI")),
        ("kJ", key_code_member("kJ")),
        ("kK", key_code_member("kK")),
        ("kL", key_code_member("kL")),
        ("kM", key_code_member("kM")),
        ("kN", key_code_member("kN")),
        ("kO", key_code_member("kO")),
        ("kP", key_code_member("kP")),
        ("kQ", key_code_member("kQ")),
        ("kR", key_code_member("kR")),
        ("kS", key_code_member("kS")),
        ("kT", key_code_member("kT")),
        ("kU", key_code_member("kU")),
        ("kV", key_code_member("kV")),
        ("kW", key_code_member("kW")),
        ("kX", key_code_member("kX")),
        ("kY", key_code_member("kY")),
        ("kZ", key_code_member("kZ")),
        ("kLWin", key_code_member("kLWin")),
        ("kRWin", key_code_member("kRWin")),
        ("kApps", key_code_member("kApps")),
        ("kSleep", key_code_member("kSleep")),
        ("kNumPad0", key_code_member("kNumPad0")),
        ("kNumPad1", key_code_member("kNumPad1")),
        ("kNumPad2", key_code_member("kNumPad2")),
        ("kNumPad3", key_code_member("kNumPad3")),
        ("kNumPad4", key_code_member("kNumPad4")),
        ("kNumPad5", key_code_member("kNumPad5")),
        ("kNumPad6", key_code_member("kNumPad6")),
        ("kNumPad7", key_code_member("kNumPad7")),
        ("kNumPad8", key_code_member("kNumPad8")),
        ("kNumPad9", key_code_member("kNumPad9")),
        ("kMultiply", key_code_member("kMultiply")),
        ("kAdd", key_code_member("kAdd")),
        ("kSeparator", key_code_member("kSeparator")),
        ("kSubtract", key_code_member("kSubtract")),
        ("kDecimal", key_code_member("kDecimal")),
        ("kDivide", key_code_member("kDivide")),
        ("kF1", key_code_member("kF1")),
        ("kF2", key_code_member("kF2")),
        ("kF3", key_code_member("kF3")),
        ("kF4", key_code_member("kF4")),
        ("kF5", key_code_member("kF5")),
        ("kF6", key_code_member("kF6")),
        ("kF7", key_code_member("kF7")),
        ("kF8", key_code_member("kF8")),
        ("kF9", key_code_member("kF9")),
        ("kF10", key_code_member("kF10")),
        ("kF11", key_code_member("kF11")),
        ("kF12", key_code_member("kF12")),
        ("kF13", key_code_member("kF13")),
        ("kF14", key_code_member("kF14")),
        ("kF15", key_code_member("kF15")),
        ("kF16", key_code_member("kF16")),
        ("kF17", key_code_member("kF17")),
        ("kF18", key_code_member("kF18")),
        ("kF19", key_code_member("kF19")),
        ("kF20", key_code_member("kF20")),
        ("kF21", key_code_member("kF21")),
        ("kF22", key_code_member("kF22")),
        ("kF23", key_code_member("kF23")),
        ("kF24", key_code_member("kF24")),
        ("kNumLock", key_code_member("kNumLock")),
        ("kScroll", key_code_member("kScroll")),
        ("kLShift", key_code_member("kLShift")),
        ("kRShift", key_code_member("kRShift")),
        ("kLControl", key_code_member("kLControl")),
        ("kRControl", key_code_member("kRControl")),
        ("kLMenu", key_code_member("kLMenu")),
        ("kRMenu", key_code_member("kRMenu")),
        ("kBrowserBack", key_code_member("kBrowserBack")),
        ("kBrowserForward", key_code_member("kBrowserForward")),
        ("kBrowserRefresh", key_code_member("kBrowserRefresh")),
        ("kBrowserStop", key_code_member("kBrowserStop")),
        ("kBrowserSearch", key_code_member("kBrowserSearch")),
        ("kBrowserFavorites", key_code_member("kBrowserFavorites")),
        ("kBrowserHome", key_code_member("kBrowserHome")),
        ("kVolumeMute", key_code_member("kVolumeMute")),
        ("kVolumeDown", key_code_member("kVolumeDown")),
        ("kVolumeUp", key_code_member("kVolumeUp")),
        ("kMediaNextTrack", key_code_member("kMediaNextTrack")),
        ("kMediaPrevTrack", key_code_member("kMediaPrevTrack")),
        ("kMediaStop", key_code_member("kMediaStop")),
        ("kMediaPlayPause", key_code_member("kMediaPlayPause")),
        ("kLaunchMail", key_code_member("kLaunchMail")),
        ("kLaunchMediaSelect", key_code_member("kLaunchMediaSelect")),
        ("kLaunchApp1", key_code_member("kLaunchApp1")),
        ("kLaunchApp2", key_code_member("kLaunchApp2")),
        ("kOEM1", key_code_member("kOEM1")),
        ("kOEMPlus", key_code_member("kOEMPlus")),
        ("kOEMComma", key_code_member("kOEMComma")),
        ("kOEMMinus", key_code_member("kOEMMinus")),
        ("kOEMPeriod", key_code_member("kOEMPeriod")),
        ("kOEM2", key_code_member("kOEM2")),
        ("kOEM3", key_code_member("kOEM3")),
        ("kOEM4", key_code_member("kOEM4")),
        ("kOEM5", key_code_member("kOEM5")),
        ("kOEM6", key_code_member("kOEM6")),
        ("kOEM7", key_code_member("kOEM7")),
        ("kOEM8", key_code_member("kOEM8")),
        ("kPadLeft", key_code_member("kPadLeft")),
        ("kPadUp", key_code_member("kPadUp")),
        ("kPadRight", key_code_member("kPadRight")),
        ("kPadDown", key_code_member("kPadDown")),
        ("kPad1", key_code_member("kPad1")),
        ("kPad2", key_code_member("kPad2")),
        ("kPad3", key_code_member("kPad3")),
        ("kPad4", key_code_member("kPad4")),
        ("kPad5", key_code_member("kPad5")),
        ("kPad6", key_code_member("kPad6")),
        ("kPad7", key_code_member("kPad7")),
        ("kPad8", key_code_member("kPad8")),
        ("kPad9", key_code_member("kPad9")),
        ("kPad10", key_code_member("kPad10")),
        ("kPadAny", key_code_member("kPadAny")),
        ("kProcessKey", key_code_member("kProcessKey")),
        ("kAttn", key_code_member("kAttn")),
        ("kCrsel", key_code_member("kCrsel")),
        ("kExsel", key_code_member("kExsel")),
        ("kEreof", key_code_member("kEreof")),
        ("kPlay", key_code_member("kPlay")),
        ("kZoom", key_code_member("kZoom")),
        ("kNoName", key_code_member("kNoName")),
        ("kPa1", key_code_member("kPa1")),
        ("kOEMClear", key_code_member("kOEMClear")),
        (
            "getPressed",
            native_seam::static_member(move |_class, arguments, _objthis| {
                key_get_pressed(engine, arguments)
            }),
        ),
        (
            "getReleased",
            native_seam::static_member(move |_class, arguments, _objthis| {
                key_get_released(engine, arguments)
            }),
        ),
        (
            "getRepeat",
            native_seam::static_member(move |_class, arguments, _objthis| {
                key_get_repeat(engine, arguments)
            }),
        ),
    ];
    NativeClass::new("Key", Rc::new(()), table, None)
}

// ---------------------------------------------------------------------------
// `Pad` natives (reference read-only property stub)
// ---------------------------------------------------------------------------

/// Per-object `Pad` payload: the reference's fixed, read-only values.
struct PadState {
    text: String,
    file_name: String,
    color: i64,
    visible: bool,
    title: String,
    font_color: i64,
    font_height: i64,
    font_size: i64,
    font_bold: bool,
    font_italic: bool,
    font_underline: bool,
    font_strike_out: bool,
    font_face: String,
    read_only: bool,
    word_wrap: bool,
    opacity: i64,
    show_status_bar: bool,
    show_scroll_bars: bool,
    status_text: String,
    border_style: i64,
    width: i64,
    height: i64,
    top: i64,
    left: i64,
}

impl Default for PadState {
    /// The values a new `Pad` instance starts with.
    fn default() -> Self {
        Self {
            text: String::new(),
            file_name: String::new(),
            color: 0,
            visible: false,
            title: String::new(),
            font_color: 0,
            font_height: 10,
            font_size: 10,
            font_bold: false,
            font_italic: false,
            font_underline: false,
            font_strike_out: false,
            font_face: String::new(),
            read_only: true,
            word_wrap: false,
            opacity: 255,
            show_status_bar: false,
            show_scroll_bars: false,
            status_text: String::new(),
            border_style: 0,
            width: 100,
            height: 100,
            top: 0,
            left: 0,
        }
    }
}

/// One member of the `Pad` table.
type PadMember = (&'static str, MemberFn);

/// The write every `Pad` property accepts and ignores.
fn ignored_set() -> fn(&mut PadState, &Variant) -> Result<Variant, ObjectError> {
    |_state, _value| Ok(Variant::Void)
}

fn pad_text(field: fn(&PadState) -> &str) -> MemberFn {
    native_seam::property(
        move |state: &PadState| Ok(Variant::String(TjsString::from(field(state)))),
        Some(ignored_set()),
        class_only,
    )
}

fn pad_integer(field: fn(&PadState) -> i64) -> MemberFn {
    native_seam::property(
        move |state: &PadState| Ok(Variant::Integer(field(state))),
        Some(ignored_set()),
        class_only,
    )
}

fn pad_bool(field: fn(&PadState) -> bool) -> MemberFn {
    native_seam::property(
        move |state: &PadState| Ok(Variant::Integer(i64::from(field(state)))),
        Some(ignored_set()),
        class_only,
    )
}

/// The one class object and member table the `Pad` class publishes.
fn pad_class() -> Rc<NativeClass> {
    let table: Vec<PadMember> = vec![
        (
            "Pad",
            native_seam::instance(|_state: &mut PadState, _arguments, _objthis| Ok(Variant::Void)),
        ),
        ("text", pad_text(|state| &state.text)),
        ("fileName", pad_text(|state| &state.file_name)),
        ("color", pad_integer(|state| state.color)),
        ("visible", pad_bool(|state| state.visible)),
        ("title", pad_text(|state| &state.title)),
        ("fontColor", pad_integer(|state| state.font_color)),
        ("fontHeight", pad_integer(|state| state.font_height)),
        ("fontSize", pad_integer(|state| state.font_size)),
        ("fontBold", pad_bool(|state| state.font_bold)),
        ("fontItalic", pad_bool(|state| state.font_italic)),
        ("fontUnderline", pad_bool(|state| state.font_underline)),
        ("fontStrikeOut", pad_bool(|state| state.font_strike_out)),
        ("fontFace", pad_text(|state| &state.font_face)),
        ("readOnly", pad_bool(|state| state.read_only)),
        ("wordWrap", pad_bool(|state| state.word_wrap)),
        ("opacity", pad_integer(|state| state.opacity)),
        ("showStatusBar", pad_bool(|state| state.show_status_bar)),
        ("showScrollBars", pad_bool(|state| state.show_scroll_bars)),
        ("statusText", pad_text(|state| &state.status_text)),
        ("borderStyle", pad_integer(|state| state.border_style)),
        ("width", pad_integer(|state| state.width)),
        ("height", pad_integer(|state| state.height)),
        ("top", pad_integer(|state| state.top)),
        ("left", pad_integer(|state| state.left)),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "Pad",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance: Rc<dyn Dispatch> = NativeInstance::new(class, "Pad", PadState::default());
            native_seam::class_named_constructor(class, &instance, |_arguments| {
                Ok(PadState::default())
            })?;
            Ok(Variant::Object(Closure::bound(instance)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance: Rc<NativeInstance<PadState>> =
            NativeInstance::new(class, "Pad", PadState::default());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the input classes: `Mouse`, `Key` and `Pad`.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(mouse_class(engine))?;
    ctx.register_rust_class(key_class(engine))?;
    ctx.register_rust_class(pad_class())
}

// ---------------------------------------------------------------------------
// Unit tests for the TVP input helpers (no VM needed)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_lookup_resolves_mouse_and_pad_any() {
        let mut state = InputState::new();
        state.begin_frame();
        state.set_button(MouseButton::Left, true);
        state.set_key(VK_PAD1, true);
        state.set_key(VK_PADUP, true);
        state.end_frame();

        assert!(vk_pressed(&state, VK_LBUTTON));
        assert!(!vk_pressed(&state, VK_RBUTTON));
        assert!(vk_pressed(&state, VK_PADANY));
        assert_eq!(vk_repeat(&state, VK_PADANY), 1);
        assert!(shift_flags(&state) & TVP_SS_LEFT != 0);
    }

    #[test]
    fn physical_keys_map_to_the_reference_vk_families() {
        // reference/cpp/core/base/ScriptMgnIntf.cpp:180-198
        // reference/cpp/core/environ/cocos2d/CCKeyCodeConv.cpp:33-160
        for (key, vk) in [
            (PhysicalKey::Enter, 0x0D),
            (PhysicalKey::NumpadEnter, 0x0D),
            (PhysicalKey::Escape, 0x1B),
            (PhysicalKey::KeyA, 0x41),
            (PhysicalKey::KeyZ, 0x5A),
            (PhysicalKey::Digit5, 0x35),
            (PhysicalKey::F1, 0x70),
            (PhysicalKey::F12, 0x7B),
            (PhysicalKey::F24, 0x87),
            (PhysicalKey::ArrowUp, 0x26),
            (PhysicalKey::PageDown, 0x22),
            (PhysicalKey::Space, 0x20),
            (PhysicalKey::Numpad5, 0x65),
            (PhysicalKey::NumpadMultiply, 0x6A),
            (PhysicalKey::Semicolon, 0xBA),
            (PhysicalKey::Slash, 0xBF),
            (PhysicalKey::Backquote, 0xC0),
            (PhysicalKey::ShiftLeft, 0x10),
            (PhysicalKey::ShiftRight, 0x10),
            (PhysicalKey::ControlLeft, 0x11),
            (PhysicalKey::AltRight, 0x12),
            (PhysicalKey::SuperLeft, 0x5B),
            (PhysicalKey::ContextMenu, 0x5D),
        ] {
            assert_eq!(vk_from_physical(key), vk, "{key:?}");
        }
    }

    #[test]
    fn vk_queries_resolve_the_physical_keys_that_are_held() {
        // reference/cpp/core/base/ScriptMgnIntf.cpp:180-198
        let mut state = InputState::new();
        state.begin_frame();
        state.set_key(PhysicalKey::KeyA.index(), true);
        state.set_key(PhysicalKey::ShiftRight.index(), true);
        state.set_key(VK_PAD1, true);
        state.end_frame();

        assert!(vk_pressed(&state, 0x41));
        assert!(vk_pressed(&state, VK_SHIFT));
        assert!(vk_pressed(&state, VK_RSHIFT));
        assert!(!vk_pressed(&state, VK_LSHIFT));
        assert!(vk_pressed(&state, VK_PAD1));
        assert!(vk_pressed(&state, VK_PADANY));
        assert!(shift_flags(&state) & TVP_SS_SHIFT != 0);
        assert_eq!(vk_from_index(PhysicalKey::KeyA.index()), 0x41);
    }

    #[test]
    fn unknown_codes_are_false_not_errors() {
        let state = InputState::new();
        assert!(!vk_pressed(&state, 0x9999));
        assert!(!vk_released(&state, 0x9999));
        assert_eq!(vk_repeat(&state, 0x9999), 0);
        assert_eq!(mouse_click_count(&state, 99), 0);
    }

    #[test]
    fn key_code_table_has_reference_values() {
        let find = |name: &str| {
            KEY_CODE_TABLE
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, code)| *code)
        };
        assert_eq!(find("kReturn"), Some(0x0D));
        assert_eq!(find("kLButton"), Some(0x01));
        assert_eq!(find("kPadAny"), Some(0x1DF));
        assert_eq!(find("kNoSuchKey"), None);
    }

    #[test]
    fn mouse_button_indices_map_to_platform_buttons() {
        for index in 0..MOUSE_BUTTONS {
            assert!(mouse_button(index).is_some(), "index {index} is not mapped");
        }
        assert!(mouse_button(MOUSE_BUTTONS).is_none());
    }

    #[test]
    fn tvp_policy_drives_the_generic_click_sequence() {
        let mut state = InputState::new();
        state.set_click_sequence(MOUSE_CLICK_SEQUENCE_FRAMES, MOUSE_CLICK_MAX_MOVE as f32);
        state.begin_frame();
        state.set_pointer(10.0, 10.0);
        state.set_button(MouseButton::Left, true);
        state.end_frame();
        assert_eq!(mouse_click_count(&state, MB_LEFT), 1);

        state.begin_frame();
        state.set_button(MouseButton::Left, false);
        state.set_button(MouseButton::Left, true);
        state.end_frame();
        assert_eq!(mouse_click_count(&state, MB_LEFT), 2);
    }
}
