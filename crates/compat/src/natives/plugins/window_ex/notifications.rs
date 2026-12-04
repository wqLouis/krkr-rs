//! The Win32 message-name/number table behind `Window._Notifications` and
//! `Window.getNotificationNum` / `Window.getNotificationName`.
//!
//! The reference builds this dictionary lazily from the `WM(...)` macro list
//! in `windowEx.cpp` (`windowEx.cpp:800-871`). The macro stringizes the bare
//! token with `#key` (`windowEx.cpp:801`), so the dictionary keys carry no
//! `WM_` prefix: `WM(NULL)` writes `"NULL" => 0` and `0 => "NULL"`. We keep
//! the same ordered table so the reverse lookup resolves duplicate values
//! (`KEYFIRST`/`KEYDOWN`, `MOUSEFIRST`/`MOUSEMOVE`, ...) to the *last* name
//! the table holds, and the dictionary is built from the same source.

use std::rc::Rc;

use tjs::vm::runtime::dictionary::Dictionary;
use tjs::vm::runtime::object::{Dispatch, MemberFlags};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;
use tjs::{RetainedValue, Tjs2Engine};

/// `(name, value)` in reference order. Later entries with the same value win
/// the reverse lookup, matching the reference's `PropSet` order.
pub(crate) const NOTIFICATIONS: &[(&str, i64)] = &[
    ("NULL", 0),
    ("CREATE", 1),
    ("DESTROY", 2),
    ("MOVE", 3),
    ("SIZE", 5),
    ("ACTIVATE", 6),
    ("SETFOCUS", 7),
    ("KILLFOCUS", 8),
    ("ENABLE", 10),
    ("SETREDRAW", 11),
    ("SETTEXT", 12),
    ("GETTEXT", 13),
    ("GETTEXTLENGTH", 14),
    ("PAINT", 15),
    ("CLOSE", 16),
    ("QUERYENDSESSION", 17),
    ("QUERYOPEN", 19),
    ("ENDSESSION", 22),
    ("QUIT", 18),
    ("ERASEBKGND", 20),
    ("SYSCOLORCHANGE", 21),
    ("SHOWWINDOW", 24),
    ("CTLCOLOR", 25),
    ("WININICHANGE", 26),
    ("SETTINGCHANGE", 26),
    ("DEVMODECHANGE", 27),
    ("ACTIVATEAPP", 28),
    ("FONTCHANGE", 29),
    ("TIMECHANGE", 30),
    ("CANCELMODE", 31),
    ("SETCURSOR", 32),
    ("MOUSEACTIVATE", 33),
    ("CHILDACTIVATE", 34),
    ("QUEUESYNC", 35),
    ("GETMINMAXINFO", 36),
    ("PAINTICON", 38),
    ("ICONERASEBKGND", 39),
    ("NEXTDLGCTL", 40),
    ("SPOOLERSTATUS", 42),
    ("DRAWITEM", 43),
    ("MEASUREITEM", 44),
    ("DELETEITEM", 45),
    ("VKEYTOITEM", 46),
    ("CHARTOITEM", 47),
    ("SETFONT", 48),
    ("GETFONT", 49),
    ("SETHOTKEY", 50),
    ("GETHOTKEY", 51),
    ("QUERYDRAGICON", 55),
    ("COMPAREITEM", 57),
    ("GETOBJECT", 61),
    ("COMPACTING", 65),
    ("COMMNOTIFY", 68),
    ("WINDOWPOSCHANGING", 70),
    ("WINDOWPOSCHANGED", 71),
    ("POWER", 72),
    ("COPYDATA", 74),
    ("CANCELJOURNAL", 75),
    ("NOTIFY", 78),
    ("INPUTLANGCHANGEREQUEST", 80),
    ("INPUTLANGCHANGE", 81),
    ("TCARD", 82),
    ("HELP", 83),
    ("USERCHANGED", 84),
    ("NOTIFYFORMAT", 85),
    ("CONTEXTMENU", 123),
    ("STYLECHANGING", 124),
    ("STYLECHANGED", 125),
    ("DISPLAYCHANGE", 126),
    ("GETICON", 127),
    ("SETICON", 128),
    ("NCCREATE", 129),
    ("NCDESTROY", 130),
    ("NCCALCSIZE", 131),
    ("NCHITTEST", 132),
    ("NCPAINT", 133),
    ("NCACTIVATE", 134),
    ("GETDLGCODE", 135),
    ("SYNCPAINT", 136),
    ("NCMOUSEMOVE", 160),
    ("NCLBUTTONDOWN", 161),
    ("NCLBUTTONUP", 162),
    ("NCLBUTTONDBLCLK", 163),
    ("NCRBUTTONDOWN", 164),
    ("NCRBUTTONUP", 165),
    ("NCRBUTTONDBLCLK", 166),
    ("NCMBUTTONDOWN", 167),
    ("NCMBUTTONUP", 168),
    ("NCMBUTTONDBLCLK", 169),
    ("NCXBUTTONDOWN", 171),
    ("NCXBUTTONUP", 172),
    ("NCXBUTTONDBLCLK", 173),
    ("INPUT_DEVICE_CHANGE", 254),
    ("INPUT", 255),
    ("KEYFIRST", 256),
    ("KEYDOWN", 256),
    ("KEYUP", 257),
    ("CHAR", 258),
    ("DEADCHAR", 259),
    ("SYSKEYDOWN", 260),
    ("SYSKEYUP", 261),
    ("SYSCHAR", 262),
    ("SYSDEADCHAR", 263),
    ("UNICHAR", 265),
    ("KEYLAST", 265),
    ("IME_STARTCOMPOSITION", 269),
    ("IME_ENDCOMPOSITION", 270),
    ("IME_COMPOSITION", 271),
    ("IME_KEYLAST", 271),
    ("INITDIALOG", 272),
    ("COMMAND", 273),
    ("SYSCOMMAND", 274),
    ("TIMER", 275),
    ("HSCROLL", 276),
    ("VSCROLL", 277),
    ("INITMENU", 278),
    ("INITMENUPOPUP", 279),
    ("MENUSELECT", 287),
    ("MENUCHAR", 288),
    ("ENTERIDLE", 289),
    ("MENURBUTTONUP", 290),
    ("MENUDRAG", 291),
    ("MENUGETOBJECT", 292),
    ("UNINITMENUPOPUP", 293),
    ("MENUCOMMAND", 294),
    ("CHANGEUISTATE", 295),
    ("UPDATEUISTATE", 296),
    ("QUERYUISTATE", 297),
    ("CTLCOLORMSGBOX", 306),
    ("CTLCOLOREDIT", 307),
    ("CTLCOLORLISTBOX", 308),
    ("CTLCOLORBTN", 309),
    ("CTLCOLORDLG", 310),
    ("CTLCOLORSCROLLBAR", 311),
    ("CTLCOLORSTATIC", 312),
    ("MOUSEFIRST", 512),
    ("MOUSEMOVE", 512),
    ("LBUTTONDOWN", 513),
    ("LBUTTONUP", 514),
    ("LBUTTONDBLCLK", 515),
    ("RBUTTONDOWN", 516),
    ("RBUTTONUP", 517),
    ("RBUTTONDBLCLK", 518),
    ("MBUTTONDOWN", 519),
    ("MBUTTONUP", 520),
    ("MBUTTONDBLCLK", 521),
    ("MOUSEWHEEL", 522),
    ("XBUTTONDOWN", 523),
    ("XBUTTONUP", 524),
    ("XBUTTONDBLCLK", 525),
    ("MOUSEHWHEEL", 526),
    ("MOUSELAST", 526),
    ("PARENTNOTIFY", 528),
    ("ENTERMENULOOP", 529),
    ("EXITMENULOOP", 530),
    ("NEXTMENU", 531),
    ("SIZING", 532),
    ("CAPTURECHANGED", 533),
    ("MOVING", 534),
    ("POWERBROADCAST", 536),
    ("DEVICECHANGE", 537),
    ("MDICREATE", 544),
    ("MDIDESTROY", 545),
    ("MDIACTIVATE", 546),
    ("MDIRESTORE", 547),
    ("MDINEXT", 548),
    ("MDIMAXIMIZE", 549),
    ("MDITILE", 550),
    ("MDICASCADE", 551),
    ("MDIICONARRANGE", 552),
    ("MDIGETACTIVE", 553),
    ("MDISETMENU", 560),
    ("ENTERSIZEMOVE", 561),
    ("EXITSIZEMOVE", 562),
    ("DROPFILES", 563),
    ("MDIREFRESHMENU", 564),
    ("IME_SETCONTEXT", 641),
    ("IME_NOTIFY", 642),
    ("IME_CONTROL", 643),
    ("IME_COMPOSITIONFULL", 644),
    ("IME_SELECT", 645),
    ("IME_CHAR", 646),
    ("IME_REQUEST", 648),
    ("IME_KEYDOWN", 656),
    ("IME_KEYUP", 657),
    ("MOUSEHOVER", 673),
    ("MOUSELEAVE", 675),
    ("NCMOUSEHOVER", 672),
    ("NCMOUSELEAVE", 674),
    ("WTSSESSION_CHANGE", 689),
    ("TABLET_FIRST", 704),
    ("TABLET_LAST", 735),
    ("CUT", 768),
    ("COPY", 769),
    ("PASTE", 770),
    ("CLEAR", 771),
    ("UNDO", 772),
    ("RENDERFORMAT", 773),
    ("RENDERALLFORMATS", 774),
    ("DESTROYCLIPBOARD", 775),
    ("DRAWCLIPBOARD", 776),
    ("PAINTCLIPBOARD", 777),
    ("VSCROLLCLIPBOARD", 778),
    ("SIZECLIPBOARD", 779),
    ("ASKCBFORMATNAME", 780),
    ("CHANGECBCHAIN", 781),
    ("HSCROLLCLIPBOARD", 782),
    ("QUERYNEWPALETTE", 783),
    ("PALETTEISCHANGING", 784),
    ("PALETTECHANGED", 785),
    ("HOTKEY", 786),
    ("PRINT", 791),
    ("PRINTCLIENT", 792),
    ("APPCOMMAND", 793),
    ("THEMECHANGED", 794),
    ("CLIPBOARDUPDATE", 797),
    ("DWMCOMPOSITIONCHANGED", 798),
    ("DWMNCRENDERINGCHANGED", 799),
    ("DWMCOLORIZATIONCOLORCHANGED", 800),
    ("DWMWINDOWMAXIMIZEDCHANGE", 801),
    ("GETTITLEBARINFOEX", 831),
    ("HANDHELDFIRST", 856),
    ("HANDHELDLAST", 863),
    ("AFXFIRST", 864),
    ("AFXLAST", 895),
    ("PENWINFIRST", 896),
    ("PENWINLAST", 911),
];

/// Resolve a notification name to its message number.
///
/// The reference looks the name up with `ncbPropAccessor::getIntValue(key,
/// -1)` on the `Window._Notifications` dictionary
/// (`reference/cpp/plugins/windowEx.cpp:751-758`), which is a plain
/// case-sensitive dictionary lookup
/// (`reference/cpp/core/tjs2/tjsObject.h:331-336` compares member names with
/// `TJS_strcmp`), so a differently-cased name misses and reads -1. The keys
/// are the bare `#key` names (`windowEx.cpp:801`), e.g. `"PAINT"`, not
/// `"WM_PAINT"`.
pub(crate) fn number_for(name: &str) -> Option<i64> {
    NOTIFICATIONS
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| *value)
}

/// Resolve a message number to its notification name. Later entries in the
/// reference order win, so the scan runs backwards.
pub(crate) fn name_for(number: i64) -> Option<&'static str> {
    NOTIFICATIONS
        .iter()
        .rev()
        .find(|(_, value)| *value == number)
        .map(|(name, _)| *name)
}

/// Build the `Window._Notifications` dictionary. Both directions are
/// emitted (name -> number and number -> name), exactly like the reference.
pub(crate) fn build_dictionary(engine: &Tjs2Engine) -> Result<RetainedValue, String> {
    let dictionary = Rc::new(Dictionary::new());
    for (name, value) in NOTIFICATIONS {
        dictionary
            .prop_set(
                &TjsString::from(*name),
                MemberFlags::ENSURE,
                &Variant::from(*value),
                None,
            )
            .map_err(|error| error.to_string())?;
        dictionary
            .prop_set(
                &TjsString::from(value.to_string().as_str()),
                MemberFlags::ENSURE,
                &Variant::from(TjsString::from(*name)),
                None,
            )
            .map_err(|error| error.to_string())?;
    }
    let object: Rc<dyn Dispatch> = dictionary;
    engine.retain_rust_object(object)
}
